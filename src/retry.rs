//! Retry with doubling delays for fallible async operations.

use std::future::Future;
use std::time::Duration;

/// Runs `operation` up to `attempts` times (at least once). After each failure except the last
/// it waits, starting with `initial_delay` and doubling the wait every time. Returns the result
/// of the final attempt.
pub async fn retry_with_backoff<T, E, F, Fut>(
    attempts: u32,
    initial_delay: Duration,
    mut operation: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut delay = initial_delay;
    for _ in 1..attempts {
        if let Ok(value) = operation().await {
            return Ok(value);
        }
        tokio::time::sleep(delay).await;
        delay = delay.saturating_mul(2);
    }
    operation().await
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::time::Instant;

    async fn run_attempts(attempts: u32, success_on: Option<u32>) -> (Result<u32, u32>, Vec<u64>) {
        let start = Instant::now();
        let mut calls = Vec::new();
        let result = retry_with_backoff(attempts, Duration::from_secs(1), || {
            calls.push(start.elapsed().as_secs());
            let number = calls.len() as u32;
            std::future::ready(if success_on == Some(number) {
                Ok(number)
            } else {
                Err(number)
            })
        })
        .await;
        (result, calls)
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_with_backoff_succeeds_after_transient_failures() {
        let (result, calls) = run_attempts(5, Some(3)).await;
        assert_eq!(result, Ok(3));
        assert_eq!(calls, [0, 1, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_with_backoff_returns_last_error_when_every_attempt_fails() {
        let (result, calls) = run_attempts(4, None).await;
        assert_eq!(result, Err(4));
        assert_eq!(calls, [0, 1, 3, 7]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_with_backoff_runs_once_when_attempts_is_zero() {
        assert_eq!(run_attempts(0, None).await, (Err(1), vec![0]));
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_with_backoff_accepts_success_on_the_final_call() {
        assert_eq!(run_attempts(2, Some(2)).await, (Ok(2), vec![0, 1]));
    }
}
