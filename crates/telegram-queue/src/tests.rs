use super::*;
use tempfile::tempdir;
async fn accept(q: &Queue, chat: i64, id: i64, revision: &str) -> Result<bool> {
    q.ingest(
        chat,
        id,
        &format!("msg:{chat}:{id}:{revision}"),
        "body",
        (revision == "new").then_some(id),
        (revision != "new").then_some("edit"),
    )
    .await
}
#[tokio::test]
async fn test_independent_cursors_catchup_duplicate_edit_restart() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("jobs.db");
    let q = Queue::open(&path, "bot").await?;
    assert!(accept(&q, -1, 1000, "new").await?);
    assert!(!accept(&q, -1, 1000, "new").await?);
    assert!(accept(&q, -1, 1000, "edit").await?);
    drop(q);
    let q = Queue::open(&path, "bot").await?;
    for id in 1..=3 {
        accept(&q, 1, id, "new").await?;
    }
    assert_eq!(q.cursor(1).await?, Some(3));
    assert_eq!(q.cursor(-1).await?, Some(1000));
    for id in [1000, 1, 2, 3] {
        let j = q.claim(100).await?.unwrap();
        assert_eq!(j.message, id);
        j.finish(Ok(()), 101).await?;
    }
    assert!(q.claim(102).await?.is_none());
    Ok(())
}
#[tokio::test]
async fn test_rollback_cursor_on_write_failure() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    q.conn.lock().await.execute_batch("CREATE TRIGGER broken BEFORE INSERT ON positions BEGIN SELECT RAISE(ABORT,'disk error'); END;").await?;
    assert!(accept(&q, 1, 2, "new").await.is_err());
    assert!(q.claim(0).await?.is_none());
    assert_eq!(q.cursor(1).await?, None);
    Ok(())
}
#[tokio::test]
async fn test_claim_exclusion_recovery_fencing_and_parallel_conversations() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("jobs.db");
    let a = Queue::open(&path, "bot").await?;
    let b = Queue::open(&path, "bot").await?;
    for id in [1, 2] {
        accept(&a, 1, id, "new").await?;
    }
    // SQLite calls can complete in one poll. Use distinct OS threads and
    // connections to race for the same row, even on a current-thread runtime.
    let gate = std::sync::Barrier::new(2);
    let claim = |queue: &Queue| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        gate.wait();
        runtime.block_on(queue.claim(0)).unwrap()
    };
    let (a1, b1) = std::thread::scope(|scope| {
        let first = scope.spawn(|| claim(&a));
        let second = scope.spawn(|| claim(&b));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(a1.is_some(), b1.is_some());
    let old = a1.or(b1).unwrap();
    accept(&a, 2, 3, "new").await?;
    let other = b.claim(1).await?.unwrap();
    assert_eq!(other.message, 3);
    other.finish(Ok(()), 2).await?;
    assert!(a.claim(3).await?.is_none());
    let recovered = b.claim(LEASE + 1).await?.unwrap();
    assert_eq!(recovered.message, 1);
    assert!(old.finish(Ok(()), LEASE + 2).await.is_err());
    recovered.finish(Ok(()), LEASE + 2).await?;
    assert_eq!(b.claim(LEASE + 3).await?.unwrap().message, 2);
    Ok(())
}
#[tokio::test]
async fn test_retry_reuses_text_and_confirmed_receipt() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let j = q.claim(0).await?.unwrap();
    let result = j
        .effect("reply", async { Ok("paid".into()) }, |_| async {
            Err(DeliveryError::Rejected("offline".into()))
        })
        .await;
    assert!(result.is_err());
    j.finish(result.map(drop), 1).await?;
    let j = q.claim(100).await?.unwrap();
    let response = j
        .effect(
            "reply",
            async { panic!("regenerated") },
            |text| async move {
                assert_eq!(text, "paid");
                Ok("remote-id".into())
            },
        )
        .await?;
    assert_eq!(response.remote, "remote-id");
    j.finish(Err(anyhow::anyhow!("history down")), 101).await?;
    let j = q.claim(200).await?.unwrap();
    let saved = j
        .effect("reply", async { panic!("regenerated") }, |_| async {
            panic!("resent")
        })
        .await?;
    assert_eq!(saved.text, "paid");
    j.finish(Ok(()), 201).await
}
#[tokio::test]
async fn test_remote_success_then_local_confirmation_failure_is_not_replayed() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let j = q.claim(0).await?.unwrap();
    q.conn.lock().await.execute_batch("CREATE TRIGGER broken BEFORE UPDATE OF remote ON actions WHEN NEW.remote IS NOT NULL BEGIN SELECT RAISE(ABORT,'disk error'); END;").await?;
    let err = j
        .effect("reply", async { Ok("text".into()) }, |_| async {
            Ok("sent-id".into())
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disk error"));
    drop(j);
    assert!(q.claim(LEASE + 1).await?.is_none());
    assert_eq!(status(&q).await?, "unknown");
    Ok(())
}
async fn status(q: &Queue) -> Result<String> {
    Ok(q.conn
        .lock()
        .await
        .query("SELECT state FROM jobs ORDER BY id LIMIT 1", ())
        .await?
        .next()
        .await?
        .unwrap()
        .get(0)?)
}
#[tokio::test]
async fn test_lost_reply_blocks_only_its_conversation() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let j = q.claim(0).await?.unwrap();
    let result = j
        .effect("issue", async { Ok("create".into()) }, |_| async {
            Err(DeliveryError::Unknown("timeout".into()))
        })
        .await;
    j.finish(result.map(drop), 1).await?;
    assert_eq!(status(&q).await?, "unknown");
    accept(&q, 1, 2, "new").await?;
    accept(&q, 2, 3, "new").await?;
    assert_eq!(q.claim(1000).await?.unwrap().message, 3);
    assert!(q.claim(1001).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn test_shutdown_drains_a_slow_worker_while_another_conversation_progresses() -> Result<()> {
    use tokio::sync::Notify;
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    accept(&q, 2, 2, "new").await?;
    let fast = Notify::new();
    let release = Notify::new();
    let finished = std::sync::atomic::AtomicBool::new(false);
    let serve = q.run(
        std::future::pending(),
        |j| {
            let fast = &fast;
            let release = &release;
            let finished = &finished;
            async move {
                if j.chat == 1 {
                    release.notified().await;
                    finished.store(true, std::sync::atomic::Ordering::SeqCst);
                } else {
                    fast.notify_one();
                }
                Ok(())
            }
        },
        async {
            fast.notified().await;
            assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));
            release.notify_one();
            Ok(())
        },
    );
    timeout(Duration::from_secs(2), serve).await??;
    assert!(finished.into_inner());
    assert!(q.claim(now() + LEASE + 1).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn test_transport_error_reaches_supervisor_and_leaves_work_pending() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let err = q
        .run(
            async { anyhow::bail!("essential transport stopped") },
            |_| async { panic!("claimed after failure") },
            std::future::pending(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("transport stopped"));
    assert_eq!(status(&q).await?, "pending");
    Ok(())
}
#[tokio::test]
async fn test_prepare_failure_restart_and_rate_limit_preserve_response() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let job = q.claim(0).await?.unwrap();
    let result = job
        .prepare(async { anyhow::bail!("temporary failure") })
        .await;
    job.finish(result.map(drop), 1).await?;
    let job = q.claim(4).await?.unwrap();
    job.prepare(async { Ok("prepared".into()) }).await?;
    let err = job
        .effect("reply", async { Ok("prepared".into()) }, |_| async {
            Err(DeliveryError::RateLimited(Duration::from_secs(60)))
        })
        .await;
    job.finish(err.map(drop), 4).await?;
    assert!(q.claim(63).await?.is_none());
    let job = q.claim(64).await?.unwrap();
    assert_eq!(
        job.prepare(async { panic!("unexpected regeneration") })
            .await?,
        "prepared"
    );
    job.finish(Err(Permanent("invalid credentials".into()).into()), 65)
        .await?;
    assert_eq!(status(&q).await?, "failed");
    Ok(())
}

#[tokio::test]
async fn test_activation_reopens_without_moving_first_contact_boundary() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("jobs.db");
    let q = Queue::open(&path, "first").await?;
    q.activated().await?;
    q.conn
        .lock()
        .await
        .execute("UPDATE activations SET started=1234", ())
        .await?;
    drop(q);
    assert_eq!(Queue::open(&path, "first").await?.activated().await?, 1234);
    assert_ne!(Queue::open(&path, "second").await?.activated().await?, 1234);
    Ok(())
}

#[tokio::test]
async fn test_explicit_reconciliation_never_repeats_a_confirmed_action() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let job = q.claim(1).await?.unwrap();
    let result = job
        .effect("issue", async { Ok("request".into()) }, |_| async {
            Err(DeliveryError::Unknown("lost receipt".into()))
        })
        .await;
    assert!(q.resolve(job.id, "issue", Some("issue-1")).await.is_err());
    job.finish(result.map(drop), 2).await?;
    q.resolve(job.id, "issue", Some("issue-1")).await?;
    assert!(q.resolve(job.id, "issue", None).await.is_err());
    let recovered = q.claim(now()).await?.unwrap();
    let confirmed = recovered
        .effect("issue", async { panic!("prepared twice") }, |_| async {
            panic!("sent twice")
        })
        .await?;
    assert_eq!(confirmed.remote, "issue-1");
    Ok(())
}

#[tokio::test]
async fn test_expired_worker_cannot_replace_response_or_dispatch() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let old = q.claim(0).await?.unwrap();
    let result = old
        .prepare(async {
            // Simulate recovery while the first provider call is still pending.
            let current = q.claim(LEASE + 1).await?.unwrap();
            current.prepare(async { Ok("new answer".into()) }).await?;
            Ok("stale answer".into())
        })
        .await;
    assert_eq!(result.unwrap_err().to_string(), "lost job lease");
    let err = old
        .effect("reply", async { Ok("stale".into()) }, |_| async {
            panic!("expired owner dispatched an action")
        })
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "lost job lease");
    let current = q.claim(2 * LEASE + 2).await?.unwrap();
    assert_eq!(
        current
            .prepare(async { panic!("lost prepared response") })
            .await?,
        "new answer"
    );
    Ok(())
}

#[tokio::test]
async fn test_drain_timeout_during_send_requires_reconciliation_after_restart() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("jobs.db");
    let q = Queue::open(&path, "bot")
        .await?
        .with_drain_timeout(Duration::from_millis(10));
    accept(&q, 1, 1, "new").await?;
    let started = tokio::sync::Notify::new();
    let run = q.run(
        std::future::pending(),
        |job| {
            let started = &started;
            async move {
                job.effect("reply", async { Ok("text".into()) }, |_| async {
                    started.notify_one();
                    std::future::pending().await
                })
                .await?;
                Ok(())
            }
        },
        async {
            started.notified().await;
            Ok(())
        },
    );
    let err = timeout(Duration::from_secs(3), run).await?.unwrap_err();
    assert!(err.to_string().contains("drain expired"));
    assert_eq!(status(&q).await?, "sending");
    drop(q);
    let reopened = Queue::open(&path, "bot").await?;
    assert!(reopened.claim(now() + LEASE + 1).await?.is_none());
    assert_eq!(status(&reopened).await?, "unknown");
    Ok(())
}

#[tokio::test]
async fn test_failed_claim_stops_worker_without_losing_event() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    q.conn
        .lock()
        .await
        .execute_batch(
            "CREATE TRIGGER broken BEFORE UPDATE OF owner ON jobs
         BEGIN SELECT RAISE(ABORT,'claim failed'); END;",
        )
        .await?;
    let run = q.run(
        std::future::pending(),
        |_| async { panic!("unclaimed job") },
        std::future::pending(),
    );
    let err = timeout(Duration::from_secs(3), run).await?.unwrap_err();
    assert!(err.to_string().contains("claim failed"));
    assert_eq!(status(&q).await?, "pending");
    q.conn
        .lock()
        .await
        .execute("DROP TRIGGER broken", ())
        .await?;
    let recovered = q.claim(1).await?.unwrap();
    assert_eq!(recovered.attempts, 1);
    Ok(())
}

#[tokio::test]
async fn test_missing_receipt_update_keeps_send_fenced_until_correct_action_resolved() -> Result<()>
{
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let job = q.claim(1).await?.unwrap();
    q.conn.lock().await.execute_batch(
        "CREATE TRIGGER lost BEFORE UPDATE OF remote ON actions BEGIN SELECT RAISE(IGNORE); END;"
    ).await?;
    let err = job
        .effect("reply:0", async { Ok("hello".into()) }, |_| async {
            Ok("42".into())
        })
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "receipt conflict");
    job.finish(Err(err), 2).await?;
    q.conn.lock().await.execute("DROP TRIGGER lost", ()).await?;
    assert!(q.resolve(job.id, "reply:1", Some("42")).await.is_err());
    assert_eq!(status(&q).await?, "unknown");
    q.resolve(job.id, "reply:0", Some("42")).await?;
    assert_eq!(status(&q).await?, "retry");
    Ok(())
}

#[tokio::test]
async fn test_exhausted_retry_budget_unblocks_next_event_in_order() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    accept(&q, 1, 2, "new").await?;
    let mut at = 0;
    for attempt in 1..=8 {
        let job = q.claim(at).await?.unwrap();
        assert_eq!(job.message, 1);
        assert_eq!(job.attempts, attempt);
        job.finish(Err(anyhow::anyhow!("provider down")), at)
            .await?;
        if attempt < 8 {
            at += 1 << attempt;
            assert!(q.claim(at - 1).await?.is_none());
        }
    }
    assert_eq!(status(&q).await?, "failed");
    assert_eq!(q.claim(at).await?.unwrap().message, 2);
    Ok(())
}

#[tokio::test]
async fn test_ingest_clean_exit_reports_unexpected_transport_stop() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    let err = q
        .run(
            async { Ok(()) },
            |_| async { Ok(()) },
            std::future::pending(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("transport stopped unexpectedly"));
    Ok(())
}

#[tokio::test]
async fn test_worker_finish_error_stops_supervisor_loop() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    let err = q
        .run(
            std::future::pending(),
            |job| async move {
                job.queue
                    .conn
                    .lock()
                    .await
                    .execute("UPDATE jobs SET owner=NULL WHERE id=?", [job.id])
                    .await?;
                Ok(())
            },
            std::future::pending(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("lost job lease"));
    Ok(())
}

#[tokio::test]
async fn test_measure_failure_stops_supervisor_loop() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    q.conn.lock().await.execute("DROP TABLE jobs", ()).await?;
    let err = q
        .run(
            std::future::pending(),
            |_| async { Ok(()) },
            std::future::pending(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no such table"));
    Ok(())
}

#[tokio::test]
async fn test_worker_timeout_marks_job_for_retry() -> Result<()> {
    let q = Queue::open(":memory:", "bot")
        .await?
        .with_worker_timeout(Duration::from_millis(20));
    accept(&q, 1, 1, "new").await?;
    let started = tokio::sync::Notify::new();
    let stop = async {
        started.notified().await;
        for _ in 0..50 {
            if status(&q).await? == "retry" {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("job did not transition to retry")
    };
    q.run(
        std::future::pending(),
        |_| {
            let started = &started;
            async move {
                started.notify_one();
                std::future::pending::<Result<()>>().await
            }
        },
        stop,
    )
    .await?;
    let conn = q.conn.lock().await;
    let row = conn
        .query("SELECT state,reason FROM jobs", ())
        .await?
        .next()
        .await?
        .unwrap();
    assert_eq!(row.get::<String>(0)?, "retry");
    assert!(row.get::<String>(1)?.contains("deadline has elapsed"));
    Ok(())
}

#[tokio::test]
async fn test_drain_preserves_first_worker_error_across_multiple_jobs() -> Result<()> {
    let q = Queue::open(":memory:", "bot").await?;
    accept(&q, 1, 1, "new").await?;
    accept(&q, 2, 2, "new").await?;
    let started = std::sync::atomic::AtomicUsize::new(0);
    let both_started = tokio::sync::Notify::new();
    let err = q
        .run(
            std::future::pending(),
            |job| {
                let started = &started;
                let both_started = &both_started;
                async move {
                    if started.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                        both_started.notify_one();
                    }
                    if job.chat == 1 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        job.queue
                            .conn
                            .lock()
                            .await
                            .execute("UPDATE jobs SET owner=NULL WHERE id=?", [job.id])
                            .await?;
                        Ok(())
                    } else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Ok(())
                    }
                }
            },
            async {
                both_started.notified().await;
                Ok(())
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("lost job lease"));
    Ok(())
}
