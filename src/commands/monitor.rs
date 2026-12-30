//! Site monitoring utilities.
//!
//! Features:
//! - Availability checks (HTTP status)
//! - Response time measurement
//! - Content change tracking
//! - Telegram notifications for problems

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::fs;

/// Site check result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub url: String,
    pub status: Option<u16>,
    pub response_time_ms: u64,
    pub content_hash: Option<String>,
    pub error: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub is_healthy: bool,
}

/// Monitoring configuration for one site.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteConfig {
    pub url: String,
    pub name: Option<String>,
    pub timeout_secs: Option<u64>,
    pub expected_status: Option<u16>,
    pub check_content: Option<bool>,
    pub content_selector: Option<String>,
}

/// Monitoring configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorConfig {
    pub sites: Vec<SiteConfig>,
    pub check_interval_secs: Option<u64>,
    pub notify_telegram_chat: Option<String>,
}

/// Check one URL.
pub async fn check_url(url: &str, timeout_secs: u64) -> CheckResult {
    let client = Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent("RustMonitor/1.0")
        .build()
        .unwrap_or_default();

    let start = Instant::now();
    let timestamp = Utc::now();

    match client.get(url).send().await {
        Ok(response) => {
            let elapsed = start.elapsed().as_millis() as u64;
            let status = response.status();
            let is_healthy = status.is_success();

            // Get a content hash to track changes.
            let content_hash = match response.text().await {
                Ok(text) => Some(format!("{:x}", md5_hash(&text))),
                Err(_) => None,
            };

            CheckResult {
                url: url.to_string(),
                status: Some(status.as_u16()),
                response_time_ms: elapsed,
                content_hash,
                error: if is_healthy {
                    None
                } else {
                    Some(format!("HTTP {}", status))
                },
                timestamp,
                is_healthy,
            }
        }
        Err(e) => {
            let elapsed = start.elapsed().as_millis() as u64;
            CheckResult {
                url: url.to_string(),
                status: None,
                response_time_ms: elapsed,
                content_hash: None,
                error: Some(e.to_string()),
                timestamp,
                is_healthy: false,
            }
        }
    }
}

/// Simple MD5 hash for content change tracking.
fn md5_hash(content: &str) -> u128 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish() as u128
}

/// Check multiple sites in parallel.
pub async fn check_sites(configs: &[SiteConfig]) -> Vec<CheckResult> {
    let futures: Vec<_> = configs
        .iter()
        .map(|config| {
            let url = config.url.clone();
            let timeout = config.timeout_secs.unwrap_or(30);
            async move { check_url(&url, timeout).await }
        })
        .collect();

    futures::future::join_all(futures).await
}

/// Load monitoring config from a YAML file.
pub async fn load_config(path: &Path) -> Result<MonitorConfig> {
    let content = fs::read_to_string(path)
        .await
        .context("Не удалось прочитать файл конфигурации")?;
    let config: MonitorConfig =
        serde_yaml::from_str(&content).context("Не удалось распарсить YAML конфигурацию")?;
    Ok(config)
}

/// Save check history to a JSON file.
pub async fn save_history(results: &[CheckResult], path: &Path) -> Result<()> {
    let content = serde_json::to_string_pretty(results)?;
    fs::write(path, content).await?;
    Ok(())
}

/// Load check history from a JSON file.
pub async fn load_history(path: &Path) -> Result<Vec<CheckResult>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path).await?;
    let history: Vec<CheckResult> = serde_json::from_str(&content)?;
    Ok(history)
}

/// Format a check result for output.
pub fn format_result(result: &CheckResult) -> String {
    let status_icon = if result.is_healthy { "✅" } else { "❌" };
    let status_text = result
        .status
        .map(|s| format!("HTTP {}", s))
        .unwrap_or_else(|| "N/A".to_string());

    format!(
        "{} {} | {} | {}ms",
        status_icon, result.url, status_text, result.response_time_ms
    )
}

/// Format results for a Telegram notification.
pub fn format_telegram_alert(results: &[CheckResult]) -> Option<String> {
    let failed: Vec<_> = results.iter().filter(|r| !r.is_healthy).collect();

    if failed.is_empty() {
        return None;
    }

    let mut msg = String::from("🚨 *Проблемы с сайтами:*\n\n");
    for result in failed {
        msg.push_str(&format!(
            "❌ `{}`\n   Ошибка: {}\n   Время: {}ms\n\n",
            result.url,
            result.error.as_deref().unwrap_or("Unknown"),
            result.response_time_ms
        ));
    }

    Some(msg)
}

/// Compare current results with previous results to detect changes.
pub fn detect_changes(
    current: &[CheckResult],
    previous: &HashMap<String, CheckResult>,
) -> Vec<String> {
    let mut changes = Vec::new();

    for result in current {
        if let Some(prev) = previous.get(&result.url) {
            // Status changed.
            if prev.is_healthy != result.is_healthy {
                if result.is_healthy {
                    changes.push(format!("✅ {} восстановлен", result.url));
                } else {
                    changes.push(format!(
                        "❌ {} недоступен: {}",
                        result.url,
                        result.error.as_deref().unwrap_or("Unknown")
                    ));
                }
            }

            // Content changed.
            if let (Some(curr_hash), Some(prev_hash)) = (&result.content_hash, &prev.content_hash) {
                if curr_hash != prev_hash {
                    changes.push(format!("📝 {} контент изменился", result.url));
                }
            }
        } else {
            // New site.
            let icon = if result.is_healthy { "✅" } else { "❌" };
            changes.push(format!("{} {} добавлен в мониторинг", icon, result.url));
        }
    }

    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::unreachable_url;

    #[tokio::test]
    async fn test_check_url_success() {
        use httpmock::prelude::*;
        let server = MockServer::start_async().await;

        let _mock = server.mock(|when, then| {
            when.method(GET).path("/status/200");
            then.status(200);
        });

        let url = server.url("/status/200");
        let result = check_url(&url, 10).await;
        assert!(result.is_healthy);
        assert_eq!(result.status, Some(200));
    }

    #[tokio::test]
    async fn test_check_url_timeout() {
        use httpmock::prelude::*;
        use std::time::Duration;

        let server = MockServer::start_async().await;

        let _mock = server.mock(|when, then| {
            when.method(GET).path("/delay");
            then.status(200).delay(Duration::from_secs(2));
        });

        let url = server.url("/delay");
        let result = check_url(&url, 1).await;
        assert!(!result.is_healthy);
        assert!(result.error.is_some());
    }

    #[test]
    fn test_format_result() {
        let result = CheckResult {
            url: "https://example.com".to_string(),
            status: Some(200),
            response_time_ms: 150,
            content_hash: None,
            error: None,
            timestamp: Utc::now(),
            is_healthy: true,
        };
        let formatted = format_result(&result);
        assert!(formatted.contains("✅"));
        assert!(formatted.contains("200"));
        assert!(formatted.contains("150ms"));
    }

    fn result(url: &str, is_healthy: bool, hash: Option<&str>, error: Option<&str>) -> CheckResult {
        CheckResult {
            url: url.to_string(),
            status: if is_healthy { Some(200) } else { None },
            response_time_ms: 42,
            content_hash: hash.map(str::to_string),
            error: error.map(str::to_string),
            timestamp: Utc::now(),
            is_healthy,
        }
    }

    fn previous(results: Vec<CheckResult>) -> HashMap<String, CheckResult> {
        results.into_iter().map(|r| (r.url.clone(), r)).collect()
    }

    #[tokio::test]
    async fn test_check_url_error_status_is_unhealthy() {
        use httpmock::prelude::*;
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(GET)
                .path("/missing")
                .header("user-agent", "RustMonitor/1.0");
            then.status(404).body("not here");
        });

        let result = check_url(&server.url("/missing"), 5).await;

        mock.assert_calls(1);
        assert!(!result.is_healthy);
        assert_eq!(result.status, Some(404));
        assert_eq!(result.error.as_deref(), Some("HTTP 404 Not Found"));
        assert!(result.content_hash.is_some());
    }

    #[tokio::test]
    async fn test_check_url_content_hash_tracks_body_changes() {
        use httpmock::prelude::*;
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/a");
            then.status(200).body("version 1");
        });
        server.mock(|when, then| {
            when.method(GET).path("/b");
            then.status(200).body("version 1");
        });
        server.mock(|when, then| {
            when.method(GET).path("/c");
            then.status(200).body("version 2");
        });

        let a = check_url(&server.url("/a"), 5).await;
        let b = check_url(&server.url("/b"), 5).await;
        let c = check_url(&server.url("/c"), 5).await;

        assert_eq!(a.content_hash, b.content_hash);
        assert_ne!(a.content_hash, c.content_hash);
    }

    #[tokio::test]
    async fn test_check_url_unreachable_reports_error() {
        let url = unreachable_url();

        let result = check_url(&url, 5).await;

        assert_eq!(result.url, url);
        assert!(!result.is_healthy);
        assert_eq!(result.status, None);
        assert!(result.content_hash.is_none());
        assert!(result.error.is_some());
    }

    #[tokio::test]
    async fn test_check_sites_checks_every_site_in_order() {
        use httpmock::prelude::*;
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/up");
            then.status(200);
        });
        server.mock(|when, then| {
            when.method(GET).path("/down");
            then.status(500);
        });
        let site = |path: &str, timeout_secs: Option<u64>| SiteConfig {
            url: server.url(path),
            name: None,
            timeout_secs,
            expected_status: None,
            check_content: None,
            content_selector: None,
        };

        let results = check_sites(&[site("/up", None), site("/down", Some(5))]).await;

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, server.url("/up"));
        assert!(results[0].is_healthy);
        assert_eq!(results[1].status, Some(500));
        assert!(!results[1].is_healthy);
    }

    #[tokio::test]
    async fn test_load_config_parses_yaml() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("monitor.yml");
        std::fs::write(
            &path,
            "sites:\n  - url: https://example.com\n    name: Example\n    timeout_secs: 5\n    expected_status: 200\ncheck_interval_secs: 60\nnotify_telegram_chat: ops\n",
        )
        .expect("write");

        let config = load_config(&path).await.expect("config");

        assert_eq!(config.sites.len(), 1);
        assert_eq!(config.sites[0].url, "https://example.com");
        assert_eq!(config.sites[0].name.as_deref(), Some("Example"));
        assert_eq!(config.sites[0].timeout_secs, Some(5));
        assert_eq!(config.sites[0].check_content, None);
        assert_eq!(config.check_interval_secs, Some(60));
        assert_eq!(config.notify_telegram_chat.as_deref(), Some("ops"));
    }

    #[tokio::test]
    async fn test_load_config_missing_file_returns_read_error() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let err = load_config(&tmp.path().join("absent.yml"))
            .await
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("Не удалось прочитать файл конфигурации"));
    }

    #[tokio::test]
    async fn test_load_config_invalid_yaml_returns_parse_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("monitor.yml");
        std::fs::write(&path, "sites: not-a-list\n").expect("write");

        let err = load_config(&path).await.unwrap_err();

        assert!(err.to_string().contains("Не удалось распарсить YAML"));
    }

    #[tokio::test]
    async fn test_history_round_trip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("history.json");
        let results = vec![
            result("https://a.example", true, Some("abc"), None),
            result("https://b.example", false, None, Some("timeout")),
        ];

        save_history(&results, &path).await.expect("save");
        let loaded = load_history(&path).await.expect("load");

        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].url, "https://a.example");
        assert_eq!(loaded[0].content_hash.as_deref(), Some("abc"));
        assert_eq!(loaded[1].error.as_deref(), Some("timeout"));
        assert_eq!(loaded[1].timestamp, results[1].timestamp);
    }

    #[tokio::test]
    async fn test_load_history_missing_file_is_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let history = load_history(&tmp.path().join("none.json"))
            .await
            .expect("load");

        assert!(history.is_empty());
    }

    #[tokio::test]
    async fn test_load_history_invalid_json_returns_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("history.json");
        std::fs::write(&path, "{ broken").expect("write");

        assert!(load_history(&path).await.is_err());
    }

    #[test]
    fn test_format_result_unhealthy_without_status() {
        let formatted = format_result(&result("https://down.example", false, None, Some("boom")));

        assert_eq!(formatted, "❌ https://down.example | N/A | 42ms");
    }

    #[test]
    fn test_format_telegram_alert_none_when_all_healthy() {
        assert!(format_telegram_alert(&[result("https://ok.example", true, None, None)]).is_none());
    }

    #[test]
    fn test_format_telegram_alert_lists_failed_sites_only() {
        let alert = format_telegram_alert(&[
            result("https://ok.example", true, None, None),
            result("https://down.example", false, None, Some("HTTP 503")),
            result("https://mystery.example", false, None, None),
        ])
        .expect("alert");

        assert!(alert.starts_with("🚨 *Проблемы с сайтами:*"));
        assert!(!alert.contains("ok.example"));
        assert!(alert.contains("❌ `https://down.example`\n   Ошибка: HTTP 503\n   Время: 42ms"));
        assert!(alert.contains("❌ `https://mystery.example`\n   Ошибка: Unknown"));
    }

    #[test]
    fn test_detect_changes_reports_status_and_content_changes() {
        let before = previous(vec![
            result("https://recovered.example", false, None, Some("down")),
            result("https://broken.example", true, None, None),
            result("https://silent.example", true, None, None),
            result("https://edited.example", true, Some("v1"), None),
            result("https://same.example", true, Some("v1"), None),
        ]);
        let now = vec![
            result("https://recovered.example", true, None, None),
            result("https://broken.example", false, None, Some("HTTP 500")),
            result("https://silent.example", false, None, None),
            result("https://edited.example", true, Some("v2"), None),
            result("https://same.example", true, Some("v1"), None),
        ];

        let changes = detect_changes(&now, &before);

        assert_eq!(
            changes,
            vec![
                "✅ https://recovered.example восстановлен".to_string(),
                "❌ https://broken.example недоступен: HTTP 500".to_string(),
                "❌ https://silent.example недоступен: Unknown".to_string(),
                "📝 https://edited.example контент изменился".to_string(),
            ]
        );
    }

    #[test]
    fn test_detect_changes_reports_new_sites() {
        let changes = detect_changes(
            &[
                result("https://new-up.example", true, None, None),
                result("https://new-down.example", false, None, None),
            ],
            &HashMap::new(),
        );

        assert_eq!(
            changes,
            vec![
                "✅ https://new-up.example добавлен в мониторинг".to_string(),
                "❌ https://new-down.example добавлен в мониторинг".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn test_check_url_handles_truncated_body_gracefully() {
        let url = crate::test_support::spawn_truncated_http_server().await;
        let res = check_url(&url, 2).await;
        assert_eq!(res.status, Some(200));
        assert!(res.is_healthy);
        assert_eq!(res.content_hash, None);
    }
}
