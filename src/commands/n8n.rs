//! N8N Monitor and Backup commands
//!
//! Rust implementation of n8n_monitor.py and n8n_backup.py
//!
//! Features:
//! - Health check with auto-restart
//! - Telegram alerts
//! - Workflow backup to JSON
//! - Backup rotation by age and count

use crate::operations::{monitor_until_shutdown, MonitorOperations};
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

const TELEGRAM_API_BASE: &str = "https://api.telegram.org";
/// Pause between a successful restart command and the follow-up health check.
const RESTART_SETTLE: std::time::Duration = std::time::Duration::from_secs(10);
/// Minimum number of seconds between two automatic restarts.
const RESTART_COOLDOWN_SECS: i64 = 300;

/// External endpoint and delay the monitor depends on (tests substitute fast local ones).
struct MonitorRuntime<'a> {
    telegram_api: &'a str,
    restart_settle: std::time::Duration,
    operations: MonitorOperations,
}

const LIVE_RUNTIME: MonitorRuntime<'static> = MonitorRuntime {
    telegram_api: TELEGRAM_API_BASE,
    restart_settle: RESTART_SETTLE,
    operations: MonitorOperations::Configured,
};

/// Parse an optional (environment) value, falling back to `default` when absent or invalid.
fn parse_or<T: std::str::FromStr>(value: Option<String>, default: T) -> T {
    value.and_then(|s| s.parse().ok()).unwrap_or(default)
}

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
            check_interval_secs: parse_or(std::env::var("CHECK_INTERVAL").ok(), 60),
            restart_command: std::env::var("N8N_RESTART_COMMAND")
                .unwrap_or_else(|_| "systemctl restart n8n".into()),
            max_retries: parse_or(std::env::var("MAX_RETRIES").ok(), 3),
            timeout_secs: parse_or(std::env::var("TIMEOUT").ok(), 30),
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
            retention_days: parse_or(std::env::var("RETENTION_DAYS").ok(), 30),
            max_backups: parse_or(std::env::var("MAX_BACKUPS").ok(), 10),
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
        .danger_accept_invalid_certs(crate::n8n::accept_invalid_certs())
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

/// Send Telegram alert via Bot API
pub async fn send_telegram_alert(bot_token: &str, chat_id: &str, message: &str) -> Result<()> {
    send_telegram_alert_via(TELEGRAM_API_BASE, bot_token, chat_id, message).await
}

/// Send a Telegram alert through the Bot API rooted at `api_base`.
async fn send_telegram_alert_via(
    api_base: &str,
    bot_token: &str,
    chat_id: &str,
    message: &str,
) -> Result<()> {
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .context("Failed to build the Telegram client")?;
    let url = format!("{}/bot{}/sendMessage", api_base, bot_token);

    let timestamp = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let full_message = format!("N8N Monitor Alert\n\n{}\n\nTime: {}", message, timestamp);

    let params = [("chat_id", chat_id), ("text", &full_message)];

    client
        .post(&url)
        .form(&params)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Failed to send Telegram alert")?;

    info!("Telegram alert sent: {}", message);
    Ok(())
}

/// Send an alert when Telegram is configured; delivery failures are ignored.
async fn notify(config: &N8nMonitorConfig, runtime: &MonitorRuntime<'_>, message: &str) {
    if let (Some(token), Some(chat_id)) = (&config.telegram_bot_token, &config.telegram_chat_id) {
        let _ = send_telegram_alert_via(runtime.telegram_api, token, chat_id, message).await;
    }
}

/// Restart N8N service
pub async fn restart_n8n(config: &N8nMonitorConfig) -> Result<bool> {
    restart_n8n_with(config, &LIVE_RUNTIME).await
}

async fn restart_n8n_with(config: &N8nMonitorConfig, runtime: &MonitorRuntime<'_>) -> Result<bool> {
    info!("Attempting to restart N8N...");

    // Send alert before restart
    notify(config, runtime, "Restarting N8N...").await;

    let output = runtime
        .operations
        .restart_n8n(&config.restart_command)
        .await?;
    if output.code != 0 {
        let stderr = crate::text::suffix_bytes(&output.stderr, 3000);
        error!("Failed to restart N8N: {}", stderr);
        notify(
            config,
            runtime,
            &format!("Failed to restart N8N: {}", stderr),
        )
        .await;
        return Ok(false);
    }

    info!("N8N restart command executed successfully");

    // Wait for service to start
    sleep(runtime.restart_settle).await;

    // Check if healthy
    if check_health(config).await.is_healthy {
        notify(config, runtime, "N8N restarted successfully").await;
        return Ok(true);
    }

    error!("N8N still unhealthy after restart");
    notify(config, runtime, "N8N restarted but still unhealthy").await;
    Ok(false)
}

/// Failure bookkeeping carried between monitor iterations.
#[derive(Debug, Default)]
struct MonitorState {
    consecutive_failures: u32,
    last_restart: Option<DateTime<Utc>>,
}

/// Whether the restart cooldown has elapsed since `last_restart`.
fn restart_allowed(last_restart: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    match last_restart {
        None => true,
        Some(last) => now - last > Duration::seconds(RESTART_COOLDOWN_SECS),
    }
}

/// One monitor iteration: check health, alert on recovery, restart after repeated failures.
async fn monitor_tick(
    config: &N8nMonitorConfig,
    state: &mut MonitorState,
    runtime: &MonitorRuntime<'_>,
) -> Result<()> {
    if check_health(config).await.is_healthy {
        if state.consecutive_failures > 0 {
            info!(
                "N8N recovered after {} failures",
                state.consecutive_failures
            );
            let message = format!(
                "N8N recovered after {} failures",
                state.consecutive_failures
            );
            notify(config, runtime, &message).await;
        }
        state.consecutive_failures = 0;
        return Ok(());
    }

    state.consecutive_failures += 1;
    warn!(
        "Consecutive failures: {}/{}",
        state.consecutive_failures, config.max_retries
    );

    if state.consecutive_failures < config.max_retries {
        return Ok(());
    }

    if !restart_allowed(state.last_restart, Utc::now()) {
        warn!("Skipping restart - cooldown period not elapsed");
        return Ok(());
    }

    error!(
        "N8N failed {} health checks, initiating restart",
        config.max_retries
    );
    if restart_n8n_with(config, runtime).await? {
        state.consecutive_failures = 0;
    }
    state.last_restart = Some(Utc::now());
    Ok(())
}

/// Run the N8N monitor loop
pub async fn run_monitor(config: N8nMonitorConfig) -> Result<()> {
    info!("Starting N8N monitor for {}", config.n8n_url);
    info!("Check interval: {}s", config.check_interval_secs);

    // Send startup alert
    notify(&config, &LIVE_RUNTIME, "N8N Monitor started").await;

    let mut state = MonitorState::default();
    monitor_until_shutdown(
        std::time::Duration::from_secs(config.check_interval_secs),
        crate::runtime::shutdown(),
        async || monitor_tick(&config, &mut state, &LIVE_RUNTIME).await,
    )
    .await
}

// ============================================================================
// N8N Backup Functions
// ============================================================================

/// Get all workflows from N8N API
pub async fn get_workflows(config: &N8nBackupConfig) -> Result<Vec<Workflow>> {
    let client = Client::builder()
        .danger_accept_invalid_certs(crate::n8n::accept_invalid_certs())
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
        .danger_accept_invalid_certs(crate::n8n::accept_invalid_certs())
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
    while backups.len() > config.max_backups as usize {
        if let Some((path, _, _)) = backups.pop() {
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
    run_backup_action(&N8nBackupConfig::default(), action, file).await
}

async fn run_backup_action(
    config: &N8nBackupConfig,
    action: &str,
    file: Option<&Path>,
) -> Result<()> {
    match action {
        "backup" => {
            let archive = create_backup(config).await?;
            println!("Backup created: {:?}", archive);
        }
        "list" => {
            list_backups(config).await?;
        }
        "cleanup" => {
            cleanup_backups(config).await?;
        }
        "restore" => {
            let file = file.context("Please specify backup file with --file")?;
            restore_backup(config, file).await?;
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
    use crate::test_support::unreachable_url;
    use httpmock::prelude::*;
    use serde_json::json;
    use std::time::SystemTime;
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

    #[test]
    fn test_health_check_result_healthy() {
        let result = HealthCheckResult {
            is_healthy: true,
            status_code: Some(200),
            response_time_ms: 50,
            error: None,
        };
        assert!(result.is_healthy);
        assert_eq!(result.status_code, Some(200));
    }

    #[test]
    fn test_health_check_result_unhealthy() {
        let result = HealthCheckResult {
            is_healthy: false,
            status_code: Some(500),
            response_time_ms: 100,
            error: Some("Internal Server Error".to_string()),
        };
        assert!(!result.is_healthy);
        assert!(result.error.is_some());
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

    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    fn monitor_config(n8n_url: &str) -> N8nMonitorConfig {
        N8nMonitorConfig {
            n8n_url: n8n_url.to_string(),
            api_key: None,
            check_interval_secs: 1,
            restart_command: "true".to_string(),
            max_retries: 3,
            timeout_secs: 5,
            telegram_bot_token: None,
            telegram_chat_id: None,
        }
    }

    fn with_telegram(mut config: N8nMonitorConfig) -> N8nMonitorConfig {
        config.telegram_bot_token = Some("TOKEN".to_string());
        config.telegram_chat_id = Some("42".to_string());
        config
    }

    fn fast_runtime(telegram_api: &str) -> MonitorRuntime<'_> {
        MonitorRuntime {
            telegram_api,
            restart_settle: std::time::Duration::ZERO,
            operations: MonitorOperations::Temporary(tempfile::tempdir().expect("monitor state")),
        }
    }

    fn backup_config(n8n_url: &str, backup_dir: &Path) -> N8nBackupConfig {
        N8nBackupConfig {
            n8n_url: n8n_url.to_string(),
            api_key: Some("secret".to_string()),
            backup_dir: backup_dir.to_path_buf(),
            retention_days: 30,
            max_backups: 10,
        }
    }

    /// Mock for a Telegram alert whose text contains `fragment`.
    fn alert_mock<'a>(server: &'a MockServer, fragment: &str) -> httpmock::Mock<'a> {
        server.mock(|when, then| {
            when.method(POST)
                .path("/botTOKEN/sendMessage")
                .form_urlencoded_tuple("chat_id", "42")
                .form_urlencoded_tuple_includes("text", fragment);
            then.status(200);
        })
    }

    fn mock_n8n_api(
        server: &MockServer,
        workflows: serde_json::Value,
        credentials: serde_json::Value,
    ) {
        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/workflows")
                .header("X-N8N-API-KEY", "secret");
            then.status(200).json_body(json!({ "data": workflows }));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/credentials")
                .header("X-N8N-API-KEY", "secret");
            then.status(200).json_body(json!({ "data": credentials }));
        });
    }

    fn set_age_days(path: &Path, days: u64) {
        let mtime = SystemTime::now() - std::time::Duration::from_secs(days * 24 * 60 * 60);
        std::fs::File::open(path)
            .expect("open for mtime")
            .set_modified(mtime)
            .expect("set mtime");
    }

    fn write_backup_file(dir: &Path, name: &str, size: usize, age_days: u64) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; size]).expect("write backup");
        set_age_days(&path, age_days);
        path
    }

    fn tar_listing(archive: &Path) -> String {
        let output = Command::new("tar")
            .arg("-tzf")
            .arg(archive)
            .output()
            .expect("tar list");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn tar_read_member(archive: &Path, member: &str) -> String {
        let output = Command::new("tar")
            .arg("-xzOf")
            .arg(archive)
            .arg(member)
            .output()
            .expect("tar extract");
        assert!(output.status.success(), "member {} missing", member);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    // ------------------------------------------------------------------
    // Config parsing
    // ------------------------------------------------------------------

    #[test]
    fn test_parse_or_uses_valid_value() {
        assert_eq!(parse_or(Some("15".to_string()), 60u64), 15);
    }

    #[test]
    fn test_parse_or_falls_back_on_invalid_or_missing_value() {
        assert_eq!(parse_or(Some("soon".to_string()), 60u64), 60);
        assert_eq!(parse_or(Some("-1".to_string()), 3u32), 3);
        assert_eq!(parse_or::<u32>(None, 10), 10);
    }

    // ------------------------------------------------------------------
    // Health check and alerts
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_check_health_success_sends_api_key() {
        let server = MockServer::start_async().await;
        let health = server.mock(|when, then| {
            when.method(GET)
                .path("/healthz")
                .header("X-N8N-API-KEY", "monitor-key");
            then.status(200);
        });
        let mut config = monitor_config(&server.base_url());
        config.api_key = Some("monitor-key".to_string());

        let result = check_health(&config).await;

        health.assert_calls(1);
        assert!(result.is_healthy);
        assert_eq!(result.status_code, Some(200));
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn test_check_health_error_status_reports_http_code() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(503);
        });

        let result = check_health(&monitor_config(&server.base_url())).await;

        assert!(!result.is_healthy);
        assert_eq!(result.status_code, Some(503));
        assert_eq!(
            result.error.as_deref(),
            Some("HTTP 503 Service Unavailable")
        );
    }

    #[tokio::test]
    async fn test_check_health_unreachable_reports_connection_error() {
        let result = check_health(&monitor_config(&unreachable_url())).await;

        assert!(!result.is_healthy);
        assert_eq!(result.status_code, None);
        assert!(result.error.is_some_and(|e| !e.is_empty()));
    }

    #[tokio::test]
    async fn test_send_telegram_alert_posts_chat_id_and_message() {
        let server = MockServer::start_async().await;
        let alert = server.mock(|when, then| {
            when.method(POST)
                .path("/botTOKEN/sendMessage")
                .form_urlencoded_tuple("chat_id", "42")
                .form_urlencoded_tuple_prefix("text", "N8N Monitor Alert\n\nDisk full\n\nTime: ");
            then.status(200);
        });

        send_telegram_alert_via(&server.base_url(), "TOKEN", "42", "Disk full")
            .await
            .expect("alert sent");

        alert.assert_calls(1);
    }

    #[tokio::test]
    async fn test_send_telegram_alert_unreachable_returns_error() {
        let err = send_telegram_alert_via(&unreachable_url(), "TOKEN", "42", "hi")
            .await
            .expect_err("unreachable Telegram must fail");

        assert!(err.to_string().contains("Failed to send Telegram alert"));
    }

    #[tokio::test]
    async fn test_notify_without_telegram_config_sends_nothing() {
        let server = MockServer::start_async().await;
        let any_request = server.mock(|when, then| {
            when.any_request();
            then.status(200);
        });
        let config = monitor_config("http://unused");

        notify(&config, &fast_runtime(&server.base_url()), "ignored").await;

        any_request.assert_calls(0);
    }

    // ------------------------------------------------------------------
    // Restart
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_restart_n8n_rejects_empty_command() {
        let mut config = monitor_config(&unreachable_url());
        config.restart_command.clear();
        let error = restart_n8n(&config)
            .await
            .expect_err("invalid restart command");
        assert!(error.to_string().contains("Empty command"));
    }

    #[tokio::test]
    async fn test_restart_n8n_returns_false_when_command_fails() {
        let mut config = monitor_config(&unreachable_url());
        config.restart_command = "exit 7".to_string();

        assert!(!restart_n8n_with(&config, &fast_runtime("http://unused"))
            .await
            .expect("restart result"));
    }

    #[tokio::test]
    async fn test_restart_n8n_command_failure_alerts_with_stderr() {
        let telegram = MockServer::start_async().await;
        let restarting = alert_mock(&telegram, "Restarting N8N...");
        let failed = alert_mock(&telegram, "Failed to restart N8N: boom");
        let mut config = with_telegram(monitor_config(&unreachable_url()));
        config.restart_command = "echo boom >&2; exit 3".to_string();

        let restarted = restart_n8n_with(&config, &fast_runtime(&telegram.base_url()))
            .await
            .expect("restart result");

        assert!(!restarted);
        restarting.assert_calls(1);
        failed.assert_calls(1);
    }

    #[tokio::test]
    async fn test_restart_n8n_success_when_healthy_after_restart() {
        let n8n = MockServer::start_async().await;
        let health = n8n.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(200);
        });
        let telegram = MockServer::start_async().await;
        let restarting = alert_mock(&telegram, "Restarting N8N...");
        let success = alert_mock(&telegram, "N8N restarted successfully");
        let config = with_telegram(monitor_config(&n8n.base_url()));

        let restarted = restart_n8n_with(&config, &fast_runtime(&telegram.base_url()))
            .await
            .expect("restart result");

        assert!(restarted);
        health.assert_calls(1);
        restarting.assert_calls(1);
        success.assert_calls(1);
    }

    #[tokio::test]
    async fn test_restart_n8n_still_unhealthy_after_restart() {
        let n8n = MockServer::start_async().await;
        n8n.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(502);
        });
        let telegram = MockServer::start_async().await;
        let unhealthy = alert_mock(&telegram, "N8N restarted but still unhealthy");
        let config = with_telegram(monitor_config(&n8n.base_url()));

        let restarted = restart_n8n_with(&config, &fast_runtime(&telegram.base_url()))
            .await
            .expect("restart result");

        assert!(!restarted);
        unhealthy.assert_calls(1);
    }

    #[test]
    fn test_restart_allowed_respects_cooldown() {
        let now = Utc::now();

        assert!(restart_allowed(None, now));
        assert!(!restart_allowed(Some(now - Duration::seconds(60)), now));
        assert!(!restart_allowed(Some(now - Duration::seconds(300)), now));
        assert!(restart_allowed(Some(now - Duration::seconds(301)), now));
    }

    // ------------------------------------------------------------------
    // Monitor loop iteration
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_monitor_tick_healthy_after_failures_alerts_recovery() {
        let n8n = MockServer::start_async().await;
        n8n.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(200);
        });
        let telegram = MockServer::start_async().await;
        let recovered = alert_mock(&telegram, "N8N recovered after 2 failures");
        let config = with_telegram(monitor_config(&n8n.base_url()));
        let mut state = MonitorState {
            consecutive_failures: 2,
            last_restart: None,
        };

        monitor_tick(&config, &mut state, &fast_runtime(&telegram.base_url()))
            .await
            .expect("tick");

        assert_eq!(state.consecutive_failures, 0);
        recovered.assert_calls(1);
    }

    #[tokio::test]
    async fn test_monitor_tick_healthy_without_failures_sends_no_alert() {
        let n8n = MockServer::start_async().await;
        n8n.mock(|when, then| {
            when.method(GET).path("/healthz");
            then.status(200);
        });
        let telegram = MockServer::start_async().await;
        let any_alert = telegram.mock(|when, then| {
            when.any_request();
            then.status(200);
        });
        let config = with_telegram(monitor_config(&n8n.base_url()));
        let mut state = MonitorState::default();

        monitor_tick(&config, &mut state, &fast_runtime(&telegram.base_url()))
            .await
            .expect("tick");

        assert_eq!(state.consecutive_failures, 0);
        any_alert.assert_calls(0);
    }

    #[tokio::test]
    async fn test_monitor_tick_counts_failures_below_max_retries() {
        let tmp = tempdir().expect("tempdir");
        let marker = tmp.path().join("restarted");
        let mut config = monitor_config(&unreachable_url());
        config.restart_command = format!("touch '{}'", marker.display());
        let mut state = MonitorState::default();

        monitor_tick(&config, &mut state, &fast_runtime("http://unused"))
            .await
            .expect("tick");

        assert_eq!(state.consecutive_failures, 1);
        assert!(state.last_restart.is_none());
        assert!(!marker.exists(), "restart must wait for max_retries");
    }

    #[tokio::test]
    async fn test_monitor_tick_skips_restart_during_cooldown() {
        let tmp = tempdir().expect("tempdir");
        let marker = tmp.path().join("restarted");
        let mut config = monitor_config(&unreachable_url());
        config.restart_command = format!("touch '{}'", marker.display());
        let last_restart = Utc::now() - Duration::seconds(10);
        let mut state = MonitorState {
            consecutive_failures: config.max_retries,
            last_restart: Some(last_restart),
        };

        monitor_tick(&config, &mut state, &fast_runtime("http://unused"))
            .await
            .expect("tick");

        assert_eq!(state.consecutive_failures, config.max_retries + 1);
        assert_eq!(state.last_restart, Some(last_restart));
        assert!(!marker.exists(), "restart must not run during cooldown");
    }

    #[tokio::test]
    async fn test_monitor_tick_restart_that_heals_resets_failures() {
        let tmp = tempdir().expect("tempdir");
        let marker = tmp.path().join("restarted");
        let n8n = MockServer::start_async().await;
        let down_marker = marker.clone();
        let down = n8n.mock(|when, then| {
            when.method(GET)
                .path("/healthz")
                .is_true(move |_| !down_marker.exists());
            then.status(503);
        });
        let up_marker = marker.clone();
        let up = n8n.mock(|when, then| {
            when.method(GET)
                .path("/healthz")
                .is_true(move |_| up_marker.exists());
            then.status(200);
        });
        let mut config = monitor_config(&n8n.base_url());
        config.max_retries = 1;
        config.restart_command = format!("touch '{}'", marker.display());
        let mut state = MonitorState::default();

        monitor_tick(&config, &mut state, &fast_runtime("http://unused"))
            .await
            .expect("tick");

        down.assert_calls(1);
        up.assert_calls(1);
        assert_eq!(state.consecutive_failures, 0);
        assert!(state.last_restart.is_some());
    }

    #[tokio::test]
    async fn test_monitor_tick_failed_restart_keeps_failure_count() {
        let mut config = monitor_config(&unreachable_url());
        config.max_retries = 1;
        config.restart_command = "exit 1".to_string();
        let mut state = MonitorState::default();

        monitor_tick(&config, &mut state, &fast_runtime("http://unused"))
            .await
            .expect("tick");

        assert_eq!(state.consecutive_failures, 1);
        assert!(state.last_restart.is_some());
    }

    // ------------------------------------------------------------------
    // N8N API
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_get_workflows_returns_data_with_api_key() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(
            &server,
            json!([{ "id": "1", "name": "Main", "active": true, "nodes": [] }]),
            json!([]),
        );

        let workflows = get_workflows(&backup_config(&server.base_url(), tmp.path()))
            .await
            .expect("workflows");

        assert_eq!(workflows.len(), 1);
        assert_eq!(workflows[0].id, "1");
        assert_eq!(workflows[0].name, "Main");
        assert!(workflows[0].extra.get("nodes").is_some());
    }

    #[tokio::test]
    async fn test_get_workflows_http_error_returns_empty() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/workflows");
            then.status(401);
        });

        let workflows = get_workflows(&backup_config(&server.base_url(), tmp.path()))
            .await
            .expect("workflows");

        assert!(workflows.is_empty());
    }

    #[tokio::test]
    async fn test_get_workflows_unreachable_returns_error() {
        let tmp = tempdir().expect("tempdir");

        let err = get_workflows(&backup_config(&unreachable_url(), tmp.path()))
            .await
            .expect_err("unreachable API must fail");

        assert!(err.to_string().contains("Failed to connect to N8N API"));
    }

    #[tokio::test]
    async fn test_get_workflows_invalid_json_returns_error() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/workflows");
            then.status(200).body("not json");
        });

        let result = get_workflows(&backup_config(&server.base_url(), tmp.path())).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_get_credentials_returns_metadata() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(
            &server,
            json!([]),
            json!([{ "id": "c1", "name": "Slack", "type": "slackApi" }]),
        );

        let credentials = get_credentials(&backup_config(&server.base_url(), tmp.path()))
            .await
            .expect("credentials");

        assert_eq!(credentials.len(), 1);
        assert_eq!(credentials[0]["type"], "slackApi");
    }

    #[tokio::test]
    async fn test_get_credentials_http_error_returns_empty() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/credentials");
            then.status(403);
        });

        let credentials = get_credentials(&backup_config(&server.base_url(), tmp.path()))
            .await
            .expect("credentials");

        assert!(credentials.is_empty());
    }

    #[tokio::test]
    async fn test_get_credentials_unreachable_returns_empty() {
        let tmp = tempdir().expect("tempdir");

        let credentials = get_credentials(&backup_config(&unreachable_url(), tmp.path()))
            .await
            .expect("credentials");

        assert!(credentials.is_empty());
    }

    // ------------------------------------------------------------------
    // Backup files
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_create_backup_archives_workflows_credentials_and_info() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(
            &server,
            json!([{ "id": "1", "name": "WF", "active": true }]),
            json!([{ "id": "c1", "name": "Cred", "type": "api" }]),
        );
        let config = backup_config(&server.base_url(), tmp.path());

        let archive = create_backup(&config).await.expect("backup");

        let file_name = archive.file_name().expect("name").to_string_lossy();
        let backup_name = file_name.strip_suffix(".tar.gz").expect("tar.gz suffix");
        assert!(backup_name.starts_with("n8n_backup_"));
        assert!(!tmp.path().join(backup_name).exists(), "temp dir removed");

        let listing = tar_listing(&archive);
        assert!(listing.contains("workflows.json"));
        assert!(listing.contains("credentials_meta.json"));

        let info: BackupInfo = serde_json::from_str(&tar_read_member(
            &archive,
            &format!("{}/backup_info.json", backup_name),
        ))
        .expect("backup info json");
        assert_eq!(info.workflows_count, 1);
        assert_eq!(info.credentials_count, 1);
        assert_eq!(info.n8n_url, server.base_url());
    }

    #[tokio::test]
    async fn test_create_backup_without_data_writes_only_info() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(&server, json!([]), json!([]));

        let archive = create_backup(&backup_config(&server.base_url(), tmp.path()))
            .await
            .expect("backup");

        let listing = tar_listing(&archive);
        assert!(listing.contains("backup_info.json"));
        assert!(!listing.contains("workflows.json"));
        assert!(!listing.contains("credentials_meta.json"));
    }

    #[tokio::test]
    async fn test_list_backups_missing_dir_returns_empty() {
        let tmp = tempdir().expect("tempdir");
        let config = backup_config("http://unused", &tmp.path().join("missing"));

        assert!(list_backups(&config).await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn test_list_backups_filters_and_sorts_newest_first() {
        let tmp = tempdir().expect("tempdir");
        write_backup_file(tmp.path(), "n8n_backup_a.tar.gz", 10, 5);
        write_backup_file(tmp.path(), "n8n_backup_b.tar.gz", 20, 1);
        write_backup_file(tmp.path(), "n8n_backup_c.tar.gz", 30, 3);
        write_backup_file(tmp.path(), "other.tar.gz", 1, 0);
        write_backup_file(tmp.path(), "n8n_backup_d.zip", 1, 0);

        let backups = list_backups(&backup_config("http://unused", tmp.path()))
            .await
            .expect("list");

        let summary: Vec<(String, u64, i64)> = backups
            .iter()
            .map(|(path, size, age)| {
                let name = path
                    .file_name()
                    .expect("name")
                    .to_string_lossy()
                    .into_owned();
                (name, *size, *age)
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("n8n_backup_b.tar.gz".to_string(), 20, 1),
                ("n8n_backup_c.tar.gz".to_string(), 30, 3),
                ("n8n_backup_a.tar.gz".to_string(), 10, 5),
            ]
        );
    }

    #[tokio::test]
    async fn test_cleanup_backups_removes_by_age_then_by_count() {
        let tmp = tempdir().expect("tempdir");
        let expired = write_backup_file(tmp.path(), "n8n_backup_expired.tar.gz", 1, 40);
        let newest = write_backup_file(tmp.path(), "n8n_backup_new.tar.gz", 1, 1);
        let middle = write_backup_file(tmp.path(), "n8n_backup_mid.tar.gz", 1, 2);
        let oldest_kept = write_backup_file(tmp.path(), "n8n_backup_old.tar.gz", 1, 3);
        let mut config = backup_config("http://unused", tmp.path());
        config.max_backups = 2;

        let removed = cleanup_backups(&config).await.expect("cleanup");

        assert_eq!(removed, (1, 1));
        assert!(!expired.exists());
        assert!(!oldest_kept.exists());
        assert!(newest.exists());
        assert!(middle.exists());
    }

    #[tokio::test]
    async fn test_cleanup_backups_nothing_to_remove() {
        let tmp = tempdir().expect("tempdir");
        let fresh = write_backup_file(tmp.path(), "n8n_backup_fresh.tar.gz", 1, 0);

        let removed = cleanup_backups(&backup_config("http://unused", tmp.path()))
            .await
            .expect("cleanup");

        assert_eq!(removed, (0, 0));
        assert!(fresh.exists());
    }

    #[tokio::test]
    async fn test_cleanup_backups_counts_only_successful_removals() {
        let tmp = tempdir().expect("tempdir");
        // Directories match the backup name pattern but cannot be removed with remove_file.
        let expired_dir = tmp.path().join("n8n_backup_expired.tar.gz");
        std::fs::create_dir(&expired_dir).expect("mkdir");
        set_age_days(&expired_dir, 40);
        let excess_dir = tmp.path().join("n8n_backup_excess.tar.gz");
        std::fs::create_dir(&excess_dir).expect("mkdir");
        let mut config = backup_config("http://unused", tmp.path());
        config.max_backups = 0;

        let removed = cleanup_backups(&config).await.expect("cleanup");

        assert_eq!(removed, (0, 0));
        assert!(expired_dir.exists());
        assert!(excess_dir.exists());
    }

    #[tokio::test]
    async fn test_restore_backup_missing_file_returns_false() {
        let tmp = tempdir().expect("tempdir");
        let config = backup_config("http://unused", tmp.path());

        let restored = restore_backup(&config, &tmp.path().join("absent.tar.gz"))
            .await
            .expect("restore");

        assert!(!restored);
    }

    #[tokio::test]
    async fn test_restore_backup_corrupt_archive_returns_false() {
        let tmp = tempdir().expect("tempdir");
        let corrupt = tmp.path().join("n8n_backup_corrupt.tar.gz");
        std::fs::write(&corrupt, b"definitely not a tarball").expect("write");
        let config = backup_config("http://unused", tmp.path());

        let restored = restore_backup(&config, &corrupt).await.expect("restore");

        assert!(!restored);
        assert!(!tmp.path().join("restore_temp").exists());
    }

    #[tokio::test]
    async fn test_restore_backup_without_backup_dir_returns_false() {
        let tmp = tempdir().expect("tempdir");
        let source = tmp.path().join("source");
        std::fs::create_dir_all(source.join("unrelated")).expect("mkdir");
        std::fs::write(source.join("unrelated/file.txt"), b"data").expect("write");
        let archive = tmp.path().join("foreign.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&source)
            .arg("unrelated")
            .status()
            .expect("tar");
        assert!(status.success());
        let config = backup_config("http://unused", tmp.path());

        let restored = restore_backup(&config, &archive).await.expect("restore");

        assert!(!restored);
        assert!(!tmp.path().join("restore_temp").exists());
    }

    #[tokio::test]
    async fn test_restore_backup_valid_archive_returns_true() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(
            &server,
            json!([{ "id": "1", "name": "WF", "active": true }]),
            json!([]),
        );
        let config = backup_config(&server.base_url(), tmp.path());
        let archive = create_backup(&config).await.expect("backup");

        let restored = restore_backup(&config, &archive).await.expect("restore");

        assert!(restored);
        assert!(!tmp.path().join("restore_temp").exists());
    }

    // ------------------------------------------------------------------
    // CLI dispatch
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_run_backup_action_backup_list_cleanup_and_restore() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(
            &server,
            json!([{ "id": "1", "name": "WF", "active": true }]),
            json!([]),
        );
        let config = backup_config(&server.base_url(), tmp.path());

        run_backup_action(&config, "backup", None)
            .await
            .expect("backup action");
        let backups = list_backups(&config).await.expect("list");
        assert_eq!(backups.len(), 1);
        let archive = backups[0].0.clone();

        run_backup_action(&config, "list", None)
            .await
            .expect("list action");
        run_backup_action(&config, "cleanup", None)
            .await
            .expect("cleanup action");
        assert!(archive.exists(), "fresh backup survives cleanup");
        run_backup_action(&config, "restore", Some(&archive))
            .await
            .expect("restore action");
    }

    #[tokio::test]
    async fn test_run_backup_action_restore_requires_file() {
        let tmp = tempdir().expect("tempdir");
        let config = backup_config("http://unused", tmp.path());

        let err = run_backup_action(&config, "restore", None)
            .await
            .expect_err("restore without file must fail");

        assert!(err.to_string().contains("Please specify backup file"));
    }

    #[tokio::test]
    async fn test_run_backup_cli_rejects_unknown_action() {
        let err = run_backup_cli("explode", None)
            .await
            .expect_err("unknown action must fail");

        assert!(err.to_string().contains("Unknown action: explode"));
    }

    #[tokio::test]
    async fn test_n8n_api_requests_without_api_key_omit_header() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        let workflows = server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/workflows")
                .header_missing("X-N8N-API-KEY");
            then.status(200).json_body(json!({ "data": [] }));
        });
        let credentials = server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/credentials")
                .header_missing("X-N8N-API-KEY");
            then.status(200).json_body(json!({ "data": [] }));
        });
        let mut config = backup_config(&server.base_url(), tmp.path());
        config.api_key = None;

        assert!(get_workflows(&config).await.expect("workflows").is_empty());
        assert!(get_credentials(&config)
            .await
            .expect("credentials")
            .is_empty());

        workflows.assert_calls(1);
        credentials.assert_calls(1);
    }

    #[tokio::test]
    async fn test_list_backups_empty_dir_returns_empty() {
        let tmp = tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("notes.txt"), b"x").expect("write");

        let backups = list_backups(&backup_config("http://unused", tmp.path()))
            .await
            .expect("list");

        assert!(backups.is_empty());
    }

    #[tokio::test]
    async fn test_restore_backup_without_workflows_file_returns_true() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(&server, json!([]), json!([]));
        let config = backup_config(&server.base_url(), tmp.path());
        let archive = create_backup(&config).await.expect("backup");
        assert!(!tar_listing(&archive).contains("workflows.json"));

        let restored = restore_backup(&config, &archive).await.expect("restore");

        assert!(restored);
        assert!(!tmp.path().join("restore_temp").exists());
    }

    #[tokio::test]
    async fn test_cleanup_and_restore_with_captured_logs_and_workflows() {
        let _logs = crate::test_support::LogCapture::start();
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");
        mock_n8n_api(
            &server,
            json!([{ "id": "w1", "name": "Flow", "active": true }]),
            json!([]),
        );
        let mut config = backup_config(&server.base_url(), tmp.path());
        config.retention_days = 1;
        config.max_backups = 1;

        let archive = create_backup(&config).await.expect("backup");
        assert!(restore_backup(&config, &archive).await.expect("restore"));

        std::fs::write(tmp.path().join("n8n_backup_old.tar.gz"), b"x").expect("write");
        let old = tmp.path().join("n8n_backup_old.tar.gz");
        let _ = old;
        let list = list_backups(&config).await.expect("list");
        assert!(!list.is_empty());
        let (_, removed_by_count) = cleanup_backups(&config).await.expect("cleanup");
        assert_eq!(removed_by_count, 1);
    }
}
