//! HTTP Benchmark Tool (wrk analog).
//!
//! Simple and fast HTTP benchmark in Rust.
//!
//! Usage:
//!   http_bench <url> -c <connections> -d <duration> -t <threads>
//!
//! Examples:
//!   cargo run --release --bin http_bench -- https://httpbin.org/get -c 10 -d 5
//!   cargo run --release --bin http_bench -- https://example.com -c 100 -d 30 -t 4

use anyhow::Result;
use clap::Parser;
use reqwest::Client;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::time::timeout;

#[derive(Parser)]
#[command(name = "http_bench")]
#[command(about = "HTTP benchmark utility (wrk analog)", long_about = None)]
struct Cli {
    /// URL to test.
    url: String,

    /// Number of concurrent connections.
    #[arg(short = 'c', long, default_value = "10")]
    connections: usize,

    /// Test duration in seconds.
    #[arg(short = 'd', long, default_value = "10")]
    duration: u64,

    /// Number of workers (Tokio tasks).
    #[arg(short = 't', long, default_value = "2")]
    threads: usize,

    /// Request timeout in seconds.
    #[arg(long, default_value = "30")]
    timeout: u64,

    /// HTTP method (GET, POST, PUT, DELETE).
    #[arg(short = 'm', long, default_value = "GET")]
    method: String,

    /// Request body (for POST/PUT).
    #[arg(short = 'b', long)]
    body: Option<String>,

    /// Headers in "Key: Value" format (can be repeated).
    #[arg(short = 'H', long)]
    header: Vec<String>,

    /// Show progress.
    #[arg(long)]
    progress: bool,
}

/// Benchmark statistics.
#[derive(Default)]
struct Stats {
    requests: AtomicU64,
    success: AtomicU64,
    errors: AtomicU64,
    total_latency_us: AtomicU64,
    min_latency_us: AtomicU64,
    max_latency_us: AtomicU64,
    bytes_received: AtomicU64,
    status_2xx: AtomicU64,
    status_3xx: AtomicU64,
    status_4xx: AtomicU64,
    status_5xx: AtomicU64,
}

impl Stats {
    fn new() -> Self {
        Self {
            min_latency_us: AtomicU64::new(u64::MAX),
            ..Default::default()
        }
    }

    fn record_request(&self, latency_us: u64, bytes: u64, status: u16) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.success.fetch_add(1, Ordering::Relaxed);
        self.total_latency_us
            .fetch_add(latency_us, Ordering::Relaxed);
        self.bytes_received.fetch_add(bytes, Ordering::Relaxed);

        // Update min latency
        let mut current = self.min_latency_us.load(Ordering::Relaxed);
        while latency_us < current {
            match self.min_latency_us.compare_exchange_weak(
                current,
                latency_us,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(c) => current = c,
            }
        }

        // Update max latency
        let mut current = self.max_latency_us.load(Ordering::Relaxed);
        while latency_us > current {
            match self.max_latency_us.compare_exchange_weak(
                current,
                latency_us,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(c) => current = c,
            }
        }

        // Status code distribution
        match status {
            200..=299 => self.status_2xx.fetch_add(1, Ordering::Relaxed),
            300..=399 => self.status_3xx.fetch_add(1, Ordering::Relaxed),
            400..=499 => self.status_4xx.fetch_add(1, Ordering::Relaxed),
            500..=599 => self.status_5xx.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
    }

    fn record_error(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.errors.fetch_add(1, Ordering::Relaxed);
    }
}

/// Execute one HTTP request.
async fn make_request(
    client: &Client,
    url: &str,
    method: &str,
    body: Option<&str>,
    request_timeout: Duration,
) -> Result<(u64, u64, u16)> {
    let start = Instant::now();

    let request = match method.to_uppercase().as_str() {
        "GET" => client.get(url),
        "POST" => {
            let mut req = client.post(url);
            if let Some(b) = body {
                req = req.body(b.to_string());
            }
            req
        }
        "PUT" => {
            let mut req = client.put(url);
            if let Some(b) = body {
                req = req.body(b.to_string());
            }
            req
        }
        "DELETE" => client.delete(url),
        "HEAD" => client.head(url),
        _ => client.get(url),
    };

    let response = timeout(request_timeout, request.send()).await??;
    let status = response.status().as_u16();
    let bytes = response.bytes().await?.len() as u64;

    let latency_us = start.elapsed().as_micros() as u64;

    Ok((latency_us, bytes, status))
}

/// Worker that executes requests.
#[allow(clippy::too_many_arguments)]
async fn worker(
    client: Client,
    url: String,
    method: String,
    body: Option<String>,
    stats: Arc<Stats>,
    semaphore: Arc<Semaphore>,
    running: Arc<AtomicUsize>,
    request_timeout: Duration,
) {
    while running.load(Ordering::Relaxed) == 1 {
        let _permit = semaphore.acquire().await.unwrap();

        match make_request(&client, &url, &method, body.as_deref(), request_timeout).await {
            Ok((latency, bytes, status)) => {
                stats.record_request(latency, bytes, status);
            }
            Err(_) => {
                stats.record_error();
            }
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

fn format_latency(us: u64) -> String {
    if us >= 1_000_000 {
        format!("{:.2}s", us as f64 / 1_000_000.0)
    } else if us >= 1_000 {
        format!("{:.2}ms", us as f64 / 1_000.0)
    } else {
        format!("{}us", us)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if !run(cli).await? {
        std::process::exit(1);
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<bool> {
    // Build the client with headers.
    let mut client_builder = Client::builder()
        .pool_max_idle_per_host(cli.connections)
        .timeout(Duration::from_secs(cli.timeout))
        .user_agent("http_bench/1.0");

    // Parse headers.
    let mut headers = reqwest::header::HeaderMap::new();
    for h in &cli.header {
        if let Some((key, value)) = h.split_once(':') {
            if let (Ok(k), Ok(v)) = (
                reqwest::header::HeaderName::try_from(key.trim()),
                reqwest::header::HeaderValue::from_str(value.trim()),
            ) {
                headers.insert(k, v);
            }
        }
    }
    client_builder = client_builder.default_headers(headers);

    let client = client_builder.build()?;

    // Check URL availability.
    println!("🔍 Проверяю доступность {}...", cli.url);
    match client.get(&cli.url).send().await {
        Ok(resp) => {
            println!("✅ URL доступен (HTTP {})\n", resp.status());
        }
        Err(e) => {
            eprintln!("❌ Ошибка подключения: {}", e);
            return Ok(false);
        }
    }

    let stats = Arc::new(Stats::new());
    let semaphore = Arc::new(Semaphore::new(cli.connections));
    let running = Arc::new(AtomicUsize::new(1));

    println!("🚀 Запуск бенчмарка:");
    println!("   URL: {}", cli.url);
    println!("   Метод: {}", cli.method);
    println!("   Соединений: {}", cli.connections);
    println!("   Потоков: {}", cli.threads);
    println!("   Длительность: {}s\n", cli.duration);

    let start = Instant::now();

    // Start workers.
    let mut handles = Vec::new();
    for _ in 0..cli.threads {
        let client = client.clone();
        let url = cli.url.clone();
        let method = cli.method.clone();
        let body = cli.body.clone();
        let stats = Arc::clone(&stats);
        let semaphore = Arc::clone(&semaphore);
        let running = Arc::clone(&running);
        let request_timeout = Duration::from_secs(cli.timeout);

        handles.push(tokio::spawn(async move {
            worker(
                client,
                url,
                method,
                body,
                stats,
                semaphore,
                running,
                request_timeout,
            )
            .await;
        }));
    }

    // Wait for the requested duration.
    if cli.progress {
        for i in 0..cli.duration {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let reqs = stats.requests.load(Ordering::Relaxed);
            let errs = stats.errors.load(Ordering::Relaxed);
            println!(
                "  [{}/{}s] Запросов: {}, Ошибок: {}",
                i + 1,
                cli.duration,
                reqs,
                errs
            );
        }
    } else {
        tokio::time::sleep(Duration::from_secs(cli.duration)).await;
    }

    // Stop workers.
    running.store(0, Ordering::Relaxed);

    // Let workers finish.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let elapsed = start.elapsed();

    // Collect statistics.
    let total_requests = stats.requests.load(Ordering::Relaxed);
    let success = stats.success.load(Ordering::Relaxed);
    let errors = stats.errors.load(Ordering::Relaxed);
    let total_latency = stats.total_latency_us.load(Ordering::Relaxed);
    let min_latency = stats.min_latency_us.load(Ordering::Relaxed);
    let max_latency = stats.max_latency_us.load(Ordering::Relaxed);
    let bytes = stats.bytes_received.load(Ordering::Relaxed);

    let rps = total_requests as f64 / elapsed.as_secs_f64();
    let avg_latency = total_latency.checked_div(success).unwrap_or(0);
    let throughput = bytes as f64 / elapsed.as_secs_f64();

    // Print results.
    println!("\n📊 Результаты бенчмарка:");
    println!("═══════════════════════════════════════════");
    println!("  Время теста:     {:.2}s", elapsed.as_secs_f64());
    println!("  Всего запросов:  {}", total_requests);
    println!(
        "  Успешных:        {} ({:.1}%)",
        success,
        if total_requests > 0 {
            success as f64 / total_requests as f64 * 100.0
        } else {
            0.0
        }
    );
    println!(
        "  Ошибок:          {} ({:.1}%)",
        errors,
        if total_requests > 0 {
            errors as f64 / total_requests as f64 * 100.0
        } else {
            0.0
        }
    );
    println!("───────────────────────────────────────────");
    println!("  Requests/sec:    {:.2}", rps);
    println!("  Throughput:      {}/s", format_bytes(throughput as u64));
    println!("  Transfer:        {}", format_bytes(bytes));
    println!("───────────────────────────────────────────");
    println!("  Latency:");
    println!("    Avg:           {}", format_latency(avg_latency));
    if min_latency < u64::MAX {
        println!("    Min:           {}", format_latency(min_latency));
    }
    println!("    Max:           {}", format_latency(max_latency));
    println!("───────────────────────────────────────────");
    println!("  HTTP Status Codes:");
    println!(
        "    2xx:           {}",
        stats.status_2xx.load(Ordering::Relaxed)
    );
    println!(
        "    3xx:           {}",
        stats.status_3xx.load(Ordering::Relaxed)
    );
    println!(
        "    4xx:           {}",
        stats.status_4xx.load(Ordering::Relaxed)
    );
    println!(
        "    5xx:           {}",
        stats.status_5xx.load(Ordering::Relaxed)
    );
    println!("═══════════════════════════════════════════");

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    #[test]
    fn test_format_bytes_and_latency_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.00 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.00 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GB");

        assert_eq!(format_latency(42), "42us");
        assert_eq!(format_latency(2_500), "2.50ms");
        assert_eq!(format_latency(1_500_000), "1.50s");
    }

    #[test]
    fn test_stats_record_status_buckets_and_errors() {
        let stats = Stats::new();
        stats.record_request(100, 10, 200);
        stats.record_request(50, 20, 302);
        stats.record_request(250, 30, 404);
        stats.record_request(150, 40, 503);
        stats.record_request(120, 5, 101);
        stats.record_error();

        assert_eq!(stats.requests.load(Ordering::Relaxed), 6);
        assert_eq!(stats.success.load(Ordering::Relaxed), 5);
        assert_eq!(stats.errors.load(Ordering::Relaxed), 1);
        assert_eq!(stats.min_latency_us.load(Ordering::Relaxed), 50);
        assert_eq!(stats.max_latency_us.load(Ordering::Relaxed), 250);
        assert_eq!(stats.bytes_received.load(Ordering::Relaxed), 105);
        assert_eq!(stats.status_2xx.load(Ordering::Relaxed), 1);
        assert_eq!(stats.status_3xx.load(Ordering::Relaxed), 1);
        assert_eq!(stats.status_4xx.load(Ordering::Relaxed), 1);
        assert_eq!(stats.status_5xx.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_make_request_methods_and_error() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/ok");
            then.status(200).body("hello");
        });
        server.mock(|when, then| {
            when.method(POST).path("/post").body("payload");
            then.status(201).body("created");
        });
        server.mock(|when, then| {
            when.method(PUT).path("/put").body("updated");
            then.status(200).body("ok");
        });
        server.mock(|when, then| {
            when.method(DELETE).path("/del");
            then.status(204);
        });
        server.mock(|when, then| {
            when.method("HEAD").path("/head");
            then.status(200);
        });

        let client = Client::new();
        let t = Duration::from_secs(5);
        let (_, bytes, status) = make_request(&client, &server.url("/ok"), "GET", None, t)
            .await
            .unwrap();
        assert_eq!((bytes, status), (5, 200));

        let (_, _, status) =
            make_request(&client, &server.url("/post"), "POST", Some("payload"), t)
                .await
                .unwrap();
        assert_eq!(status, 201);

        let (_, _, status) = make_request(&client, &server.url("/put"), "PUT", Some("updated"), t)
            .await
            .unwrap();
        assert_eq!(status, 200);

        let (_, _, status) = make_request(&client, &server.url("/del"), "DELETE", None, t)
            .await
            .unwrap();
        assert_eq!(status, 204);

        let (_, _, status) = make_request(&client, &server.url("/head"), "HEAD", None, t)
            .await
            .unwrap();
        assert_eq!(status, 200);

        let (_, _, status) = make_request(&client, &server.url("/ok"), "PATCH", None, t)
            .await
            .unwrap();
        assert_eq!(status, 200);

        assert!(
            make_request(&client, "http://127.0.0.1:1/nope", "GET", None, t)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_run_success_with_progress_zero_duration_and_unreachable() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/bench");
            then.status(200).body("pong");
        });

        let cli = Cli::try_parse_from([
            "http_bench",
            &server.url("/bench"),
            "-c",
            "2",
            "-t",
            "1",
            "-d",
            "0",
            "-H",
            "X-Test: value",
            "--progress",
        ])
        .unwrap();
        assert!(run(cli).await.unwrap());

        let cli_no_progress = Cli::try_parse_from([
            "http_bench",
            &server.url("/bench"),
            "-c",
            "1",
            "-t",
            "1",
            "-d",
            "1",
            "-m",
            "POST",
            "-b",
            "abc",
        ])
        .unwrap();
        assert!(run(cli_no_progress).await.unwrap());

        let cli_fail = Cli::try_parse_from([
            "http_bench",
            "http://127.0.0.1:1/fail",
            "--timeout",
            "1",
            "-d",
            "0",
        ])
        .unwrap();
        assert!(!run(cli_fail).await.unwrap());
    }
}
