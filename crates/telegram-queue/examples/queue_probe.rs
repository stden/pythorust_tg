//! Offline latency probe for the actual scheduler and SQLite transactions.
//! No external calls. Delay is injected only at the provider boundary.
use anyhow::Result;
use std::{
    future::pending,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use telegram_queue::Queue;
use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    for (dialogs, latency, transient) in [
        (1, 0, false),
        (4, 0, false),
        (1, 50, false),
        (4, 50, false),
        (4, 50, true),
    ] {
        let directory = tempfile::tempdir()?;
        let q = Queue::open(directory.path().join("probe.db"), "probe").await?;
        let start = Instant::now();
        for n in 0..16 {
            q.ingest(
                n % dialogs,
                n,
                &format!("event-{n}"),
                "probe",
                Some(n),
                None,
            )
            .await?;
        }
        let ingest_time = start.elapsed();
        let finished = Notify::new();
        let processed = AtomicUsize::new(0);
        let calls = AtomicUsize::new(0);
        let workers = Instant::now();
        let run = q.run(
            pending(),
            |job| {
                let (finished, calls, processed) = (&finished, &calls, &processed);
                async move {
                    let text = job
                        .prepare(async {
                            if calls.fetch_add(1, Ordering::Relaxed) == 0 && transient {
                                anyhow::bail!("temporary failure");
                            }
                            if latency != 0 {
                                sleep(Duration::from_millis(latency)).await;
                            }
                            Ok("answer".to_string())
                        })
                        .await?;
                    job.effect("send", async { Ok(text) }, |_| async {
                        Ok("fixture".to_string())
                    })
                    .await?;
                    if processed.fetch_add(1, Ordering::Relaxed) == 15 {
                        finished.notify_one();
                    }
                    Ok(())
                }
            },
            async {
                finished.notified().await;
                Ok(())
            },
        );
        timeout(Duration::from_secs(15), run).await??;
        println!(
            "dialogs={dialogs} simulated_ms={latency} calls={} ingest={ingest_time:?} drain={:?}",
            calls.into_inner(),
            workers.elapsed()
        );
    }
    Ok(())
}
