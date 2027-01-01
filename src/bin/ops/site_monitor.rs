//! Site monitoring utility.
//!
//! Usage:
//!   site_monitor check <url>              - check one URL
//!   site_monitor check-all --config sites.yml  - check all sites from config
//!   site_monitor watch --config sites.yml     - continuous monitoring
//!
//! Examples:
//!   cargo run --bin site_monitor check https://google.com
//!   cargo run --bin site_monitor check-all --config monitor.yml
//!   cargo run --bin site_monitor watch --config monitor.yml --interval 60

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::path::PathBuf;
use telegram_reader::commands::monitor::{
    check_sites, check_url, detect_changes, format_result, format_telegram_alert, load_config,
    save_history, CheckResult, MonitorConfig, SiteConfig,
};
use tokio::time::{interval, Duration};
use tracing::{error, info, warn};

#[derive(Parser)]
#[command(name = "site_monitor")]
#[command(about = "Site monitoring utility", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check one URL.
    Check {
        /// URL to check.
        url: String,

        /// Timeout in seconds.
        #[arg(short, long, default_value = "30")]
        timeout: u64,
    },

    /// Check all sites from configuration.
    CheckAll {
        /// Path to the configuration file (YAML).
        #[arg(short, long)]
        config: PathBuf,

        /// Save results to a file.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Continuous site monitoring.
    Watch {
        /// Path to the configuration file (YAML).
        #[arg(short, long)]
        config: PathBuf,

        /// Check interval in seconds.
        #[arg(short, long, default_value = "60")]
        interval: u64,

        /// File for saving history.
        #[arg(long)]
        history: Option<PathBuf>,
    },

    /// Create an example configuration.
    InitConfig {
        /// Output path.
        #[arg(short, long, default_value = "monitor.yml")]
        output: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("site_monitor=info".parse().unwrap()),
        )
        .init();

    let cli = Cli::parse();
    if !run_cli(cli).await? {
        std::process::exit(1);
    }
    Ok(())
}

async fn run_watch_cycle(
    sites: &[SiteConfig],
    previous_results: &mut HashMap<String, CheckResult>,
    history: Option<&PathBuf>,
    check_interval: u64,
) {
    info!("Проверка {} сайтов...", sites.len());
    let results = check_sites(sites).await;

    // Print results.
    for result in &results {
        println!("{}", format_result(result));
    }

    // Detect changes.
    let changes = detect_changes(&results, previous_results);
    if !changes.is_empty() {
        println!("\n📢 Изменения:");
        for change in &changes {
            println!("  {}", change);
        }
    }

    // Update previous results.
    for result in &results {
        previous_results.insert(result.url.clone(), result.clone());
    }

    // Save history.
    if let Some(history_path) = history {
        let all_results: Vec<_> = previous_results.values().cloned().collect();
        if let Err(e) = save_history(&all_results, history_path).await {
            warn!("Не удалось сохранить историю: {}", e);
        }
    }

    // Statistics.
    let healthy = results.iter().filter(|r| r.is_healthy).count();
    let total = results.len();
    info!(
        "Проверка завершена: {}/{} доступно. Следующая через {} сек.",
        healthy, total, check_interval
    );

    println!("---");
}

async fn run_cli(cli: Cli) -> Result<bool> {
    match cli.command {
        Commands::Check { url, timeout } => {
            info!("Проверяю {}...", url);
            let result = check_url(&url, timeout).await;
            println!("{}", format_result(&result));

            if let Some(error) = &result.error {
                error!("Ошибка: {}", error);
            }

            return Ok(result.is_healthy);
        }

        Commands::CheckAll { config, output } => {
            info!("Загружаю конфигурацию из {:?}...", config);
            let monitor_config = load_config(&config).await?;

            info!("Проверяю {} сайтов...", monitor_config.sites.len());
            let results = check_sites(&monitor_config.sites).await;

            // Print results.
            println!("\n📊 Результаты проверки:\n");
            for result in &results {
                println!("{}", format_result(result));
            }

            // Statistics.
            let healthy = results.iter().filter(|r| r.is_healthy).count();
            let total = results.len();
            println!("\n✅ Доступно: {}/{}", healthy, total);

            // Save results if output is set.
            if let Some(output_path) = output {
                save_history(&results, &output_path).await?;
                info!("Результаты сохранены в {:?}", output_path);
            }

            // Show an alert if there are problems.
            if let Some(alert) = format_telegram_alert(&results) {
                println!("\n{}", alert);
            }

            return Ok(healthy == total);
        }

        Commands::Watch {
            config,
            interval: check_interval,
            history,
        } => {
            info!("Запуск непрерывного мониторинга...");
            let monitor_config = load_config(&config).await?;

            let mut previous_results: HashMap<String, CheckResult> = HashMap::new();
            let mut interval_timer = interval(Duration::from_secs(check_interval));

            loop {
                interval_timer.tick().await;
                run_watch_cycle(
                    &monitor_config.sites,
                    &mut previous_results,
                    history.as_ref(),
                    check_interval,
                )
                .await;
            }
        }

        Commands::InitConfig { output } => {
            let example_config = MonitorConfig {
                sites: vec![
                    SiteConfig {
                        url: "https://google.com".to_string(),
                        name: Some("Google".to_string()),
                        timeout_secs: Some(10),
                        expected_status: Some(200),
                        check_content: Some(false),
                        content_selector: None,
                    },
                    SiteConfig {
                        url: "https://github.com".to_string(),
                        name: Some("GitHub".to_string()),
                        timeout_secs: Some(15),
                        expected_status: Some(200),
                        check_content: Some(false),
                        content_selector: None,
                    },
                ],
                check_interval_secs: Some(60),
                notify_telegram_chat: None,
            };

            let yaml = serde_yaml::to_string(&example_config)?;
            tokio::fs::write(&output, yaml).await?;
            println!("✅ Пример конфигурации сохранён в {:?}", output);
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;
    use tempfile::TempDir;

    #[test]
    fn test_cli_parse_all_subcommands() {
        assert!(Cli::try_parse_from(["site_monitor", "check", "https://example.com"]).is_ok());
        assert!(Cli::try_parse_from(["site_monitor", "check-all", "-c", "s.yml"]).is_ok());
        assert!(Cli::try_parse_from(["site_monitor", "watch", "-c", "s.yml", "-i", "10"]).is_ok());
        assert!(Cli::try_parse_from(["site_monitor", "init-config", "-o", "out.yml"]).is_ok());
    }

    #[tokio::test]
    async fn test_init_config_check_check_all_and_watch_cycle() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("monitor.yml");
        let out_path = dir.path().join("results.json");
        let hist_path = dir.path().join("history.json");

        let init_cli = Cli::try_parse_from([
            "site_monitor",
            "init-config",
            "-o",
            cfg_path.to_str().unwrap(),
        ])
        .unwrap();
        assert!(run_cli(init_cli).await.unwrap());
        let saved = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(saved.contains("google.com"));

        let server = MockServer::start();
        let ok_mock = server.mock(|when, then| {
            when.path("/up");
            then.status(200).body("ok");
        });
        server.mock(|when, then| {
            when.path("/down");
            then.status(503).body("err");
        });

        let check_ok =
            Cli::try_parse_from(["site_monitor", "check", &server.url("/up"), "-t", "5"]).unwrap();
        assert!(run_cli(check_ok).await.unwrap());

        let check_err = Cli::try_parse_from([
            "site_monitor",
            "check",
            "http://127.0.0.1:1/nope",
            "-t",
            "1",
        ])
        .unwrap();
        assert!(!run_cli(check_err).await.unwrap());

        let cfg = MonitorConfig {
            sites: vec![
                SiteConfig {
                    url: server.url("/up"),
                    name: Some("Up".to_string()),
                    timeout_secs: Some(5),
                    expected_status: Some(200),
                    check_content: Some(false),
                    content_selector: None,
                },
                SiteConfig {
                    url: server.url("/down"),
                    name: Some("Down".to_string()),
                    timeout_secs: Some(5),
                    expected_status: Some(200),
                    check_content: Some(false),
                    content_selector: None,
                },
            ],
            check_interval_secs: Some(5),
            notify_telegram_chat: None,
        };
        std::fs::write(&cfg_path, serde_yaml::to_string(&cfg).unwrap()).unwrap();

        let check_all = Cli::try_parse_from([
            "site_monitor",
            "check-all",
            "--config",
            cfg_path.to_str().unwrap(),
            "--output",
            out_path.to_str().unwrap(),
        ])
        .unwrap();
        assert!(!run_cli(check_all).await.unwrap());
        assert!(out_path.exists());

        let mut prev = HashMap::new();
        run_watch_cycle(&cfg.sites, &mut prev, Some(&hist_path), 60).await;
        assert_eq!(prev.len(), 2);
        assert!(hist_path.exists());

        // Flip /up to 503 and verify change detection + history warn path
        let mut ok_mock = ok_mock;
        ok_mock.delete();
        server.mock(|when, then| {
            when.path("/up");
            then.status(503);
        });
        let bad_hist = dir.path().join("missing-dir").join("hist.json");
        run_watch_cycle(&cfg.sites, &mut prev, Some(&bad_hist), 60).await;
        assert!(!prev.get(&server.url("/up")).unwrap().is_healthy);
    }
}
