//! N8N Monitor CLI.
//!
//! Usage:
//!   cargo run --bin n8n_monitor -- run     # Start monitoring loop
//!   cargo run --bin n8n_monitor -- check   # Single health check

use anyhow::Result;
use clap::{Parser, Subcommand};
use dotenvy::dotenv;
use telegram_reader::n8n::N8NMonitor;

#[derive(Parser, Debug)]
#[command(name = "n8n_monitor")]
#[command(about = "N8N Service Monitor with Auto-Restart")]
struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand, Debug)]
enum Action {
    /// Start the monitoring loop
    Run,
    /// Run a single health check
    Check,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let args = Args::parse();
    let mut monitor = N8NMonitor::from_env()?;

    if !run_action(&mut monitor, args.action).await? {
        std::process::exit(1);
    }

    Ok(())
}

async fn run_action(monitor: &mut N8NMonitor, action: Action) -> Result<bool> {
    match action {
        Action::Run => {
            monitor.monitor_loop().await?;
            Ok(true)
        }
        Action::Check => Ok(monitor.run_check().await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;
    use telegram_reader::n8n::monitor::MonitorConfig;

    #[test]
    fn test_args_parse_all_actions() {
        assert!(matches!(
            Args::try_parse_from(["n8n_monitor", "run"]).unwrap().action,
            Action::Run
        ));
        assert!(matches!(
            Args::try_parse_from(["n8n_monitor", "check"])
                .unwrap()
                .action,
            Action::Check
        ));
    }

    #[tokio::test]
    async fn test_run_action_check_healthy_and_unhealthy() {
        let ok_server = MockServer::start();
        ok_server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(200).body(r#"{"status":"ok"}"#);
        });
        let mut ok_monitor = N8NMonitor::new(MonitorConfig {
            n8n_url: ok_server.base_url(),
            api_key: None,
            check_interval_secs: 1,
            restart_command: "true".to_string(),
            telegram_bot_token: None,
            telegram_chat_id: None,
            max_retries: 1,
            timeout_secs: 2,
        })
        .unwrap();
        assert!(run_action(&mut ok_monitor, Action::Check).await.unwrap());

        let bad_server = MockServer::start();
        bad_server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(503);
        });
        let mut bad_monitor = N8NMonitor::new(MonitorConfig {
            n8n_url: bad_server.base_url(),
            api_key: None,
            check_interval_secs: 1,
            restart_command: "false".to_string(),
            telegram_bot_token: None,
            telegram_chat_id: None,
            max_retries: 1,
            timeout_secs: 2,
        })
        .unwrap();
        assert!(!run_action(&mut bad_monitor, Action::Check).await.unwrap());
    }
}
