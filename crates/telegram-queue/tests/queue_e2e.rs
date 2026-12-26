use anyhow::Result;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use telegram_core::domain::{Conversation, MessageKey};
use telegram_core::text::telegram_chunks;
use telegram_queue::{DeliveryError, Permanent, Queue};
use tempfile::tempdir;
use tokio::sync::{Mutex, Notify};

#[tokio::test]
async fn multi_conversation_chunked_delivery_e2e() -> Result<()> {
    let dir = tempdir()?;
    let queue = Queue::open(dir.path().join("chunked.db"), "bot").await?;

    let c1 = Conversation {
        account: 1,
        chat: 1001,
        user: 11,
    };
    let c2 = Conversation {
        account: 1,
        chat: -2002,
        user: 22,
    };
    let k1 = MessageKey::new(c1.account, c1.chat, 1);
    let k2 = MessageKey::new(c2.account, c2.chat, 1);
    let long_reply = format!("{}😁я{}", "a".repeat(4095), "б".repeat(64));
    assert_eq!(telegram_chunks(&long_reply).count(), 2);

    assert!(
        queue
            .ingest(c1.chat, 1, &k1.event("new").0, "long", Some(1), None)
            .await?
    );
    assert!(
        queue
            .ingest(c2.chat, 1, &k2.event("new").0, "short", Some(1), None)
            .await?
    );

    let delivered: Arc<Mutex<Vec<(i64, usize, String)>>> = Arc::default();
    let remaining = Arc::new(AtomicUsize::new(2));
    let done = Arc::new(Notify::new());

    queue
        .run(
            std::future::pending(),
            |job| {
                let delivered = delivered.clone();
                let remaining = remaining.clone();
                let done = done.clone();
                let long_reply = long_reply.clone();
                async move {
                    let event_key = if job.chat == c1.chat {
                        k1.event("new")
                    } else {
                        k2.event("new")
                    };
                    let body = job
                        .prepare(async {
                            if job.payload == "long" {
                                Ok(long_reply)
                            } else {
                                Ok("short ack".to_string())
                            }
                        })
                        .await?;

                    for (idx, chunk) in telegram_chunks(&body).enumerate() {
                        let kind = event_key.action(&format!("chunk:{idx}"));
                        let chunk_text = chunk.to_string();
                        let chat = job.chat;
                        let delivered = delivered.clone();
                        let receipt = job
                            .effect(&kind, async { Ok(chunk_text) }, |text| async move {
                                delivered.lock().await.push((chat, idx, text));
                                Ok(format!("tg:{chat}:{idx}"))
                            })
                            .await?;
                        assert_eq!(receipt.remote, format!("tg:{chat}:{idx}"));
                    }

                    if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                        done.notify_one();
                    }
                    Ok(())
                }
            },
            async {
                done.notified().await;
                Ok(())
            },
        )
        .await?;

    let sent = delivered.lock().await;
    let c1_chunks: Vec<_> = sent
        .iter()
        .filter(|(chat, _, _)| *chat == c1.chat)
        .collect();
    let c2_chunks: Vec<_> = sent
        .iter()
        .filter(|(chat, _, _)| *chat == c2.chat)
        .collect();
    assert_eq!(c1_chunks.len(), 2);
    assert_eq!(c2_chunks.len(), 1);
    assert_eq!(queue.cursor(c1.chat).await?, Some(1));
    assert_eq!(queue.cursor(c2.chat).await?, Some(1));

    let families = prometheus::gather();
    assert!(families
        .iter()
        .any(|family| family.name() == "telegram_event_total"));
    Ok(())
}

#[tokio::test]
async fn restart_recovery_and_operator_reconcile_e2e() -> Result<()> {
    let dir = tempdir()?;
    let db_path = dir.path().join("recovery.db");
    let key1 = MessageKey::new(1, 42, 1).event("new");
    let action_kind = key1.action("reply");

    let send_calls = Arc::new(AtomicUsize::new(0));
    let stopped = Arc::new(Notify::new());

    {
        let queue = Queue::open(&db_path, "bot").await?;
        assert!(queue.ingest(42, 1, &key1.0, "hello", Some(1), None).await?);

        queue
            .run(
                std::future::pending(),
                |job| {
                    let send_calls = send_calls.clone();
                    let stopped = stopped.clone();
                    let action_kind = action_kind.clone();
                    async move {
                        let res = job
                            .effect(
                                &action_kind,
                                async { Ok("generated reply".to_string()) },
                                |_body| async move {
                                    send_calls.fetch_add(1, Ordering::SeqCst);
                                    Err(DeliveryError::Unknown("connection dropped".to_string()))
                                },
                            )
                            .await;
                        stopped.notify_one();
                        res.map(|_| ())
                    }
                },
                async {
                    stopped.notified().await;
                    Ok(())
                },
            )
            .await?;
    }

    assert_eq!(send_calls.load(Ordering::SeqCst), 1);

    let reopened = Queue::open(&db_path, "bot").await?;
    assert!(
        !reopened
            .ingest(42, 1, &key1.0, "hello", Some(1), None)
            .await?
    );
    reopened
        .resolve(1, &action_kind, Some("tg-reconciled-1"))
        .await?;

    let completed = Arc::new(Notify::new());
    let mut reconciled_remote = String::new();
    let receipt_out = Arc::new(Mutex::new(None));

    reopened
        .run(
            std::future::pending(),
            |job| {
                let send_calls = send_calls.clone();
                let completed = completed.clone();
                let action_kind = action_kind.clone();
                let receipt_out = receipt_out.clone();
                async move {
                    let receipt = job
                        .effect(
                            &action_kind,
                            async { Ok("should use cached".to_string()) },
                            |_body| async move {
                                send_calls.fetch_add(1, Ordering::SeqCst);
                                Ok("unexpected-resend".to_string())
                            },
                        )
                        .await?;
                    *receipt_out.lock().await = Some(receipt);
                    completed.notify_one();
                    Ok(())
                }
            },
            async {
                completed.notified().await;
                Ok(())
            },
        )
        .await?;

    if let Some(receipt) = receipt_out.lock().await.as_ref() {
        reconciled_remote = receipt.remote.clone();
    }
    assert_eq!(reconciled_remote, "tg-reconciled-1");
    assert_eq!(send_calls.load(Ordering::SeqCst), 1);
    assert_eq!(reopened.cursor(42).await?, Some(1));
    Ok(())
}

#[tokio::test]
async fn timeout_retry_and_permanent_failure_unblocks_next_job_in_order() -> Result<()> {
    let dir = tempdir()?;
    let queue = Queue::open(dir.path().join("ordering.db"), "bot")
        .await?
        .with_worker_timeout(Duration::from_millis(80));

    let k1 = MessageKey::new(1, 99, 1).event("new");
    let k2 = MessageKey::new(1, 99, 2).event("new");
    queue.ingest(99, 1, &k1.0, "first", Some(1), None).await?;
    queue.ingest(99, 2, &k2.0, "second", Some(2), None).await?;

    let m1_calls = Arc::new(AtomicUsize::new(0));
    let events: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let done = Arc::new(Notify::new());

    queue
        .run(
            std::future::pending(),
            |job| {
                let m1_calls = m1_calls.clone();
                let events = events.clone();
                let done = done.clone();
                async move {
                    if job.message == 1 {
                        let attempt = m1_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        if attempt == 1 {
                            events.lock().await.push("m1-timeout");
                            tokio::time::sleep(Duration::from_millis(160)).await;
                            return Ok(());
                        }
                        events.lock().await.push("m1-permanent");
                        return Err(anyhow::Error::from(Permanent("bad request".to_string())));
                    }

                    events.lock().await.push("m2-delivered");
                    done.notify_one();
                    Ok(())
                }
            },
            async {
                done.notified().await;
                Ok(())
            },
        )
        .await?;

    assert_eq!(
        *events.lock().await,
        vec!["m1-timeout", "m1-permanent", "m2-delivered"]
    );
    Ok(())
}
