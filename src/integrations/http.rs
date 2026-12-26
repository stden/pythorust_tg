//! Reusable transport policy. Retry only explicit transient provider responses.
//! A request without a response may have reached the server.
use crate::{queue::Permanent, Error, Result};
use prometheus::{register_histogram_vec, register_int_counter_vec, HistogramVec, IntCounterVec};
use reqwest::{Client, ClientBuilder, RequestBuilder, Response, StatusCode};
use std::{
    sync::LazyLock,
    time::{Duration, SystemTime},
};
use tokio::sync::Semaphore;

static TIME: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "telegram_provider_seconds",
        "Provider waits and calls",
        &["provider", "stage"]
    )
    .expect("provider timers")
});
static RETRIES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "telegram_provider_retries_total",
        "Transient retries",
        &["provider"]
    )
    .expect("retries")
});
pub fn builder() -> ClientBuilder {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
}
pub fn openai_sdk(
    config: async_openai::config::OpenAIConfig,
) -> Result<async_openai::Client<async_openai::config::OpenAIConfig>> {
    let http = builder()
        .build()
        .map_err(|e| Error::ConnectionError(e.to_string()))?;
    Ok(async_openai::Client::with_config(config).with_http_client(http))
}
pub fn permanent(status: StatusCode) -> bool {
    status.is_client_error() && !matches!(status.as_u16(), 408 | 429)
}
pub fn worker_error(e: Error) -> anyhow::Error {
    match e {
        Error::RateLimited(d) => crate::queue::RetryAfter(d).into(),
        Error::ProviderRejected(_) | Error::InvalidArgument(_) => Permanent(e.to_string()).into(),
        _ => e.into(),
    }
}
fn requested_wait(retry_after: Option<&str>) -> Option<Duration> {
    retry_after.and_then(|s| {
        s.parse::<u64>().ok().map(Duration::from_secs).or_else(|| {
            httpdate::parse_http_date(s)
                .ok()?
                .duration_since(SystemTime::now())
                .ok()
        })
    })
}
fn delay(attempt: u32, retry_after: Option<&str>, jitter: u64) -> Option<Duration> {
    if attempt >= 2 {
        return None;
    }
    let minimum = requested_wait(retry_after).unwrap_or_default();
    let wait = Duration::from_millis((250 << attempt) + jitter % 200).max(minimum);
    (wait <= Duration::from_secs(10)).then_some(wait)
}
pub struct Provider {
    name: &'static str,
    slots: Semaphore,
}
impl Provider {
    const fn new(name: &'static str, limit: usize) -> Self {
        Self {
            name,
            slots: Semaphore::const_new(limit),
        }
    }
    pub async fn request(&self, req: RequestBuilder) -> Result<Response> {
        self.send(self.name, req).await
    }
    pub async fn send(&self, operation: &str, req: RequestBuilder) -> Result<Response> {
        self.execute(operation, req, true).await
    }
    pub(super) async fn execute(
        &self,
        operation: &str,
        mut req: RequestBuilder,
        retry: bool,
    ) -> Result<Response> {
        let waiting = TIME.with_label_values(&[self.name, "wait"]).start_timer();
        let _slot = tokio::time::timeout(Duration::from_secs(15), self.slots.acquire())
            .await
            .map_err(|_| Error::ConnectionError("provider capacity timeout".into()))?
            .map_err(|e| Error::ConnectionError(e.to_string()))?;
        waiting.observe_duration();
        let _timer = TIME
            .with_label_values(&[self.name, "request"])
            .start_timer();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut attempt = 0;
        loop {
            let next = if retry { req.try_clone() } else { None };
            let response = req
                .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
                .send()
                .await
                .map_err(|e| {
                    Error::ConnectionError(format!(
                        "{} request failed: {}",
                        operation,
                        e.without_url()
                    ))
                })?;
            let status = response.status();
            if !matches!(status.as_u16(), 408 | 429 | 502 | 503 | 504) {
                return Ok(response);
            }
            let after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok());
            if !retry {
                if let Some(wait) = requested_wait(after) {
                    return Err(Error::RateLimited(wait));
                }
                return Ok(response);
            }
            let (Some(next), Some(wait)) = (next, delay(attempt, after, rand::random())) else {
                return Ok(response);
            };
            if tokio::time::Instant::now() + wait >= deadline {
                return Ok(response);
            }
            drop(response);
            RETRIES.with_label_values(&[self.name]).inc();
            tokio::time::sleep(wait).await;
            req = next;
            attempt += 1;
        }
    }
}
pub static OPENAI: Provider = Provider::new("OpenAI", 4);
pub static CLAUDE: Provider = Provider::new("Claude", 4);
pub static GEMINI: Provider = Provider::new("Gemini", 4);
pub static OLLAMA: Provider = Provider::new("Ollama", 2);
pub static YANDEX: Provider = Provider::new("Yandex", 4);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_rate_limit_budget_and_permanent_status() {
        assert_eq!(delay(0, Some("2"), 0), Some(Duration::from_secs(2)));
        assert_eq!(delay(1, None, 0), Some(Duration::from_millis(500)));
        assert_eq!(delay(2, None, 0), None);
        assert_eq!(delay(0, Some("300"), 0), None);
        for n in [400, 401, 403, 422] {
            assert!(permanent(StatusCode::from_u16(n).unwrap()));
        }
        for n in [408, 429, 502, 503] {
            assert!(!permanent(StatusCode::from_u16(n).unwrap()));
        }
    }

    #[test]
    fn worker_error_requested_wait_and_openai_sdk_branches() {
        assert!(openai_sdk(async_openai::config::OpenAIConfig::new()).is_ok());

        let rate = worker_error(Error::RateLimited(Duration::from_secs(7)));
        assert_eq!(
            rate.downcast_ref::<crate::queue::RetryAfter>().unwrap().0,
            Duration::from_secs(7)
        );
        let rejected = worker_error(Error::ProviderRejected("bad".into()));
        assert!(rejected.is::<Permanent>());
        let invalid = worker_error(Error::InvalidArgument("missing".into()));
        assert!(invalid.is::<Permanent>());
        let conn = worker_error(Error::ConnectionError("down".into()));
        assert!(!conn.is::<Permanent>());

        let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(5));
        assert!(requested_wait(Some(&future)).is_some());
        assert_eq!(requested_wait(Some("Thu, 01 Jan 1970 00:00:00 GMT")), None);
        assert_eq!(requested_wait(Some("not-a-date")), None);
    }

    #[tokio::test]
    async fn provider_execute_retries_transient_and_respects_no_retry() {
        let server = httpmock::MockServer::start_async().await;
        let first_503 = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/flaky");
            then.status(503).header("Retry-After", "0");
        });
        let client = builder().build().unwrap();
        let provider = Provider::new("Test", 1);

        let resp = provider
            .execute(
                "Op",
                client.get(format!("{}/flaky", server.base_url())),
                true,
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(first_503.calls(), 3);

        let no_retry_429 = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/limited");
            then.status(429).header("Retry-After", "3");
        });
        let err = provider
            .execute(
                "Op",
                client.get(format!("{}/limited", server.base_url())),
                false,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::RateLimited(d) if d == Duration::from_secs(3)));
        no_retry_429.assert_calls(1);

        let no_header_429 = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/limited-plain");
            then.status(429);
        });
        let plain_resp = provider
            .execute(
                "Op",
                client.get(format!("{}/limited-plain", server.base_url())),
                false,
            )
            .await
            .unwrap();
        assert_eq!(plain_resp.status(), StatusCode::TOO_MANY_REQUESTS);
        no_header_429.assert_calls(1);

        let err_conn = provider
            .request(client.get(format!("{}/down", crate::test_support::unreachable_url())))
            .await
            .unwrap_err();
        assert!(matches!(err_conn, Error::ConnectionError(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn provider_capacity_timeout() {
        let provider = Provider::new("CapTest", 1);
        let held = provider.slots.acquire().await.unwrap();
        let client = builder().build().unwrap();
        let err = provider
            .execute("Op", client.get("http://127.0.0.1:9/noop"), false)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ref msg) if msg.contains("capacity timeout")));
        drop(held);
    }

    #[tokio::test]
    async fn provider_retry_deadline_skips_long_retry() {
        let client = builder().build().unwrap();
        let provider = Provider::new("CapTest", 1);
        let server = httpmock::MockServer::start_async().await;
        let retry_long = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/slow-retry");
            then.status(503).header("Retry-After", "120");
        });
        let resp = provider
            .execute(
                "Op",
                client.get(format!("{}/slow-retry", server.base_url())),
                true,
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        retry_long.assert_calls(1);
    }
}
