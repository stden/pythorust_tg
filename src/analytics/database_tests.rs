//! End-to-end analytics on a private, socket-only MariaDB instance.
use std::env;
use std::fs::Permissions;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::{Child, Command};
use std::time::Duration;

use anyhow::{bail, ensure, Result};
use httpmock::prelude::*;
use mysql_async::{prelude::Queryable, Conn, OptsBuilder, Pool};
use serde_json::json;
use tempfile::TempDir;

use super::ab_testing::{fetch_ab_metrics, print_ab_report};
use super::evaluate_dialogs::MessageDirection;
use super::{ABTestManager, BotAnalytics, DialogEvaluator, PromptVariant};
use crate::Error;

pub(crate) struct Database {
    server: Child,
    _dir: TempDir,
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

impl Database {
    pub(crate) fn available() -> bool {
        let path = env::var_os("PATH").unwrap_or_default();
        let enabled = env::var("TEST_MARIADB").as_deref() != Ok("0")
            && ["mariadbd", "mariadb-install-db"]
                .iter()
                .all(|name| env::split_paths(&path).any(|p| p.join(name).is_file()));
        if !enabled {
            eprintln!("Skipping MariaDB test. Check TEST_MARIADB and the server tools on PATH.");
        }
        enabled
    }

    pub(crate) async fn start() -> Result<(Self, Pool)> {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let root = dir.path();
        let data = format!("--datadir={}/data", root.display());
        // MariaDB cleans stale table files during bootstrap. Sharing /tmp can
        // remove another test's in-progress tables when nextest runs in parallel.
        let tmp = format!("--tmpdir={}", root.display());
        let socket = root.join("db.sock");
        let init = Command::new("mariadb-install-db")
            .env("TMPDIR", root)
            .current_dir(root)
            .args([
                "--no-defaults",
                "--skip-test-db",
                "--auth-root-authentication-method=normal",
            ])
            .arg(&data)
            .arg(&tmp)
            .output()?;
        ensure!(
            init.status.success(),
            "MariaDB setup failed: {}\n{}",
            String::from_utf8_lossy(&init.stdout),
            String::from_utf8_lossy(&init.stderr)
        );

        let mut command = Command::new("mariadbd");
        command.args([
            "--no-defaults",
            "--skip-networking",
            "--default-time-zone=+00:00",
            "--innodb-buffer-pool-size=16M",
        ]);
        if root.metadata()?.uid() == 0 {
            command.arg("--user=root");
        }
        let server = command
            .env("TMPDIR", root)
            .current_dir(root)
            .arg(data)
            .arg(format!("--socket={}", socket.display()))
            .arg(format!("--pid-file={}/db.pid", root.display()))
            .arg(tmp)
            .spawn()?;
        let mut db = Self { server, _dir: dir };
        let opts = OptsBuilder::default()
            .user(Some("root"))
            .socket(Some(socket.to_string_lossy()));
        let mut conn = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(status) = db.server.try_wait()? {
                    bail!("MariaDB exited during startup: {status}");
                }
                if let Ok(conn) = Conn::new(opts.clone()).await {
                    return Ok(conn);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        conn.query_drop("CREATE DATABASE analytics CHARACTER SET utf8mb4")
            .await?;
        conn.disconnect().await?;
        Ok((db, Pool::new(opts.db_name(Some("analytics")))))
    }
}

#[tokio::test]
async fn test_analytics_with_mariadb() -> Result<()> {
    if !Database::available() {
        return Ok(());
    }

    // Isolate OpenAI configuration from other tests and any local .env file.
    if !crate::test_support::isolated(&[("OPENAI_API_KEY", Some("test"))]) {
        return Ok(());
    }
    let logs = crate::test_support::capture_logs();
    let (_db, pool) = Database::start().await?;
    check_experiments(&pool).await?;
    let mut conn = pool.get_conn().await?;
    conn.query_drop(include_str!("../../migrations/002_create_bot_tables.sql"))
        .await?;
    drop(conn);
    check_session_metrics(&pool).await?;
    check_evaluations(&pool).await?;
    pool.disconnect().await?;
    let events = logs.text();
    assert_eq!(events.matches("Assigned variant").count(), 2);
    assert!(events.contains("Evaluating session session_id=7 message_count=6"));
    Ok(())
}

async fn check_experiments(pool: &Pool) -> Result<()> {
    let manager = ABTestManager::new(
        pool.clone(),
        "sales",
        "greeting",
        vec![PromptVariant::new("control", "Hello")],
    )
    .await?;
    let first = manager.get_or_assign_variant(7, Some(11)).await?;
    let again = manager.get_or_assign_variant(7, Some(11)).await?;
    assert_eq!(first.name, again.name);
    manager.get_or_assign_variant(8, Some(12)).await?;
    assert_eq!(
        manager.get_or_assign_variant(8, None).await?.name,
        "control"
    );

    manager.detect_and_mark_conversion(Some(11), "Беру").await?;
    manager.mark_conversion(Some(11), None, Some(80)).await?;
    manager.close_assignment(Some(12)).await?;
    let mut conn = pool.get_conn().await?;
    let closed: Vec<i64> = conn.query(
        "SELECT session_id FROM bot_experiments WHERE closed_at IS NOT NULL ORDER BY session_id"
    ).await?;
    assert_eq!(closed, [11, 12]);
    conn.query_drop(
        "INSERT INTO bot_experiments
         (bot_name, experiment_name, user_id, variant, assigned_at, conversion, conversion_reason)
         VALUES ('sales', 'greeting', 9, 'legacy', NOW() - INTERVAL 30 DAY, 1, 'phone_shared')",
    )
    .await?;

    let recent = fetch_ab_metrics(pool, "sales", "greeting", Some(7)).await?;
    assert_eq!(recent.len(), 1);
    let control = &recent[0];
    assert_eq!(control.variant, "control");
    assert_eq!(
        (
            control.sessions,
            control.conversions,
            control.conversion_rate
        ),
        (2, 1, 50.0)
    );
    assert_eq!(control.conversion_value_sum, Some(80));
    assert_eq!(control.avg_conversion_value, Some(80.0));
    assert_eq!(control.reason_breakdown["purchase_intent"], 1);

    let all = fetch_ab_metrics(pool, "sales", "greeting", None).await?;
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].variant, "legacy");
    assert_eq!(all[1].avg_conversion_value, None);
    assert_eq!(all[1].reason_breakdown["phone_shared"], 1);
    print_ab_report(&all, "sales", "greeting", None);
    Ok(())
}

async fn check_session_metrics(pool: &Pool) -> Result<()> {
    let analytics = BotAnalytics::new(pool.clone());
    assert!(matches!(
        analytics.get_available_bots().await,
        Err(Error::InvalidArgument(_))
    ));
    let mut conn = pool.get_conn().await?;
    // The first sales session includes the grace boundary and ends at the reply.
    // The next message falls between sessions and must not count as a conversion.
    conn.query_drop(
        "SET @start = NOW() - INTERVAL 3 HOUR;
         INSERT INTO bot_sessions (user_id, bot_name, session_start, session_end) VALUES
           (7, 'sales', @start, @start + INTERVAL 60 SECOND),
           (7, 'sales', @start + INTERVAL 1 HOUR, NULL),
           (8, 'support', @start, NULL),
           (9, 'idle', @start, NULL);
         INSERT INTO bot_messages
           (telegram_message_id, user_id, bot_name, direction, message_text, created_at) VALUES
           (1, 7, 'sales', 'incoming', '/start', @start - INTERVAL 30 SECOND),
           (2, 7, 'sales', 'incoming', 'Question', @start),
           (3, 7, 'sales', 'outgoing', 'Answer', @start + INTERVAL 60 SECOND),
           (4, 7, 'sales', 'incoming', '2025550100', @start + INTERVAL 61 SECOND),
           (5, 7, 'sales', 'incoming', 'Order', @start + INTERVAL 1 HOUR),
           (6, 7, 'sales', 'incoming', '2025550101', @start + INTERVAL 61 MINUTE),
           (7, 8, 'support', 'incoming', 'Unhandled', @start + INTERVAL 2 HOUR),
           (8, 8, 'support', 'incoming', 'Old', @start - INTERVAL 14 DAY),
           (9, 9, 'archive', 'incoming', NULL, @start - INTERVAL 1 HOUR),
           (10, 10, 'support', 'incoming', 'No session', @start - INTERVAL 2 HOUR)",
    )
    .await?;

    assert_eq!(
        analytics.get_available_bots().await?,
        ["archive", "idle", "sales", "support"]
    );
    let all = analytics.analyze(None, 7).await?;
    assert_eq!(all["idle"].active_users, 0);
    assert_eq!(all["archive"].sessions, 0);
    // One returning user and one new user without a corresponding session.
    let support = &all["support"];
    assert_eq!(
        (support.sessions, support.active_users, support.new_users),
        (1, 2, 1)
    );
    let sales = &all["sales"];
    assert_eq!(
        (
            sales.sessions,
            sales.engaged,
            sales.multi_turn,
            sales.converted
        ),
        (2, 2, 1, 1)
    );
    assert_eq!(
        (sales.avg_user_messages, sales.avg_bot_messages),
        (2.0, 0.5)
    );
    assert_eq!((sales.active_users, sales.new_users), (1, 1));

    let selected = analytics.analyze(Some(vec!["sales".into()]), 7).await?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected["sales"].conversion_rate, 50.0);
    Ok(())
}

async fn check_evaluations(pool: &Pool) -> Result<()> {
    let server = MockServer::start_async().await;
    env::set_var("OPENAI_BASE_URL", server.base_url());
    let failure = server.mock(|when, then| {
        when.method(POST)
            .path("/chat/completions")
            .body_includes("Unhandled");
        then.status(503);
    });
    let success = server.mock(|when, then| {
        when.method(POST)
            .path("/chat/completions")
            .body_includes("test-model")
            .body_includes("Клиент: Question")
            .body_includes("Бот: Answer");
        then.status(200).json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "Helpful reply"}}]
        }));
    });
    let evaluator = DialogEvaluator::new(pool.clone())?.with_model("test-model");
    assert!(matches!(
        evaluator.evaluate_session(7, &[]).await,
        Err(Error::InvalidArgument(_))
    ));
    let history = evaluator.get_conversation_history(7, 3).await?;
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].message_text, "/start");
    assert!(matches!(history[2].direction, MessageDirection::Outgoing));

    // The newest user's request fails. Older dialogs should still be evaluated.
    assert!(evaluator.get_conversation_history(9, 3).await?.is_empty());
    let results = evaluator.evaluate_recent_sessions(3).await?;
    failure.assert_calls(1);
    success.assert_calls(1);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].session_id, 7);
    assert_eq!(results[0].message_count, 6);
    assert_eq!(results[0].evaluation, "Helpful reply");
    Ok(())
}
