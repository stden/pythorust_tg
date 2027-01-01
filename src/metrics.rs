//! Prometheus metrics for Telegram Reader CLI.
//!
//! Exposes:
//! - `telegram_reader_command_duration_seconds` (histogram)
//! - `telegram_reader_command_total` (counter with status)
//! - `telegram_reader_command_inflight` (gauge)
//! - process metrics via `process` collector

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use futures::{stream::FuturesUnordered, StreamExt};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use once_cell::sync::Lazy;
#[cfg(target_os = "linux")]
use prometheus::process_collector::ProcessCollector;
use prometheus::{
    default_registry, register_histogram_vec, register_int_counter_vec, register_int_gauge_vec,
    Encoder, HistogramVec, IntCounterVec, IntGaugeVec, TextEncoder,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tracing::{error, info, warn};

#[cfg(target_os = "linux")]
static PROCESS_COLLECTOR: Lazy<()> = Lazy::new(|| {
    if let Err(err) = default_registry().register(Box::new(ProcessCollector::for_self())) {
        warn!("Failed to register process collector: {}", err);
    }
});

#[cfg(not(target_os = "linux"))]
static PROCESS_COLLECTOR: Lazy<()> = Lazy::new(|| {
    info!("Process collector is not supported on this platform, skipping registration.");
});

static COMMAND_DURATION: Lazy<HistogramVec> = Lazy::new(|| {
    // Exponential buckets from 50ms up to ~3 minutes.
    let buckets =
        prometheus::exponential_buckets(0.05, 2.0, 14).expect("failed to create histogram buckets");
    register_histogram_vec!(
        "telegram_reader_command_duration_seconds",
        "CLI command duration in seconds",
        &["command"],
        buckets
    )
    .expect("failed to register command duration histogram")
});

static COMMAND_TOTAL: Lazy<IntCounterVec> = Lazy::new(|| {
    register_int_counter_vec!(
        "telegram_reader_command_total",
        "Total command executions by status",
        &["command", "status"]
    )
    .expect("failed to register command counter")
});

static COMMAND_INFLIGHT: Lazy<IntGaugeVec> = Lazy::new(|| {
    register_int_gauge_vec!(
        "telegram_reader_command_inflight",
        "Number of in-flight commands",
        &["command"]
    )
    .expect("failed to register inflight gauge")
});

/// Ensure collectors are registered.
fn init_collectors() {
    Lazy::force(&PROCESS_COLLECTOR);
    Lazy::force(&COMMAND_DURATION);
    Lazy::force(&COMMAND_TOTAL);
    Lazy::force(&COMMAND_INFLIGHT);
}

/// Increment inflight gauge for a command.
pub fn record_command_start(command: &'static str) {
    init_collectors();
    COMMAND_INFLIGHT.with_label_values(&[command]).inc();
}

/// Record command completion with duration and status.
pub fn record_command_result(command: &'static str, duration: Duration, success: bool) {
    init_collectors();
    COMMAND_INFLIGHT.with_label_values(&[command]).dec();
    COMMAND_DURATION
        .with_label_values(&[command])
        .observe(duration.as_secs_f64());
    COMMAND_TOTAL
        .with_label_values(&[command, if success { "ok" } else { "error" }])
        .inc();
}

async fn metrics_response() -> Result<Response<Full<Bytes>>, Infallible> {
    let encoder = TextEncoder::new();
    let metric_families = prometheus::gather();
    let mut buffer = Vec::new();

    if let Err(err) = encoder.encode(&metric_families, &mut buffer) {
        error!("Failed to encode metrics: {}", err);
        return Ok(Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Full::from("encode error"))
            .unwrap());
    }

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(hyper::header::CONTENT_TYPE, encoder.format_type())
        .body(Full::from(buffer))
        .unwrap())
}

async fn handle_request(req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    match req.uri().path() {
        "/metrics" => metrics_response().await,
        _ => Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::new()))
            .unwrap()),
    }
}

/// Run the optional metrics endpoint until its owner finishes. Binding or
/// accepting a connection can fail, and the owner decides how to respond.
pub async fn serve(addr: SocketAddr) -> anyhow::Result<()> {
    init_collectors();
    let listener = TcpListener::bind(addr).await?;
    info!(addr = %listener.local_addr()?, "Prometheus metrics endpoint started");
    serve_listener(listener).await
}

const MAX_CONNECTIONS: usize = 32;
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(10);

/// Keep all read-only HTTP requests inside this future. At capacity, leave
/// clients in the OS accept queue until a slot opens. A slow or idle peer
/// cannot keep a slot indefinitely.
async fn serve_listener(listener: TcpListener) -> anyhow::Result<()> {
    let mut connections = FuturesUnordered::new();
    loop {
        tokio::select! {
            _ = connections.next(), if !connections.is_empty() => {}
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, peer) = accepted?;
                connections.push(serve_connection(stream, peer));
            }
        }
    }
}

async fn serve_connection(stream: TcpStream, peer: SocketAddr) {
    let connection =
        http1::Builder::new().serve_connection(TokioIo::new(stream), service_fn(handle_request));
    match timeout(SCRAPE_TIMEOUT, connection).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!(%peer, %err, "Metrics connection error"),
        Err(_) => warn!(%peer, "Metrics connection timed out"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[test]
    fn records_successful_command_metrics() {
        let cmd = "test_command_metrics_success";

        record_command_start(cmd);
        assert_eq!(COMMAND_INFLIGHT.with_label_values(&[cmd]).get(), 1);

        record_command_result(cmd, Duration::from_millis(120), true);

        assert_eq!(COMMAND_INFLIGHT.with_label_values(&[cmd]).get(), 0);
        assert_eq!(COMMAND_TOTAL.with_label_values(&[cmd, "ok"]).get(), 1);
        assert_eq!(
            COMMAND_DURATION
                .with_label_values(&[cmd])
                .get_sample_count(),
            1
        );
    }

    #[test]
    fn records_failed_command_metrics() {
        let cmd = "test_command_metrics_error";

        record_command_start(cmd);
        record_command_result(cmd, Duration::from_secs(2), false);

        assert_eq!(COMMAND_TOTAL.with_label_values(&[cmd, "error"]).get(), 1);
        assert_eq!(
            COMMAND_DURATION
                .with_label_values(&[cmd])
                .get_sample_count(),
            1
        );
    }

    #[tokio::test]
    async fn metrics_response_contains_registered_metrics() {
        let cmd = "test_metrics_response";
        record_command_start(cmd);
        record_command_result(cmd, Duration::from_millis(10), true);

        let response = metrics_response().await.expect("metrics response");
        assert_eq!(response.status(), StatusCode::OK);

        let body_bytes = response
            .into_body()
            .collect()
            .await
            .expect("collect metrics body")
            .to_bytes();
        let text = String::from_utf8(body_bytes.to_vec()).expect("utf-8 metrics body");
        assert!(text.contains("telegram_reader_command_total"));
        assert!(text.contains(cmd));
    }

    #[test]
    fn multiple_commands_tracked_separately() {
        let cmd1 = "test_cmd_separate_1";
        let cmd2 = "test_cmd_separate_2";

        record_command_start(cmd1);
        record_command_start(cmd2);

        assert_eq!(COMMAND_INFLIGHT.with_label_values(&[cmd1]).get(), 1);
        assert_eq!(COMMAND_INFLIGHT.with_label_values(&[cmd2]).get(), 1);

        record_command_result(cmd1, Duration::from_millis(50), true);

        assert_eq!(COMMAND_INFLIGHT.with_label_values(&[cmd1]).get(), 0);
        assert_eq!(COMMAND_INFLIGHT.with_label_values(&[cmd2]).get(), 1);

        record_command_result(cmd2, Duration::from_millis(100), false);

        assert_eq!(COMMAND_INFLIGHT.with_label_values(&[cmd2]).get(), 0);
    }

    #[test]
    fn command_duration_recorded() {
        let cmd = "test_duration_recording";

        record_command_start(cmd);
        record_command_result(cmd, Duration::from_secs_f64(0.5), true);

        let count = COMMAND_DURATION
            .with_label_values(&[cmd])
            .get_sample_count();
        assert!(count >= 1);

        let sum = COMMAND_DURATION.with_label_values(&[cmd]).get_sample_sum();
        assert!(sum >= 0.5);
    }

    #[test]
    fn init_collectors_can_be_called_multiple_times() {
        init_collectors();
        init_collectors();
        init_collectors();
        // Should not panic
    }

    #[test]
    fn records_multiple_success_and_failure() {
        let cmd = "test_multi_status";

        record_command_start(cmd);
        record_command_result(cmd, Duration::from_millis(10), true);

        record_command_start(cmd);
        record_command_result(cmd, Duration::from_millis(20), true);

        record_command_start(cmd);
        record_command_result(cmd, Duration::from_millis(30), false);

        assert!(COMMAND_TOTAL.with_label_values(&[cmd, "ok"]).get() >= 2);
        assert!(COMMAND_TOTAL.with_label_values(&[cmd, "error"]).get() >= 1);
    }

    #[tokio::test]
    async fn metrics_response_has_correct_content_type() {
        let response = metrics_response().await.expect("metrics response");

        let content_type = response.headers().get(hyper::header::CONTENT_TYPE);
        assert!(content_type.is_some());

        let ct_str = content_type.unwrap().to_str().unwrap();
        assert!(ct_str.contains("text/plain") || ct_str.contains("text/"));
    }

    #[tokio::test]
    async fn metrics_response_contains_duration_histogram() {
        let cmd = "test_histogram_check";
        record_command_start(cmd);
        record_command_result(cmd, Duration::from_millis(100), true);

        let response = metrics_response().await.expect("metrics response");
        let body_bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body_bytes.to_vec()).unwrap();

        assert!(text.contains("telegram_reader_command_duration_seconds"));
    }

    #[tokio::test]
    async fn metrics_response_contains_inflight_gauge() {
        // IntGaugeVec exports no time series until a labeled child exists, so a
        // command must be recorded as in-flight before the gauge appears. Without
        // this the test only passed when another test in the same process happened
        // to touch the gauge first (order-dependent flake).
        let cmd = "test_inflight_check";
        record_command_start(cmd);

        let response = metrics_response().await.expect("metrics response");
        let body_bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body_bytes.to_vec()).unwrap();

        assert!(text.contains("telegram_reader_command_inflight"));
    }

    /// Send a bare HTTP/1.1 GET and return the raw response text.
    async fn http_get(addr: SocketAddr, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to metrics server");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("read response");
        response
    }

    #[tokio::test]
    async fn test_serve_listener_answers_metrics_and_unknown_paths() {
        record_command_start("test_serve_listener_command");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let (metrics, missing) = tokio::select! {
            result = serve_listener(listener) => panic!("unexpected server exit: {result:?}"),
            responses = async { (http_get(addr, "/metrics").await, http_get(addr, "/nope").await) } => responses,
        };

        assert!(metrics.starts_with("HTTP/1.1 200 OK"), "{metrics}");
        assert!(metrics.contains("text/plain"), "{metrics}");
        assert!(metrics.contains("test_serve_listener_command"));
        assert!(missing.starts_with("HTTP/1.1 404 Not Found"), "{missing}");
    }

    #[tokio::test]
    async fn test_serve_reports_address_in_use() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = taken.local_addr().expect("local addr");

        let result = serve(addr).await;

        assert!(result.is_err(), "binding an occupied port must fail");
    }

    #[tokio::test]
    async fn server_lifetime_includes_active_scrapes_and_closes_idle_connections() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");

        let cmd = "test_owned_server_command";
        record_command_start(cmd);
        record_command_result(cmd, Duration::from_millis(5), true);

        let mut idle = tokio::select! {
            biased;
            result = serve_listener(listener) => panic!("unexpected server exit: {result:?}"),
            stream = async {
                let idle = TcpStream::connect(addr).await.expect("idle peer");
                let response = http_get(addr, "/metrics").await;
                assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
                assert!(response.contains(cmd));
                idle
            } => stream,
        };
        let count = timeout(Duration::from_secs(1), idle.read(&mut [0u8]))
            .await
            .expect("server left an idle connection running")
            .expect("read EOF");
        assert_eq!(count, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_peer_releases_a_slot_after_the_scrape_timeout() -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut idle = TcpStream::connect(listener.local_addr()?).await?;
        let (stream, peer) = listener.accept().await?;
        let started = tokio::time::Instant::now();
        serve_connection(stream, peer).await;
        assert_eq!(started.elapsed(), SCRAPE_TIMEOUT);
        assert_eq!(idle.read(&mut [0u8]).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn malformed_http_request_logs_connection_error_without_panicking() -> anyhow::Result<()>
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        let (stream, peer) = listener.accept().await?;
        client.write_all(b"NOT VALID HTTP\r\n\r\n").await?;
        client.shutdown().await?;
        serve_connection(stream, peer).await;
        let _ = client.read(&mut [0u8]).await?;
        Ok(())
    }
}
