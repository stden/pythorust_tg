//! Shared service startup and shutdown for the durable consumers.
use crate::queue::Queue;
use anyhow::Result;

pub async fn open_queue(service: &str, account: i64) -> Result<Queue> {
    let path =
        std::env::var_os("TELEGRAM_QUEUE_FILE").unwrap_or_else(|| "telegram-jobs.sqlite3".into());
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    Ok(Queue::open(path, &format!("{service}:{account}"))
        .await?
        .with_drain_timeout(drain_timeout()?))
}

pub fn drain_timeout() -> Result<std::time::Duration> {
    let drain = std::env::var("TELEGRAM_DRAIN_SECONDS")
        .unwrap_or_else(|_| "20".into())
        .parse::<u64>()?;
    anyhow::ensure!(
        (1..=120).contains(&drain),
        "TELEGRAM_DRAIN_SECONDS must be 1..120"
    );
    Ok(std::time::Duration::from_secs(drain))
}
pub async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! { result=tokio::signal::ctrl_c()=>result?, _=term.recv()=>{} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

/// Enable the existing Prometheus endpoint in standalone consumers too.
/// A failed metrics listener cannot cancel an in-progress write.
pub async fn with_metrics<T>(work: impl std::future::Future<Output = T>) -> T {
    with_metrics_addr(std::env::var("METRICS_ADDR").ok().as_deref(), work).await
}
pub async fn with_metrics_addr<T>(
    addr: Option<&str>,
    work: impl std::future::Future<Output = T>,
) -> T {
    let Some(addr) = addr else { return work.await };
    let Ok(socket) = addr.parse() else {
        tracing::warn!("invalid METRICS_ADDR");
        return work.await;
    };
    tokio::pin!(work);
    tokio::select! {
        biased;
        result=crate::metrics::serve(socket)=>{
            tracing::error!(?result,"metrics endpoint stopped");
            work.await
        }
        result=&mut work=>result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::isolated;

    #[test]
    fn drain_timeout_default_is_20s() {
        if isolated(&[("TELEGRAM_DRAIN_SECONDS", None)]) {
            assert_eq!(drain_timeout().unwrap(), std::time::Duration::from_secs(20));
        }
    }

    #[test]
    fn drain_timeout_accepts_custom_seconds() {
        if isolated(&[("TELEGRAM_DRAIN_SECONDS", Some("5"))]) {
            assert_eq!(drain_timeout().unwrap(), std::time::Duration::from_secs(5));
        }
    }

    #[test]
    fn drain_timeout_rejects_zero() {
        if isolated(&[("TELEGRAM_DRAIN_SECONDS", Some("0"))]) {
            assert!(drain_timeout().is_err());
        }
    }

    #[test]
    fn drain_timeout_rejects_above_upper_bound() {
        if isolated(&[("TELEGRAM_DRAIN_SECONDS", Some("121"))]) {
            assert!(drain_timeout().is_err());
        }
    }

    #[test]
    fn drain_timeout_rejects_non_numeric() {
        if isolated(&[("TELEGRAM_DRAIN_SECONDS", Some("not-a-number"))]) {
            assert!(drain_timeout().is_err());
        }
    }

    #[tokio::test]
    async fn open_queue_creates_queue_file_in_isolated_dir() -> Result<()> {
        if isolated(&[
            ("TELEGRAM_QUEUE_FILE", None),
            ("TELEGRAM_DRAIN_SECONDS", Some("5")),
        ]) {
            let _q = open_queue("svc", 7).await?;
            assert!(std::path::Path::new("telegram-jobs.sqlite3").exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn with_metrics_and_with_metrics_addr_cover_all_paths() -> Result<()> {
        assert_eq!(with_metrics_addr(None, async { 11 }).await, 11);
        assert_eq!(
            with_metrics_addr(Some("invalid-addr"), async { 22 }).await,
            22
        );

        let occupied = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = occupied.local_addr()?.to_string();
        assert_eq!(with_metrics_addr(Some(&addr), async { 33 }).await, 33);

        if isolated(&[("METRICS_ADDR", None)]) {
            assert_eq!(with_metrics(async { 44 }).await, 44);
        }
        Ok(())
    }
}
