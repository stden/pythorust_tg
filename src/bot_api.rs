//! Poll the Bot API explicitly. Only present a higher offset after durable
//! acceptance of the entire preceding page, even if downstream MySQL is down.
use crate::{
    domain::{Conversation, MessageKey},
    history::{History, Turn},
    queue::{DeliveryError, Job, Queue},
    runtime,
    text::telegram_chunks,
};
use anyhow::{Context, Result};
use std::{future::Future, sync::Arc};
use teloxide::{
    prelude::*,
    types::{AllowedUpdate, ReplyParameters, UpdateKind},
};

async fn accept(q: &Queue, account: i64, update: &Update) -> Result<bool> {
    let (msg, edited) = match &update.kind {
        UpdateKind::Message(m) => (m, false),
        UpdateKind::EditedMessage(m) => (m, true),
        UpdateKind::Error(_) => anyhow::bail!("unreadable Telegram update {}", update.id.0),
        _ => {
            return q
                .ingest(
                    0,
                    0,
                    &format!("unsupported:{}", update.id.0),
                    "",
                    None,
                    Some("unsupported"),
                )
                .await
        }
    };
    let key = MessageKey::new(account, msg.chat.id.0, msg.id.0.into());
    let skip = match msg.text().map(str::trim) {
        _ if edited => Some("edit"),
        _ if msg.from.as_ref().is_some_and(|user| user.is_bot) => Some("bot"),
        Some(text) if text.starts_with('/') && text != "/start" => Some("command"),
        None | Some("") => Some("unsupported"),
        _ => None,
    };
    let event = if edited {
        key.event(&format!("edit:{}", update.id.0))
    } else {
        key.event("new")
    };
    let body = if skip.is_none() {
        serde_json::to_string(msg)?
    } else {
        String::new()
    };
    q.ingest(key.dialog, key.message, &event.0, &body, None, skip)
        .await
}
async fn poll<F, A>(bot: &Bot, mut persist: F) -> Result<()>
where
    F: FnMut(Update) -> A,
    A: Future<Output = Result<bool>>,
{
    let mut offset = 0;
    let mut failures = 0;
    loop {
        let page = match bot
            .get_updates()
            .offset(offset)
            .timeout(25)
            .limit(50)
            .allowed_updates([AllowedUpdate::Message, AllowedUpdate::EditedMessage])
            .await
        {
            Ok(page) => {
                failures = 0;
                page
            }
            Err(teloxide::RequestError::RetryAfter(wait)) => {
                tokio::time::sleep(wait.duration()).await;
                continue;
            }
            Err(teloxide::RequestError::Network(_)) if failures < 5 => {
                failures += 1;
                tracing::warn!(failures, "Telegram polling unavailable; retaining offset");
                tokio::time::sleep(std::time::Duration::from_secs(1 << (failures - 1))).await;
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        for update in page {
            let next = update.id.as_offset();
            persist(update).await?;
            offset = next;
        }
    }
}
pub async fn serve<H, F>(bot: Bot, service: &str, handler: H) -> Result<()>
where
    H: Fn(Arc<Job>, Bot, i64, Message) -> F,
    F: Future<Output = Result<()>>,
{
    let account = i64::try_from(bot.get_me().await?.user.id.0)?;
    let q = runtime::open_queue(service, account).await?;
    let queue = &q;
    let ingest = poll(&bot, |update| async move {
        accept(queue, account, &update).await
    });
    runtime::with_metrics(q.run(
        ingest,
        |job| {
            let handler = &handler;
            let bot = bot.clone();
            async move {
                let msg = serde_json::from_str(&job.payload)?;
                handler(job, bot, account, msg).await
            }
        },
        runtime::shutdown(),
    ))
    .await
}
pub async fn begin<'a>(db: &'a History, account: i64, msg: &Message) -> Result<Turn<'a>> {
    let key = Conversation {
        account,
        chat: msg.chat.id.0,
        user: msg.from.as_ref().map_or(msg.chat.id.0, |u| u.id.0 as i64),
    };
    db.begin(
        key,
        msg.id.0.into(),
        msg.text().context("missing message text")?.trim(),
        msg.from.as_ref(),
        msg.reply_to_message().map(|m| m.id.0.into()),
    )
    .await
}
/// Every chunk has its own confirmation. If the history insert fails, replay
/// reads the receipt and repairs the missing row without resending the chunk.
pub async fn deliver(
    job: &Job,
    bot: &Bot,
    msg: &Message,
    turn: &Turn<'_>,
    parts: &[&str],
    reply: bool,
) -> Result<()> {
    for (i, chunk) in parts
        .iter()
        .flat_map(|text| telegram_chunks(text))
        .enumerate()
    {
        let receipt = job
            .effect(
                &format!("reply:{i}"),
                async { Ok(chunk.to_string()) },
                |body| async move {
                    let request = bot.send_message(msg.chat.id, body);
                    let request = if reply {
                        request.reply_parameters(ReplyParameters::new(msg.id))
                    } else {
                        request
                    };
                    match request.await {
                        Ok(sent) => Ok(sent.id.0.to_string()),
                        Err(teloxide::RequestError::RetryAfter(duration)) => {
                            Err(DeliveryError::RateLimited(duration.duration()))
                        }
                        Err(teloxide::RequestError::Api(err)) => {
                            Err(DeliveryError::Rejected(err.to_string()))
                        }
                        Err(_) => Err(DeliveryError::Unknown("unconfirmed Telegram send".into())),
                    }
                },
            )
            .await?;
        turn.outgoing(receipt.remote.parse()?, &receipt.text)
            .await?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;
    use serde_json::json;
    fn update(id: u32, kind: &str, text: &str) -> Update {
        serde_json::from_str(&json!({"update_id":id,(kind):{
            "message_id":19,"date":1000000000,"text":text,"chat":{"type":"private","id":43,"first_name":"test"}
        }}).to_string()).unwrap()
    }
    #[tokio::test]
    async fn test_bot_api_duplicate_delivery_and_edit_policy() -> Result<()> {
        let q = Queue::open(":memory:", "test").await?;
        assert!(accept(&q, 1, &update(5, "message", "Hi")).await?);
        assert!(!accept(&q, 1, &update(6, "message", "Hi")).await?);
        assert!(accept(&q, 1, &update(7, "edited_message", "Edited")).await?);
        let work = std::sync::atomic::AtomicUsize::new(0);
        let finished = tokio::sync::Notify::new();
        q.run(
            std::future::pending(),
            |j| {
                let finished = &finished;
                let work = &work;
                async move {
                    let msg: Message = serde_json::from_str(&j.payload)?;
                    assert_eq!(msg.text(), Some("Hi"));
                    work.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    finished.notify_one();
                    Ok(())
                }
            },
            async {
                tokio::time::timeout(std::time::Duration::from_secs(2), finished.notified())
                    .await?;
                Ok(())
            },
        )
        .await?;
        assert_eq!(work.into_inner(), 1);
        Ok(())
    }
    #[tokio::test]
    async fn test_poll_does_not_ack_failed_persistence() -> Result<()> {
        let server = MockServer::start_async().await;
        let batch = server.mock(|when, then| {
            when.method(POST);
            then.status(200)
                .json_body(json!({"ok":true,"result":[update(17,"message","save me")]}));
        });
        let bot = Bot::new("100:test").set_api_url(server.base_url().parse()?);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            poll(&bot, |_| async { anyhow::bail!("disk offline") }),
        )
        .await?;
        assert!(result.unwrap_err().to_string().contains("disk offline"));
        batch.assert_calls(1);

        Ok(())
    }
    #[tokio::test]
    async fn test_poll_acknowledges_whole_saved_page_including_duplicate() -> Result<()> {
        let server = MockServer::start_async().await;
        let batch = server.mock(|when, then| {
            when.method(POST)
                .json_body_includes(r#"{"offset":0,"limit":50}"#);
            then.status(200).json_body(json!({"ok":true,"result":[
                update(11, "message", "same message"),
                update(15, "message", "same message"),
                update(17, "edited_message", "new revision")
            ]}));
        });
        let ack = server.mock(|when, then| {
            when.method(POST).json_body_includes(r#"{"offset":18}"#);
            then.status(401)
                .json_body(json!({"ok":false,"error_code":401,"description":"Unauthorized"}));
        });
        let bot = Bot::new("100:test").set_api_url(server.base_url().parse()?);
        let q = Queue::open(":memory:", "bot:100").await?;
        let results = std::sync::Mutex::new(Vec::new());
        let persist = |u: Update| {
            let (q, results) = (&q, &results);
            async move {
                let inserted = accept(q, 100, &u).await?;
                results.lock().unwrap().push((u.id.0, inserted));
                Ok(inserted)
            }
        };
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(3), poll(&bot, persist)).await?;
        assert!(outcome.is_err());
        assert_eq!(
            results.into_inner().unwrap(),
            [(11, true), (15, false), (17, true)]
        );
        batch.assert_calls(1);
        ack.assert_calls(1);
        Ok(())
    }

    #[tokio::test]
    async fn test_accept_covers_error_unsupported_bot_command_and_poll_retry_after() -> Result<()> {
        let q = Queue::open(":memory:", "bot-edge").await?;

        let err_update: Update = serde_json::from_str(r#"{"update_id":1}"#)?;
        assert!(accept(&q, 1, &err_update).await.is_err());

        let callback_update: Update = serde_json::from_str(
            r#"{"update_id":2,"callback_query":{"id":"cb1","from":{"id":7,"is_bot":false,"first_name":"A"},"chat_instance":"ci"}}"#,
        )?;
        assert!(accept(&q, 1, &callback_update).await?);
        assert!(!accept(&q, 1, &callback_update).await?);

        let bot_msg: Update = serde_json::from_str(
            r#"{"update_id":3,"message":{"message_id":30,"date":1000,"text":"hi","from":{"id":8,"is_bot":true,"first_name":"B"},"chat":{"type":"private","id":43,"first_name":"test"}}}"#,
        )?;
        assert!(accept(&q, 1, &bot_msg).await?);

        let cmd_msg = update(4, "message", "/help");
        assert!(accept(&q, 1, &cmd_msg).await?);

        let empty_msg: Update = serde_json::from_str(
            r#"{"update_id":5,"message":{"message_id":31,"date":1000,"chat":{"type":"private","id":43,"first_name":"test"}}}"#,
        )?;
        assert!(accept(&q, 1, &empty_msg).await?);

        let server = MockServer::start_async().await;
        let retry_mock = server.mock(|when, then| {
            when.method(POST);
            then.status(429).json_body(json!({
                "ok": false,
                "error_code": 429,
                "description": "Too Many Requests: retry later",
                "parameters": {"retry_after": 0}
            }));
        });
        let bot = Bot::new("100:test").set_api_url(server.base_url().parse()?);
        let timed_out = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            poll(&bot, |_| async { Ok(true) }),
        )
        .await;
        assert!(timed_out.is_err());
        assert!(retry_mock.calls() >= 1);
        Ok(())
    }
}
