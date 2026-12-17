//! N8N Monitor and Backup commands
//!
//! Rust implementation of n8n_monitor.py and n8n_backup.py
//!
//! Features:
//! - Health check with auto-restart
//! - Telegram alerts
//! - Workflow backup to JSON
//! - Backup rotation by age and count

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use tokio::fs;
use tokio::time::sleep;
use tracing::{error, info, warn};

/// N8N Monitor configuration from environment
#[derive(Debug, Clone)]
pub struct N8nMonitorConfig {
    pub n8n_url: String,
    pub api_key: Option<String>,
    pub check_interval_secs: u64,
    pub restart_command: String,
    pub max_retries: u32,
    pub timeout_secs: u64,
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<String>,
}

impl Default for N8nMonitorConfig {
    fn default() -> Self {
        Self {
            n8n_url: std::env::var("N8N_URL").unwrap_or_else(|_| "http://localhost:5678".into()),
            api_key: std::env::var("N8N_API_KEY").ok(),
            check_interval_secs: std::env::var("CHECK_INTERVAL")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(60),
            restart_command: std::env::var("N8N_RESTART_COMMAND")
                .unwrap_or_else(|_| "systemctl restart n8n".into()),
            max_retries: std::env::var("MAX_RETRIES")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(3),
            timeout_secs: std::env::var("TIMEOUT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30),
            telegram_bot_token: std::env::var("TELEGRAM_BOT_TOKEN").ok(),
            telegram_chat_id: std::env::var("TELEGRAM_CHAT_ID").ok(),
        }
    }
}

/// N8N Backup configuration
#[derive(Debug, Clone)]
pub struct N8nBackupConfig {
    pub n8n_url: String,
    pub api_key: Option<String>,
    pub backup_dir: PathBuf,
    pub retention_days: u32,
    pub max_backups: u32,
}

impl Default for N8nBackupConfig {
    fn default() -> Self {
        Self {
            n8n_url: std::env::var("N8N_URL").unwrap_or_else(|_| "http://localhost:5678".into()),
            api_key: std::env::var("N8N_API_KEY").ok(),
            backup_dir: std::env::var("BACKUP_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("/srv/backups/n8n")),
            retention_days: std::env::var("RETENTION_DAYS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30),
            max_backups: std::env::var("MAX_BACKUPS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(10),
        }
    }
}

/// Health check result
#[derive(Debug)]
pub struct HealthCheckResult {
    pub is_healthy: bool,
    pub status_code: Option<u16>,
    pub response_time_ms: u64,
    pub error: Option<String>,
}

/// N8N Workflow from API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub id: String,
    pub name: String,
    pub active: bool,
    #[serde(flatten)]
    pub extra: serde_json::Value,
}

/// N8N API response wrapper
#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    data: T,
}

/// Backup info metadata
#[derive(Debug, Serialize, Deserialize)]
pub struct BackupInfo {
    pub timestamp: String,
    pub datetime: String,
    pub n8n_url: String,
    pub workflows_count: usize,
    pub credentials_count: usize,
}

// ============================================================================
// N8N Monitor Functions
// ============================================================================

/// Check N8N health endpoint
pub async fn check_health(config: &N8nMonitorConfig) -> HealthCheckResult {
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(config.timeout_secs))
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap_or_default();

    let url = format!("{}/healthz", config.n8n_url);
    let start = Instant::now();

    let mut request = client.get(&url);
    if let Some(ref api_key) = config.api_key {
        request = request.header("X-N8N-API-KEY", api_key);
    }

    match request.send().await {
        Ok(response) => {
            let elapsed = start.elapsed().as_millis() as u64;
            let status = response.status();

            if status.is_success() {
                info!("N8N is healthy ({}ms)", elapsed);
                HealthCheckResult {
                    is_healthy: true,
                    status_code: Some(status.as_u16()),
                    response_time_ms: elapsed,
                    error: None,
                }
            } else {
                warn!("N8N returned status {}", status);
                HealthCheckResult {
                    is_healthy: false,
                    status_code: Some(status.as_u16()),
                    response_time_ms: elapsed,
                    error: Some(format!("HTTP {}", status)),
                }
            }
        }
        Err(e) => {
            let elapsed = start.elapsed().as_millis() as u64;
            error!("N8N health check failed: {}", e);
            HealthCheckResult {
                is_healthy: false,
                status_code: None,
                response_time_ms: elapsed,
                error: Some(e.to_string()),
            }
        }
    }
}

// Unit tests must explicitly provide a local endpoint for each alert.
#[cfg(test)]
tokio::task_local! {
    static TELEGRAM_API: String;
}

/// Send Telegram alert via Bot API
pub async fn send_telegram_alert(bot_token: &str, chat_id: &str, message: &str) -> Result<()> {
    #[cfg(not(test))]
    let base = "https://api.telegram.org";
    #[cfg(test)]
    let base = TELEGRAM_API.with(Clone::clone);
    let url = format!("{}/bot{}/sendMessage", base, bot_token);
    let client = Client::new();
    let timestamp = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let full_message = format!("N8N Monitor Alert\n\n{}\n\nTime: {}", message, timestamp);

    let params = [("chat_id", chat_id), ("text", &full_message)];

    client
        .post(url)
        .form(&params)
        .send()
        .await
        .context("Failed to send Telegram alert")?;

    info!("Telegram alert sent: {}", message);
    Ok(())
}

impl N8nMonitorConfig {
    async fn notify(&self, message: &str) {
        if let (Some(token), Some(chat_id)) = (&self.telegram_bot_token, &self.telegram_chat_id) {
            let _ = send_telegram_alert(token, chat_id, message).await;
        }
    }
}

/// Restart N8N service
pub async fn restart_n8n(config: &N8nMonitorConfig) -> Result<bool> {
    info!("Attempting to restart N8N...");

    config.notify("Restarting N8N...").await;

    // Execute restart command
    let output = Command::new("sh")
        .arg("-c")
        .arg(&config.restart_command)
        .output()
        .context("Failed to execute restart command")?;

    if output.status.success() {
        info!("N8N restart command executed successfully");

        // Wait for service to start
        sleep(std::time::Duration::from_secs(10)).await;

        // Check if healthy
        let health = check_health(config).await;
        if health.is_healthy {
            config.notify("N8N restarted successfully").await;
            Ok(true)
        } else {
            error!("N8N still unhealthy after restart");
            config.notify("N8N restarted but still unhealthy").await;
            Ok(false)
        }
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        error!("Failed to restart N8N: {}", stderr);
        config
            .notify(&format!("Failed to restart N8N: {}", stderr))
            .await;
        Ok(false)
    }
}

/// Run the N8N monitor loop
pub async fn run_monitor(config: N8nMonitorConfig) -> Result<()> {
    info!("Starting N8N monitor for {}", config.n8n_url);
    info!("Check interval: {}s", config.check_interval_secs);
    info!("Restart command: {}", config.restart_command);

    config.notify("N8N Monitor started").await;

    let mut consecutive_failures: u32 = 0;
    let mut last_restart: Option<DateTime<Utc>> = None;

    loop {
        let result = check_health(&config).await;

        if result.is_healthy {
            if consecutive_failures > 0 {
                info!("N8N recovered after {} failures", consecutive_failures);
                config
                    .notify(&format!(
                        "N8N recovered after {} failures",
                        consecutive_failures
                    ))
                    .await;
            }
            consecutive_failures = 0;
        } else {
            consecutive_failures += 1;
            warn!(
                "Consecutive failures: {}/{}",
                consecutive_failures, config.max_retries
            );

            if consecutive_failures >= config.max_retries {
                // Check if enough time has passed since last restart
                let can_restart = match last_restart {
                    None => true,
                    Some(last) => {
                        let elapsed = Utc::now() - last;
                        elapsed > Duration::seconds(300) // 5 min cooldown
                    }
                };

                if can_restart {
                    error!(
                        "N8N failed {} health checks, initiating restart",
                        config.max_retries
                    );
                    if restart_n8n(&config).await? {
                        consecutive_failures = 0;
                    }
                    last_restart = Some(Utc::now());
                } else {
                    warn!("Skipping restart - cooldown period not elapsed");
                }
            }
        }

        sleep(std::time::Duration::from_secs(config.check_interval_secs)).await;
    }
}

// ============================================================================
// N8N Backup Functions
// ============================================================================

/// Get all workflows from N8N API
pub async fn get_workflows(config: &N8nBackupConfig) -> Result<Vec<Workflow>> {
    let client = Client::builder()
        .danger_accept_invalid_certs(true)
        .build()?;

    let url = format!("{}/api/v1/workflows", config.n8n_url);
    let mut request = client.get(&url);

    if let Some(ref api_key) = config.api_key {
        request = request.header("X-N8N-API-KEY", api_key);
    }

    let response = request
        .send()
        .await
        .context("Failed to connect to N8N API")?;

    if response.status().is_success() {
        let api_response: ApiResponse<Vec<Workflow>> = response.json().await?;
        info!("Retrieved {} workflows", api_response.data.len());
        Ok(api_response.data)
    } else {
        error!("Failed to get workflows: HTTP {}", response.status());
        Ok(Vec::new())
    }
}

/// Get credentials metadata from N8N API
pub async fn get_credentials(config: &N8nBackupConfig) -> Result<Vec<serde_json::Value>> {
    let client = Client::builder()
        .danger_accept_invalid_certs(true)
        .build()?;

    let url = format!("{}/api/v1/credentials", config.n8n_url);
    let mut request = client.get(&url);

    if let Some(ref api_key) = config.api_key {
        request = request.header("X-N8N-API-KEY", api_key);
    }

    match request.send().await {
        Ok(response) if response.status().is_success() => {
            let api_response: ApiResponse<Vec<serde_json::Value>> = response.json().await?;
            info!(
                "Retrieved {} credentials (metadata only)",
                api_response.data.len()
            );
            Ok(api_response.data)
        }
        Ok(response) => {
            warn!("Could not get credentials: HTTP {}", response.status());
            Ok(Vec::new())
        }
        Err(e) => {
            warn!("Could not get credentials: {}", e);
            Ok(Vec::new())
        }
    }
}

/// Create a backup of N8N configuration
pub async fn create_backup(config: &N8nBackupConfig) -> Result<PathBuf> {
    // Ensure backup directory exists
    fs::create_dir_all(&config.backup_dir).await?;

    let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let backup_name = format!("n8n_backup_{}", timestamp);
    let backup_dir = config.backup_dir.join(&backup_name);
    fs::create_dir_all(&backup_dir).await?;

    info!("Creating backup: {}", backup_name);

    // 1. Backup workflows
    let workflows = get_workflows(config).await?;
    if !workflows.is_empty() {
        let workflows_file = backup_dir.join("workflows.json");
        let workflows_json = serde_json::to_string_pretty(&workflows)?;
        fs::write(&workflows_file, workflows_json).await?;
        info!("Saved {} workflows", workflows.len());
    }

    // 2. Backup credentials metadata
    let credentials = get_credentials(config).await?;
    if !credentials.is_empty() {
        let credentials_file = backup_dir.join("credentials_meta.json");
        let credentials_json = serde_json::to_string_pretty(&credentials)?;
        fs::write(&credentials_file, credentials_json).await?;
        info!("Saved {} credentials metadata", credentials.len());
    }

    // 3. Create backup info
    let backup_info = BackupInfo {
        timestamp: timestamp.clone(),
        datetime: Utc::now().to_rfc3339(),
        n8n_url: config.n8n_url.clone(),
        workflows_count: workflows.len(),
        credentials_count: credentials.len(),
    };
    let info_file = backup_dir.join("backup_info.json");
    let info_json = serde_json::to_string_pretty(&backup_info)?;
    fs::write(&info_file, info_json).await?;

    // 4. Create tar.gz archive
    let archive_path = config.backup_dir.join(format!("{}.tar.gz", backup_name));

    // Use tar command for simplicity
    let output = Command::new("tar")
        .args([
            "-czf",
            archive_path.to_str().unwrap(),
            "-C",
            config.backup_dir.to_str().unwrap(),
            &backup_name,
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        error!("Failed to create archive: {}", stderr);
        anyhow::bail!("Failed to create tar archive");
    }

    info!("Created archive: {:?}", archive_path);

    // 5. Cleanup temporary directory
    fs::remove_dir_all(&backup_dir).await?;

    Ok(archive_path)
}

/// List all available backups
pub async fn list_backups(config: &N8nBackupConfig) -> Result<Vec<(PathBuf, u64, i64)>> {
    let mut backups = Vec::new();

    if !config.backup_dir.exists() {
        info!("No backups found");
        return Ok(backups);
    }

    let mut entries = fs::read_dir(&config.backup_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path
            .file_name()
            .map(|n| n.to_string_lossy().starts_with("n8n_backup_"))
            .unwrap_or(false)
            && path.extension().map(|e| e == "gz").unwrap_or(false)
        {
            let metadata = entry.metadata().await?;
            let size = metadata.len();
            let modified = metadata.modified()?;
            let modified_dt: DateTime<Utc> = modified.into();
            let age_days = (Utc::now() - modified_dt).num_days();
            backups.push((path, size, age_days));
        }
    }

    // Sort by modification time (newest first)
    backups.sort_by(|a, b| b.2.cmp(&a.2).reverse());

    if backups.is_empty() {
        info!("No backups found");
    } else {
        info!("Available backups ({}):", backups.len());
        for (path, size, age) in &backups {
            let size_mb = *size as f64 / (1024.0 * 1024.0);
            info!(
                "  {} ({:.2} MB, {} days old)",
                path.file_name().unwrap().to_string_lossy(),
                size_mb,
                age
            );
        }
    }

    Ok(backups)
}

/// Cleanup old backups based on retention policy
pub async fn cleanup_backups(config: &N8nBackupConfig) -> Result<(u32, u32)> {
    let mut backups = list_backups(config).await?;
    let mut removed_by_age = 0u32;
    let mut removed_by_count = 0u32;

    // Remove by age
    let retention_days = config.retention_days as i64;
    backups.retain(|(path, _, age)| {
        if *age > retention_days {
            if let Err(e) = std::fs::remove_file(path) {
                error!("Failed to remove {:?}: {}", path, e);
            } else {
                info!(
                    "Removed old backup: {} (age: {} days)",
                    path.file_name().unwrap().to_string_lossy(),
                    age
                );
                removed_by_age += 1;
            }
            false
        } else {
            true
        }
    });

    // Remove by count (oldest first)
    for (path, _, _) in backups.into_iter().skip(config.max_backups as usize).rev() {
        if let Err(e) = std::fs::remove_file(&path) {
            error!("Failed to remove {:?}: {}", path, e);
        } else {
            info!(
                "Removed excess backup: {}",
                path.file_name().unwrap().to_string_lossy()
            );
            removed_by_count += 1;
        }
    }

    if removed_by_age > 0 || removed_by_count > 0 {
        info!(
            "Cleanup: removed {} by age, {} by count",
            removed_by_age, removed_by_count
        );
    } else {
        info!("No backups to remove");
    }

    Ok((removed_by_age, removed_by_count))
}

/// Restore N8N configuration from backup
pub async fn restore_backup(config: &N8nBackupConfig, backup_file: &Path) -> Result<bool> {
    if !backup_file.exists() {
        error!("Backup file not found: {:?}", backup_file);
        return Ok(false);
    }

    info!("Restoring from: {:?}", backup_file);

    // Extract archive to temp directory
    let temp_dir = config.backup_dir.join("restore_temp");
    fs::create_dir_all(&temp_dir).await?;

    let output = Command::new("tar")
        .args([
            "-xzf",
            backup_file.to_str().unwrap(),
            "-C",
            temp_dir.to_str().unwrap(),
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        error!("Failed to extract archive: {}", stderr);
        fs::remove_dir_all(&temp_dir).await?;
        return Ok(false);
    }

    // Find extracted directory
    let mut entries = fs::read_dir(&temp_dir).await?;
    let mut backup_data_dir = None;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("n8n_backup_") {
            backup_data_dir = Some(entry.path());
            break;
        }
    }

    let backup_data_dir = match backup_data_dir {
        Some(dir) => dir,
        None => {
            error!("No backup data found in archive");
            fs::remove_dir_all(&temp_dir).await?;
            return Ok(false);
        }
    };

    // Read workflows
    let workflows_file = backup_data_dir.join("workflows.json");
    if workflows_file.exists() {
        let content = fs::read_to_string(&workflows_file).await?;
        let workflows: Vec<serde_json::Value> = serde_json::from_str(&content)?;
        info!("Found {} workflows in backup", workflows.len());
        warn!("Workflow restoration via API not yet implemented");
        info!(
            "You can manually import workflows from: {:?}",
            workflows_file
        );
    }

    info!("Backup extracted successfully");

    // Cleanup temp directory
    fs::remove_dir_all(&temp_dir).await?;

    Ok(true)
}

// ============================================================================
// CLI Entry Points
// ============================================================================

/// Run N8N monitor (CLI entry point)
pub async fn run_monitor_cli() -> Result<()> {
    let config = N8nMonitorConfig::default();
    run_monitor(config).await
}

/// Run N8N backup command
pub async fn run_backup_cli(action: &str, file: Option<&Path>) -> Result<()> {
    let config = N8nBackupConfig::default();

    match action {
        "backup" => {
            let archive = create_backup(&config).await?;
            println!("Backup created: {:?}", archive);
        }
        "list" => {
            list_backups(&config).await?;
        }
        "cleanup" => {
            cleanup_backups(&config).await?;
        }
        "restore" => {
            let file = file.context("Please specify backup file with --file")?;
            restore_backup(&config, file).await?;
        }
        _ => {
            anyhow::bail!(
                "Unknown action: {}. Use: backup, list, cleanup, restore",
                action
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::isolated;
    use httpmock::prelude::{MockServer, GET, POST};
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn test_default_monitor_config() {
        let config = N8nMonitorConfig::default();
        assert!(config.n8n_url.contains("localhost") || config.n8n_url.contains("5678"));
        assert!(config.max_retries >= 1);
    }

    #[test]
    fn test_default_backup_config() {
        let config = N8nBackupConfig::default();
        assert!(config.retention_days >= 1);
        assert!(config.max_backups >= 1);
    }

    #[test]
    fn test_monitor_config_check_interval() {
        let config = N8nMonitorConfig::default();
        assert!(config.check_interval_secs >= 1);
        assert!(config.timeout_secs >= 1);
    }

    #[test]
    fn test_monitor_config_restart_command() {
        let config = N8nMonitorConfig::default();
        assert!(!config.restart_command.is_empty());
    }

    #[test]
    fn test_backup_config_backup_dir() {
        let config = N8nBackupConfig::default();
        assert!(!config.backup_dir.as_os_str().is_empty());
    }

    #[tokio::test]
    async fn test_check_health_sends_api_key_and_accepts_no_content() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET)
                .path("/healthz")
                .header("X-N8N-API-KEY", "test-key");
            then.status(204);
        });
        let config = N8nMonitorConfig {
            n8n_url: server.base_url(),
            api_key: Some("test-key".into()),
            timeout_secs: 10,
            ..Default::default()
        };

        let result = check_health(&config).await;
        assert!(result.is_healthy);
        assert_eq!(result.status_code, Some(204));
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn test_check_health_distinguishes_http_and_request_errors() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET)
                .path("/healthz")
                .header_missing("X-N8N-API-KEY");
            then.status(503);
        });
        let mut config = N8nMonitorConfig {
            n8n_url: server.base_url(),
            api_key: None,
            timeout_secs: 10,
            ..Default::default()
        };

        let result = check_health(&config).await;
        assert!(!result.is_healthy);
        assert_eq!(result.status_code, Some(503));
        assert!(result.error.unwrap().contains("503"));

        config.n8n_url = "invalid url".into();
        let result = check_health(&config).await;
        assert!(!result.is_healthy);
        assert_eq!(result.status_code, None);
        assert!(result.error.is_some());
    }

    #[tokio::test]
    async fn test_alert_sends_formatted_message_and_reports_request_errors() -> Result<()> {
        let server = MockServer::start_async().await;
        let alert = server.mock(|when, then| {
            when.method(POST)
                .path("/botfake/sendMessage")
                .form_urlencoded_tuple("chat_id", "-21")
                .form_urlencoded_tuple_prefix("text", "N8N Monitor Alert\n\nA & B\n\nTime: ");
            then.status(200);
        });
        let config = N8nMonitorConfig {
            telegram_bot_token: Some("fake".into()),
            telegram_chat_id: Some("-21".into()),
            ..Default::default()
        };
        TELEGRAM_API
            .scope(server.base_url(), config.notify("A & B"))
            .await;
        alert.assert_calls(1);
        let error = TELEGRAM_API
            .scope(
                "invalid url".into(),
                send_telegram_alert("fake", "-21", "test"),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Failed to send Telegram alert"));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn test_restart_requires_healthy_service_after_command() -> Result<()> {
        let server = MockServer::start();
        let probe = server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(200);
        });
        let mut config = N8nMonitorConfig {
            restart_command: "exit 0".into(),
            n8n_url: "invalid url".into(),
            api_key: None,
            telegram_bot_token: None,
            telegram_chat_id: None,
            timeout_secs: 10,
            ..Default::default()
        };
        assert!(!restart_n8n(&config).await?);
        config.n8n_url = server.base_url();
        let restart = restart_n8n(&config);
        tokio::pin!(restart);
        assert!(futures::poll!(&mut restart).is_pending());
        probe.assert_calls(0);
        // Skip the startup delay, then give the HTTP request its real clock.
        tokio::time::advance(std::time::Duration::from_secs(10)).await;
        tokio::time::resume();
        assert!(restart.await?);
        probe.assert_calls(1);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn test_monitor_cli_reports_missing_shell() {
        if !isolated(&[
            ("PATH", Some("")),
            ("N8N_URL", Some("invalid url")),
            ("N8N_API_KEY", None),
            ("TELEGRAM_BOT_TOKEN", None),
            ("TELEGRAM_CHAT_ID", None),
            ("N8N_RESTART_COMMAND", Some("exit 1")),
            ("MAX_RETRIES", Some("1")),
        ]) {
            return;
        }
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), run_monitor_cli())
            .await
            .expect("restart error should stop monitoring")
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to execute restart command"));
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_monitor_cli_limits_restart_attempts_during_cooldown() -> Result<()> {
        if !isolated(&[
            ("N8N_URL", Some("invalid url")),
            ("N8N_API_KEY", None),
            ("TELEGRAM_BOT_TOKEN", None),
            ("TELEGRAM_CHAT_ID", None),
            ("CHECK_INTERVAL", Some("10")),
            ("MAX_RETRIES", Some("2")),
            ("TIMEOUT", Some("5")),
            ("N8N_RESTART_COMMAND", Some("printf . >> attempts; exit 1")),
        ]) {
            return Ok(());
        }
        let wait = std::time::Duration::from_secs(31);
        let logs = crate::test_support::capture_logs();
        let result = tokio::time::timeout(wait, run_monitor_cli()).await;
        assert!(result.is_err());
        assert_eq!(fs::read_to_string("attempts").await?, ".");
        assert!(logs
            .text()
            .contains("Skipping restart - cooldown period not elapsed"));
        Ok(())
    }

    #[tokio::test]
    async fn test_successful_restart_resets_failure_count_before_cooldown() -> Result<()> {
        use httpmock::prelude::HttpMockResponse;
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        let server = MockServer::start_async().await;
        let requests = AtomicUsize::new(0);
        server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.respond_with(move |_| {
                // Initial failure, successful restart check, then a new failure.
                let second = requests.fetch_add(1, Ordering::Relaxed) == 1;
                HttpMockResponse::builder()
                    .status(if second { 200 } else { 503 })
                    .build()
            });
        });
        let config = N8nMonitorConfig {
            n8n_url: server.base_url(),
            api_key: None,
            telegram_bot_token: None,
            telegram_chat_id: None,
            restart_command: "exit 0".into(),
            check_interval_secs: 0,
            timeout_secs: 10,
            max_retries: 1,
        };
        let logs = crate::test_support::capture_logs();
        let monitor = run_monitor(config);
        tokio::pin!(monitor);
        for event in [
            "restart command executed successfully",
            "Skipping restart - cooldown",
        ] {
            tokio::select! {
                result=&mut monitor=>panic!("monitor stopped unexpectedly: {result:?}"),
                _=tokio::time::sleep(Duration::from_secs(20))=>panic!("missing {event}: {}",logs.text()),
                _=async {while !logs.text().contains(event) {tokio::task::yield_now().await;}}=>{}
            }
            if event.starts_with("restart") {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(11)).await;
                tokio::time::resume();
            }
        }
        let output = logs.text();
        assert_eq!(
            output
                .matches("restart command executed successfully")
                .count(),
            1
        );
        assert!(output.matches("Consecutive failures: 1/1").count() >= 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_monitor_recovery_resets_consecutive_failures() {
        use httpmock::prelude::HttpMockResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start_async().await;
        let requests = AtomicUsize::new(0);
        let probe = server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.respond_with(move |_| {
                let i = requests.fetch_add(1, Ordering::Relaxed);
                let status = if matches!(i, 0 | 2) { 200 } else { 503 };
                HttpMockResponse::builder().status(status).build()
            });
        });
        let config = N8nMonitorConfig {
            n8n_url: server.base_url(),
            api_key: None,
            telegram_bot_token: None,
            telegram_chat_id: None,
            check_interval_secs: 0,
            max_retries: 2,
            timeout_secs: 10,
            // A NUL byte stops execution at the OS argument boundary.
            restart_command: "invalid\0command".into(),
        };
        let err = tokio::time::timeout(std::time::Duration::from_secs(15), run_monitor(config))
            .await
            .expect("monitor should attempt a restart")
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to execute restart command"));
        probe.assert_calls(5);
    }

    #[tokio::test]
    async fn test_backup_cli_handles_denied_api_access_and_validates_actions() -> Result<()> {
        let server = MockServer::start_async().await;
        let denied = server.mock(|when, then| {
            when.method(GET).header_missing("X-N8N-API-KEY");
            then.status(403);
        });
        if !isolated(&[
            ("N8N_URL", Some(&server.base_url())),
            ("N8N_API_KEY", None),
            ("BACKUP_DIR", Some("backups")),
            ("RETENTION_DAYS", Some("14")),
            ("MAX_BACKUPS", Some("2")),
        ]) {
            denied.assert_calls(2);
            return Ok(());
        }
        let config = N8nBackupConfig::default();
        assert_eq!(config.retention_days, 14);
        assert_eq!(config.max_backups, 2);
        run_backup_cli("backup", None).await?;
        run_backup_cli("list", None).await?;
        run_backup_cli("cleanup", None).await?;
        let backups = list_backups(&config).await?;
        assert_eq!(backups.len(), 1);
        run_backup_cli("restore", Some(&backups[0].0)).await?;
        assert!(!config.backup_dir.join("restore_temp").exists());
        let missing = run_backup_cli("restore", None).await.unwrap_err();
        assert!(missing.to_string().contains("--file"));
        let invalid = run_backup_cli("invalid", None).await.unwrap_err();
        assert!(invalid.to_string().contains("Unknown action"));
        Ok(())
    }

    #[tokio::test]
    async fn test_backup_requires_workflows_connection_but_tolerates_missing_credentials() {
        let config = N8nBackupConfig {
            n8n_url: "invalid url".into(),
            api_key: None,
            ..Default::default()
        };
        let err = get_workflows(&config).await.unwrap_err();
        assert!(err.to_string().contains("Failed to connect to N8N API"));
        assert!(get_credentials(&config).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_backup_reports_tar_failure_and_retains_source_files() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if !isolated(&[("PATH", Some("."))]) {
            return Ok(());
        }
        fs::write("tar", b"#!/bin/sh\necho 'disk full' >&2\nexit 1\n").await?;
        fs::set_permissions("tar", std::fs::Permissions::from_mode(0o700)).await?;
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET);
            then.status(200).json_body(json!({"data": []}));
        });
        let config = N8nBackupConfig {
            n8n_url: server.base_url(),
            api_key: None,
            backup_dir: PathBuf::from("backups"),
            ..Default::default()
        };
        let logs = crate::test_support::capture_logs();
        let err = create_backup(&config).await.unwrap_err();
        assert_eq!(err.to_string(), "Failed to create tar archive");
        assert!(logs.text().contains("disk full"));
        let mut files = fs::read_dir(&config.backup_dir).await?;
        let source = files.next_entry().await?.expect("backup source");
        assert!(source.path().join("backup_info.json").is_file());
        assert!(files.next_entry().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_backup_preserves_workflows_and_credentials_and_extracts_cleanly() -> Result<()> {
        let logs = crate::test_support::capture_logs();
        let server = MockServer::start_async().await;
        let workflows = json!([{
            "id": "w1", "name": "Sync", "active": true,
            "nodes": [{"type": "webhook"}], "connections": {}
        }]);
        let metadata = json!([{"id": "c1", "name": "Calendar"}, {"id": "c2", "name": "Email"}]);
        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/workflows")
                .header("X-N8N-API-KEY", "test-key");
            then.status(200).json_body(json!({"data": workflows}));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/credentials")
                .header("X-N8N-API-KEY", "test-key");
            then.status(200).json_body(json!({"data": metadata}));
        });
        let dir = tempdir()?;
        let config = N8nBackupConfig {
            n8n_url: server.base_url(),
            api_key: Some("test-key".into()),
            backup_dir: dir.path().join("backups"),
            ..Default::default()
        };

        let archive = create_backup(&config).await?;
        let name = archive
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".tar.gz"))
            .context("Expected a .tar.gz archive")?;
        assert!(!config.backup_dir.join(name).exists());
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .status()?;
        assert!(status.success());
        let extracted = dir.path().join(name);
        let read_json = |file: &str| -> Result<serde_json::Value> {
            let contents = std::fs::read(extracted.join(file))?;
            Ok(serde_json::from_slice(&contents)?)
        };
        assert_eq!(read_json("workflows.json")?, workflows);
        assert_eq!(read_json("credentials_meta.json")?, metadata);
        let info: BackupInfo = serde_json::from_value(read_json("backup_info.json")?)?;
        assert_eq!(info.n8n_url, config.n8n_url);
        assert_eq!(name, format!("n8n_backup_{}", info.timestamp));
        assert_eq!(info.workflows_count, 1);
        assert_eq!(info.credentials_count, 2);

        assert!(restore_backup(&config, &archive).await?);
        assert!(!config.backup_dir.join("restore_temp").exists());
        let output = logs.text();
        assert!(output.contains("Retrieved 2 credentials (metadata only)"));
        assert!(output.contains("Found 1 workflows in backup"));
        assert!(!output.contains("test-key"));
        Ok(())
    }

    #[tokio::test]
    async fn test_restore_backup_rejects_missing_or_corrupt_archive() -> Result<()> {
        let dir = tempdir()?;
        let config = N8nBackupConfig {
            backup_dir: dir.path().to_owned(),
            ..Default::default()
        };
        let archive = dir.path().join("n8n_backup_bad.tar.gz");
        assert!(!restore_backup(&config, &archive).await?);
        fs::write(&archive, b"not an archive").await?;
        assert!(!restore_backup(&config, &archive).await?);
        assert!(!dir.path().join("restore_temp").exists());
        fs::create_dir(dir.path().join("other")).await?;
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("other")
            .status()?;
        assert!(status.success());
        assert!(!restore_backup(&config, &archive).await?);
        assert!(!dir.path().join("restore_temp").exists());
        Ok(())
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_cleanup_does_not_count_failed_removals() -> Result<()> {
        let dir = tempdir()?;
        let mut config = N8nBackupConfig {
            backup_dir: dir.path().to_owned(),
            retention_days: 0,
            max_backups: 0,
            ..Default::default()
        };
        let folder = dir.path().join("n8n_backup_folder.tar.gz");
        fs::create_dir(&folder).await?;
        // A directory matching the archive pattern cannot be removed as a file.
        assert_eq!(cleanup_backups(&config).await?, (0, 0));
        assert!(folder.is_dir());
        config.max_backups = 1;
        std::fs::File::open(&folder)?.set_modified(std::time::UNIX_EPOCH)?;
        assert_eq!(cleanup_backups(&config).await?, (0, 0));
        assert!(folder.is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn test_cleanup_backups_expires_by_age_then_limits_count() -> Result<()> {
        let logs = crate::test_support::capture_logs();
        let dir = tempdir()?;
        let config = N8nBackupConfig {
            backup_dir: dir.path().join("backups"),
            retention_days: 7,
            max_backups: 2,
            ..Default::default()
        };
        assert!(list_backups(&config).await?.is_empty());
        fs::create_dir(&config.backup_dir).await?;
        assert!(list_backups(&config).await?.is_empty());
        // Keep modification times well away from day boundaries.
        let half_day_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(12 * 3600);
        let backup = |days| config.backup_dir.join(format!("n8n_backup_{days}.tar.gz"));
        for days in [7, 1, 10, 3] {
            let file = std::fs::File::create(backup(days))?;
            file.set_modified(half_day_ago - std::time::Duration::from_secs(days * 86_400))?;
        }
        let unrelated = config.backup_dir.join("other.tar.gz");
        fs::write(&unrelated, b"keep").await?;

        assert_eq!(cleanup_backups(&config).await?, (1, 1));
        assert!(backup(1).exists() && backup(3).exists());
        assert!(!backup(7).exists() && !backup(10).exists());
        assert!(unrelated.exists());
        assert_eq!(cleanup_backups(&config).await?, (0, 0));
        assert!(logs.text().contains("removed 1 by age, 1 by count"));
        Ok(())
    }

    #[test]
    fn test_workflow_serialization() {
        let workflow = Workflow {
            id: "123".to_string(),
            name: "Test Workflow".to_string(),
            active: true,
            extra: serde_json::json!({}),
        };

        let json = serde_json::to_string(&workflow).unwrap();
        assert!(json.contains("Test Workflow"));
        assert!(json.contains("123"));

        let parsed: Workflow = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, "123");
        assert_eq!(parsed.name, "Test Workflow");
        assert!(parsed.active);
    }

    #[test]
    fn test_backup_info_serialization() {
        let info = BackupInfo {
            timestamp: "20241201_120000".to_string(),
            datetime: "2024-12-01T12:00:00Z".to_string(),
            n8n_url: "http://localhost:5678".to_string(),
            workflows_count: 10,
            credentials_count: 5,
        };

        let json = serde_json::to_string_pretty(&info).unwrap();
        assert!(json.contains("20241201_120000"));
        assert!(json.contains("workflows_count"));

        let parsed: BackupInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.workflows_count, 10);
        assert_eq!(parsed.credentials_count, 5);
    }

    #[test]
    fn test_workflow_with_extra_fields() {
        let json = r#"{
            "id": "456",
            "name": "Complex Workflow",
            "active": false,
            "nodes": [],
            "connections": {}
        }"#;

        let workflow: Workflow = serde_json::from_str(json).unwrap();
        assert_eq!(workflow.id, "456");
        assert_eq!(workflow.name, "Complex Workflow");
        assert!(!workflow.active);
        // Extra fields should be captured in `extra`
        assert!(workflow.extra.get("nodes").is_some());
    }

    #[test]
    fn test_monitor_config_telegram_optional() {
        let config = N8nMonitorConfig::default();
        // Telegram config should be optional (None if env vars not set)
        // This test just verifies the structure allows None
        let _ = config.telegram_bot_token;
        let _ = config.telegram_chat_id;
    }

    #[test]
    fn test_backup_config_api_key_optional() {
        let config = N8nBackupConfig::default();
        // API key should be optional
        let _ = config.api_key;
    }
}
