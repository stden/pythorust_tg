//! Shared black-box test of each bot's handler, using real SQL and queue state.
use super::{AppState, BOT_NAME};
use anyhow::Result;
use httpmock::prelude::*;
use mysql_async::{prelude::Queryable, Pool};
use serde_json::json;
use telegram_reader::{
    history::{migrate, History},
    integrations::OpenAIClient,
    queue::Queue,
};
use teloxide::prelude::*;
use tokio::time::{timeout, Duration};

#[tokio::test]
#[ignore = "explicit disposable TEST_MYSQL_URL required"]
async fn test_handler_replays_receipt_and_sends_current_input_once() -> Result<()> {
    let server = MockServer::start_async().await;
    let pool = Pool::new(std::env::var("TEST_MYSQL_URL")?.as_str());
    migrate(&pool).await?;
    let account = rand::random_range(10_000..i64::MAX);
    let chat = json!({"id":321,"type":"private","first_name":"test"});
    let input: Message = serde_json::from_value(
        json!({"message_id":50,"date":1000000000,"text":"fixture-query","chat":chat,
        "from":{"id":321,"is_bot":false,"first_name":"test"}}),
    )?;
    let provider = server.mock(|when, then| {
        when.method(POST).path("/chat/completions").is_true(|req| {
            let body = req.body_string();
            body.contains("system") && body.matches("fixture-query").count() == 1
        });
        then.status(200).json_body(
            json!({"choices":[{"message":{"role":"assistant","content":"fixture-reply"}}]}),
        );
    });
    let send=server.mock(|when,then|{
        when.method(POST).path_matches("(?i)/bot100:test/sendmessage").body_includes("fixture-reply");
        then.status(200).json_body(json!({"ok":true,"result":{"message_id":51,"date":1000000001,"text":"fixture-reply","chat":chat}}));
    });
    let ai = OpenAIClient::new("test")?.with_base_url(server.base_url());
    let state = AppState::new(
        History {
            pool: pool.clone(),
            name: BOT_NAME,
        },
        ai,
    )?;
    let bot = Bot::new("100:test").set_api_url(server.base_url().parse()?);
    let q = Queue::open(":memory:", "contract").await?;
    q.ingest(321, 50, "request", "", None, None).await?;
    let done = tokio::sync::Notify::new();
    let result = std::sync::Mutex::new(None);
    let app = q.run(
        std::future::pending(),
        |job| {
            let (state, bot, input, done, result) = (&state, &bot, &input, &done, &result);
            async move {
                let outcome = async {
                    state.handle(&job, bot, account, input).await?;
                    state.handle(&job, bot, account, input).await
                }
                .await;
                *result.lock().unwrap() = Some(outcome);
                done.notify_one();
                Ok(())
            }
        },
        async {
            done.notified().await;
            Ok(())
        },
    );
    timeout(Duration::from_secs(8), app).await??;
    result.into_inner().unwrap().unwrap()?;
    provider.assert_calls(1);
    send.assert_calls(1);
    let mut conn = pool.get_conn().await?;
    let rows: Vec<(i64, Option<String>, Option<i64>)> = conn
        .exec(
            "SELECT message_id,model,LENGTH(prompt_sha256)
        FROM bot_history_keys WHERE account_id=? ORDER BY row_id",
            (account,),
        )
        .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, 50);
    assert!(rows[0].1.is_some());
    assert_eq!(rows[0].2, Some(32));
    assert_eq!(rows[1].0, 51);
    Ok(())
}
