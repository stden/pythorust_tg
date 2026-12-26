//! N8N Service Monitor with Auto-Restart
//!
//! N8N monitoring with automatic restart when unavailable.

use chrono::{DateTime, Utc};
use reqwest::Client;
use std::env;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{error, info, warn};

use crate::operations::{monitor_until_shutdown, MonitorOperations};
use crate::{Error, Result};

const TELEGRAM_API_BASE: &str = "https://api.telegram.org";
/// Pause between a successful restart command and the verification health check.
const RESTART_SETTLE: Duration = Duration::from_secs(10);

/// Monitor configuration.
#[derive(Debug, Clone)]
pub struct MonitorConfig {
    pub n8n_url: String,
    pub api_key: Option<String>,
    pub check_interval_secs: u64,
    pub restart_command: String,
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<i64>,
    pub max_retries: u32,
    pub timeout_secs: u64,
}

impl MonitorConfig {
    /// Load configuration from environment variables.
    pub fn from_env() -> Result<Self> {
        Self::from_vars(|key| env::var(key).ok())
    }

    /// Build configuration from a variable lookup (the process environment in production).
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let n8n_url =
            var("N8N_URL").ok_or_else(|| Error::InvalidArgument("N8N_URL not set".to_string()))?;

        let restart_command =
            var("N8N_RESTART_COMMAND").unwrap_or_else(|| "systemctl restart n8n".to_string());

        Ok(Self {
            n8n_url,
            api_key: var("N8N_API_KEY"),
            check_interval_secs: var("CHECK_INTERVAL")
                .and_then(|s| s.parse().ok())
                .unwrap_or(60),
            restart_command,
            telegram_bot_token: var("TELEGRAM_BOT_TOKEN"),
            telegram_chat_id: var("TELEGRAM_CHAT_ID").and_then(|s| s.parse().ok()),
            max_retries: var("MAX_RETRIES").and_then(|s| s.parse().ok()).unwrap_or(3),
            timeout_secs: var("TIMEOUT").and_then(|s| s.parse().ok()).unwrap_or(10),
        })
    }
}

/// N8N service monitor.
pub struct N8NMonitor {
    config: MonitorConfig,
    http: Client,
    telegram_http: Client,
    consecutive_failures: u32,
    last_restart: Option<DateTime<Utc>>,
    /// Telegram Bot API root (tests point it at a local mock).
    telegram_api: String,
    /// Wait after a successful restart command (tests use zero).
    restart_settle: Duration,
    operations: MonitorOperations,
}

impl N8NMonitor {
    /// Create new monitor.
    pub fn new(config: MonitorConfig) -> Result<Self> {
        let http = Client::builder()
            .user_agent("n8n_monitor/0.1.0")
            .timeout(Duration::from_secs(config.timeout_secs))
            .danger_accept_invalid_certs(super::accept_invalid_certs())
            .build()
            .map_err(|e| Error::InvalidArgument(format!("HTTP client error: {}", e)))?;

        // The N8N self-signed certificate option never applies to Telegram.
        let telegram_http = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::InvalidArgument(format!("Telegram client error: {e}")))?;
        Ok(Self {
            config,
            http,
            telegram_http,
            consecutive_failures: 0,
            last_restart: None,
            telegram_api: TELEGRAM_API_BASE.to_string(),
            restart_settle: RESTART_SETTLE,
            operations: MonitorOperations::Configured,
        })
    }

    /// Create from environment.
    pub fn from_env() -> Result<Self> {
        let config = MonitorConfig::from_env()?;
        Self::new(config)
    }

    /// Send alert to Telegram.
    async fn send_telegram_alert(&self, message: &str) {
        let (token, chat_id) = match (
            &self.config.telegram_bot_token,
            self.config.telegram_chat_id,
        ) {
            (Some(t), Some(c)) => (t, c),
            _ => return,
        };

        let url = format!("{}/bot{}/sendMessage", self.telegram_api, token);
        let text = format!(
            "🚨 N8N Monitor Alert\n\n{}\n\nTime: {}",
            message,
            Utc::now().format("%Y-%m-%d %H:%M:%S")
        );

        let params = [("chat_id", chat_id.to_string()), ("text", text)];

        // The URL carries the bot token, so it is dropped from any error before it is logged.
        let sent = self
            .telegram_http
            .post(&url)
            .form(&params)
            .send()
            .await
            .map_err(reqwest::Error::without_url);
        match sent {
            Ok(resp) if resp.status().is_success() => {
                info!(message = message, "Telegram alert sent");
            }
            Ok(resp) => {
                error!(status = %resp.status(), "Failed to send Telegram alert");
            }
            Err(e) => {
                error!(error = %e, "Failed to send Telegram alert");
            }
        }
    }

    /// Check if N8N is responding.
    pub async fn check_health(&self) -> bool {
        let url = format!("{}/healthz", self.config.n8n_url);

        let mut request = self.http.get(&url);
        if let Some(ref api_key) = self.config.api_key {
            request = request.header("X-N8N-API-KEY", api_key);
        }

        match request.send().await {
            Ok(resp) if resp.status().is_success() => {
                info!("✅ N8N is healthy");
                true
            }
            Ok(resp) => {
                warn!(status = %resp.status(), "❌ N8N returned error status");
                false
            }
            Err(e) => {
                error!(error = %e, "❌ N8N connection error");
                false
            }
        }
    }

    /// Restart N8N service.
    async fn restart(&mut self) -> bool {
        // Check minimum time between restarts (5 minutes)
        if let Some(last) = self.last_restart {
            let since_restart = (Utc::now() - last).num_seconds();
            if since_restart < 300 {
                warn!(
                    seconds_since_restart = since_restart,
                    "Skipping restart, too soon since last restart"
                );
                return false;
            }
        }

        info!("🔄 Attempting to restart N8N...");
        self.send_telegram_alert(&format!(
            "Restarting N8N after {} failed checks",
            self.consecutive_failures
        ))
        .await;

        let output = self
            .operations
            .restart_n8n(&self.config.restart_command)
            .await;

        match output {
            Ok(out) if out.code == 0 => {
                info!("✅ N8N restart command executed successfully");
                self.last_restart = Some(Utc::now());
                self.send_telegram_alert("✅ N8N restarted successfully")
                    .await;

                // Wait for the service to come up before checking
                sleep(self.restart_settle).await;

                // Verify service is up
                let is_healthy = self.check_health().await;
                if is_healthy {
                    self.consecutive_failures = 0;
                    true
                } else {
                    error!("❌ N8N still unhealthy after restart");
                    self.send_telegram_alert("⚠️ N8N restarted but still unhealthy")
                        .await;
                    false
                }
            }
            Ok(out) => {
                let stderr = crate::text::suffix_bytes(&out.stderr, 3000);
                error!(stderr = %stderr, "❌ Failed to restart N8N");
                self.send_telegram_alert(&format!("❌ Failed to restart N8N: {}", stderr))
                    .await;
                false
            }
            Err(e) => {
                error!(error = %e, "❌ Exception during restart");
                self.send_telegram_alert(&format!("❌ Exception during restart: {}", e))
                    .await;
                false
            }
        }
    }

    /// Main monitoring loop.
    pub async fn monitor_loop(&mut self) -> Result<()> {
        info!(
            url = %self.config.n8n_url,
            interval = self.config.check_interval_secs,
            "🚀 Starting N8N monitor"
        );

        self.send_telegram_alert("🚀 N8N Monitor started").await;

        monitor_until_shutdown(
            Duration::from_secs(self.config.check_interval_secs),
            crate::runtime::shutdown(),
            async || {
                self.tick().await;
                Ok(())
            },
        )
        .await
        .map_err(|error| Error::Unknown(format!("N8N monitor: {error}")))
    }

    /// One monitoring iteration: check health, alert on recovery, restart after repeated failures.
    async fn tick(&mut self) {
        let is_healthy = self.check_health().await;

        if is_healthy {
            if self.consecutive_failures > 0 {
                info!(failures = self.consecutive_failures, "✅ N8N recovered");
                self.send_telegram_alert(&format!(
                    "✅ N8N recovered after {} failures",
                    self.consecutive_failures
                ))
                .await;
            }
            self.consecutive_failures = 0;
        } else {
            self.consecutive_failures += 1;
            warn!(
                failures = self.consecutive_failures,
                max = self.config.max_retries,
                "⚠️ Consecutive failures"
            );

            if self.consecutive_failures >= self.config.max_retries {
                error!(
                    retries = self.config.max_retries,
                    "❌ N8N failed health checks, initiating restart"
                );
                self.restart().await;
            }
        }
    }

    /// Run single health check (for CLI).
    pub async fn run_check(&self) -> bool {
        self.check_health().await
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::test_support::unreachable_url;
    use httpmock::prelude::*;
    use std::sync::{LazyLock, Mutex};

    /// Serializes every n8n test that touches the shared N8N_* environment variables.
    pub(in crate::n8n) static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct EnvGuard {
        key: String,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self {
                key: key.to_string(),
                original,
            }
        }

        fn unset(key: &str) -> Self {
            let original = std::env::var(key).ok();
            std::env::remove_var(key);
            Self {
                key: key.to_string(),
                original,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(v) => std::env::set_var(&self.key, v),
                None => std::env::remove_var(&self.key),
            }
        }
    }

    #[test]
    fn monitor_config_from_env_requires_n8n_url() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _unset = EnvGuard::unset("N8N_URL");
        let err = MonitorConfig::from_env().unwrap_err();
        assert!(err.to_string().contains("N8N_URL not set"));
    }

    #[test]
    fn monitor_config_from_env_applies_defaults() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guards = [
            EnvGuard::set("N8N_URL", "http://localhost:5678"),
            EnvGuard::unset("N8N_RESTART_COMMAND"),
            EnvGuard::unset("CHECK_INTERVAL"),
            EnvGuard::unset("MAX_RETRIES"),
            EnvGuard::unset("TIMEOUT"),
        ];

        let cfg = MonitorConfig::from_env().unwrap();
        assert_eq!(cfg.n8n_url, "http://localhost:5678");
        assert_eq!(cfg.restart_command, "systemctl restart n8n");
        assert_eq!(cfg.check_interval_secs, 60);
        assert_eq!(cfg.max_retries, 3);
        assert_eq!(cfg.timeout_secs, 10);
    }

    fn monitor_for(server: &MockServer, api_key: Option<String>) -> N8NMonitor {
        let cfg = MonitorConfig {
            n8n_url: server.base_url(),
            api_key,
            check_interval_secs: 60,
            restart_command: "true".to_string(),
            telegram_bot_token: None,
            telegram_chat_id: None,
            max_retries: 3,
            timeout_secs: 2,
        };
        let mut monitor = N8NMonitor::new(cfg).expect("monitor");
        monitor.operations =
            MonitorOperations::Temporary(tempfile::tempdir().expect("monitor state"));
        monitor
    }

    #[tokio::test]
    async fn check_health_returns_true_on_success() {
        let server = MockServer::start_async().await;

        let health_mock = server.mock(|when, then| {
            when.method(GET)
                .path("/healthz")
                .header("X-N8N-API-KEY", "k");
            then.status(200);
        });

        let monitor = monitor_for(&server, Some("k".to_string()));
        assert!(monitor.check_health().await);
        health_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn check_health_returns_false_on_error_status() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(503);
        });

        let monitor = monitor_for(&server, None);
        assert!(!monitor.check_health().await);
    }

    #[tokio::test]
    async fn send_telegram_alert_is_noop_without_credentials() {
        let server = MockServer::start_async().await;
        let monitor = monitor_for(&server, None);
        monitor.send_telegram_alert("test").await;
    }

    #[tokio::test]
    async fn restart_is_skipped_when_too_soon_since_last_restart() {
        let server = MockServer::start_async().await;
        let mut monitor = monitor_for(&server, None);
        monitor.last_restart = Some(Utc::now());
        monitor.consecutive_failures = 10;

        let restarted = monitor.restart().await;
        assert!(!restarted);
    }

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    /// Route alerts to `telegram` and skip the post-restart wait.
    fn alerting_to(mut monitor: N8NMonitor, telegram: &MockServer) -> N8NMonitor {
        monitor.config.telegram_bot_token = Some("TOKEN".to_string());
        monitor.config.telegram_chat_id = Some(42);
        monitor.telegram_api = telegram.base_url();
        monitor.restart_settle = Duration::ZERO;
        monitor
    }

    fn alert_mock<'a>(telegram: &'a MockServer, fragment: &str) -> httpmock::Mock<'a> {
        telegram.mock(|when, then| {
            when.method(POST)
                .path("/botTOKEN/sendMessage")
                .form_urlencoded_tuple("chat_id", "42")
                .form_urlencoded_tuple_includes("text", fragment);
            then.status(200);
        })
    }

    fn healthz_mock(server: &MockServer, status: u16) -> httpmock::Mock<'_> {
        server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(status);
        })
    }

    #[test]
    fn test_monitor_config_from_vars_reads_all_values() {
        let cfg = MonitorConfig::from_vars(vars(&[
            ("N8N_URL", "https://n8n.example.test"),
            ("N8N_API_KEY", "key"),
            ("CHECK_INTERVAL", "15"),
            ("N8N_RESTART_COMMAND", "docker restart n8n"),
            ("TELEGRAM_BOT_TOKEN", "bot-token"),
            ("TELEGRAM_CHAT_ID", "-100123"),
            ("MAX_RETRIES", "5"),
            ("TIMEOUT", "7"),
        ]))
        .expect("config");

        assert_eq!(cfg.n8n_url, "https://n8n.example.test");
        assert_eq!(cfg.api_key.as_deref(), Some("key"));
        assert_eq!(cfg.check_interval_secs, 15);
        assert_eq!(cfg.restart_command, "docker restart n8n");
        assert_eq!(cfg.telegram_bot_token.as_deref(), Some("bot-token"));
        assert_eq!(cfg.telegram_chat_id, Some(-100123));
        assert_eq!(cfg.max_retries, 5);
        assert_eq!(cfg.timeout_secs, 7);
    }

    #[test]
    fn test_monitor_config_from_vars_ignores_invalid_numbers() {
        let cfg = MonitorConfig::from_vars(vars(&[
            ("N8N_URL", "http://n8n"),
            ("CHECK_INTERVAL", "often"),
            ("TELEGRAM_CHAT_ID", "@channel"),
            ("MAX_RETRIES", "-1"),
            ("TIMEOUT", ""),
        ]))
        .expect("config");

        assert_eq!(cfg.check_interval_secs, 60);
        assert_eq!(cfg.telegram_chat_id, None);
        assert_eq!(cfg.max_retries, 3);
        assert_eq!(cfg.timeout_secs, 10);
    }

    #[test]
    fn test_monitor_config_from_vars_requires_n8n_url() {
        let err = MonitorConfig::from_vars(vars(&[])).unwrap_err();
        assert!(err.to_string().contains("N8N_URL not set"));
    }

    #[test]
    fn test_n8n_monitor_from_env_uses_environment() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _url = EnvGuard::set("N8N_URL", "http://n8n.local:5678");
        let monitor = N8NMonitor::from_env().expect("monitor");
        assert_eq!(monitor.config.n8n_url, "http://n8n.local:5678");
        assert_eq!(monitor.telegram_api, TELEGRAM_API_BASE);
        assert_eq!(monitor.restart_settle, RESTART_SETTLE);

        let _unset = EnvGuard::unset("N8N_URL");
        assert!(N8NMonitor::from_env().is_err());
    }

    #[tokio::test]
    async fn test_check_health_unreachable_returns_false() {
        let cfg = MonitorConfig {
            n8n_url: unreachable_url(),
            api_key: None,
            check_interval_secs: 60,
            restart_command: "true".to_string(),
            telegram_bot_token: None,
            telegram_chat_id: None,
            max_retries: 3,
            timeout_secs: 2,
        };
        let monitor = N8NMonitor::new(cfg).expect("monitor");

        assert!(!monitor.run_check().await);
    }

    #[tokio::test]
    async fn test_run_check_reports_healthy_service() {
        let server = MockServer::start_async().await;
        let health = healthz_mock(&server, 204);

        assert!(monitor_for(&server, None).run_check().await);
        health.assert_calls(1);
    }

    #[tokio::test]
    async fn test_send_telegram_alert_posts_chat_and_text() {
        let n8n = MockServer::start_async().await;
        let telegram = MockServer::start_async().await;
        let alert = alert_mock(&telegram, "Disk almost full");
        let monitor = alerting_to(monitor_for(&n8n, None), &telegram);

        monitor.send_telegram_alert("Disk almost full").await;

        alert.assert_calls(1);
    }

    #[tokio::test]
    async fn test_send_telegram_alert_tolerates_api_error() {
        let n8n = MockServer::start_async().await;
        let telegram = MockServer::start_async().await;
        let rejected = telegram.mock(|when, then| {
            when.method(POST).path("/botTOKEN/sendMessage");
            then.status(400).body("chat not found");
        });
        let monitor = alerting_to(monitor_for(&n8n, None), &telegram);

        monitor.send_telegram_alert("hello").await;

        rejected.assert_calls(1);
    }

    #[tokio::test]
    async fn test_send_telegram_alert_tolerates_unreachable_api() {
        let n8n = MockServer::start_async().await;
        let telegram = MockServer::start_async().await;
        let mut monitor = alerting_to(monitor_for(&n8n, None), &telegram);
        monitor.telegram_api = unreachable_url();

        // Must neither panic nor hang: delivery errors are only logged.
        monitor.send_telegram_alert("hello").await;
    }

    #[tokio::test]
    async fn test_restart_success_resets_failures_and_alerts() {
        let n8n = MockServer::start_async().await;
        let health = healthz_mock(&n8n, 200);
        let telegram = MockServer::start_async().await;
        let restarting = alert_mock(&telegram, "Restarting N8N after 4 failed checks");
        let restarted = alert_mock(&telegram, "N8N restarted successfully");
        let mut monitor = alerting_to(monitor_for(&n8n, None), &telegram);
        monitor.consecutive_failures = 4;
        // An old restart outside the 5-minute window must not block a new one.
        monitor.last_restart = Some(Utc::now() - chrono::Duration::minutes(10));

        assert!(monitor.restart().await);

        assert_eq!(monitor.consecutive_failures, 0);
        assert!(monitor
            .last_restart
            .is_some_and(|t| Utc::now() - t < chrono::Duration::minutes(1)));
        health.assert_calls(1);
        restarting.assert_calls(1);
        restarted.assert_calls(1);
    }

    #[tokio::test]
    async fn test_restart_still_unhealthy_keeps_failures() {
        let n8n = MockServer::start_async().await;
        healthz_mock(&n8n, 500);
        let telegram = MockServer::start_async().await;
        let unhealthy = alert_mock(&telegram, "N8N restarted but still unhealthy");
        let mut monitor = alerting_to(monitor_for(&n8n, None), &telegram);
        monitor.consecutive_failures = 3;

        assert!(!monitor.restart().await);

        assert_eq!(monitor.consecutive_failures, 3);
        assert!(monitor.last_restart.is_some());
        unhealthy.assert_calls(1);
    }

    #[tokio::test]
    async fn test_restart_command_failure_reports_stderr() {
        let n8n = MockServer::start_async().await;
        let telegram = MockServer::start_async().await;
        let failed = alert_mock(&telegram, "Failed to restart N8N: permission denied");
        let mut monitor = alerting_to(monitor_for(&n8n, None), &telegram);
        monitor.config.restart_command = "echo 'permission denied' >&2; exit 1".to_string();

        assert!(!monitor.restart().await);

        assert!(monitor.last_restart.is_none());
        failed.assert_calls(1);
    }

    #[tokio::test]
    async fn test_tick_healthy_after_failures_alerts_recovery() {
        let n8n = MockServer::start_async().await;
        healthz_mock(&n8n, 200);
        let telegram = MockServer::start_async().await;
        let recovered = alert_mock(&telegram, "N8N recovered after 2 failures");
        let mut monitor = alerting_to(monitor_for(&n8n, None), &telegram);
        monitor.consecutive_failures = 2;

        monitor.tick().await;

        assert_eq!(monitor.consecutive_failures, 0);
        recovered.assert_calls(1);
    }

    #[tokio::test]
    async fn test_tick_unhealthy_below_max_retries_only_counts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("restarted");
        let n8n = MockServer::start_async().await;
        healthz_mock(&n8n, 503);
        let mut monitor = monitor_for(&n8n, None);
        monitor.config.restart_command = format!("touch '{}'", marker.display());

        monitor.tick().await;

        assert_eq!(monitor.consecutive_failures, 1);
        assert!(!marker.exists(), "restart must wait for max_retries");
    }

    #[tokio::test]
    async fn test_tick_unhealthy_at_max_retries_runs_restart() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("restarted");
        let n8n = MockServer::start_async().await;
        healthz_mock(&n8n, 503);
        let mut monitor = monitor_for(&n8n, None);
        monitor.restart_settle = Duration::ZERO;
        monitor.consecutive_failures = 2;
        monitor.config.restart_command = format!("touch '{}'", marker.display());

        monitor.tick().await;

        assert!(marker.exists(), "restart command must run");
        assert_eq!(monitor.consecutive_failures, 3);
        assert!(monitor.last_restart.is_some());
    }

    #[tokio::test]
    async fn test_tick_healthy_without_failures_sends_no_alert() {
        let n8n = MockServer::start_async().await;
        healthz_mock(&n8n, 200);
        let telegram = MockServer::start_async().await;
        let any_alert = telegram.mock(|when, then| {
            when.any_request();
            then.status(200);
        });
        let mut monitor = alerting_to(monitor_for(&n8n, None), &telegram);

        monitor.tick().await;

        assert_eq!(monitor.consecutive_failures, 0);
        any_alert.assert_calls(0);
    }

    #[tokio::test]
    async fn test_restart_exception_and_tick_logging_with_captured_logs() {
        let _logs = crate::test_support::LogCapture::start();
        let n8n = MockServer::start_async().await;
        healthz_mock(&n8n, 503);
        let telegram = MockServer::start_async().await;
        let restarting = alert_mock(&telegram, "Restarting N8N after 3 failed checks");
        let exception = alert_mock(&telegram, "Exception during restart");
        let mut monitor = alerting_to(monitor_for(&n8n, None), &telegram);
        monitor.consecutive_failures = 2;
        monitor.config.max_retries = 3;

        if let MonitorOperations::Temporary(ref dir) = monitor.operations {
            let service_id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"n8n");
            std::fs::write(dir.path().join(format!("{service_id}.pending")), b"pending")
                .expect("write pending marker");
        }

        monitor.tick().await;
        assert_eq!(monitor.consecutive_failures, 3);
        assert!(monitor.last_restart.is_none());
        restarting.assert_calls(1);
        exception.assert_calls(1);

        monitor.last_restart = Some(Utc::now());
        assert!(!monitor.restart().await);
    }
}
