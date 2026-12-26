//! N8N Configuration Backup
//!
//! Automatic backup for N8N configuration.

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::env;
use std::path::{Path, PathBuf};
use tokio::fs;
use tracing::{info, warn};

use crate::{Error, Result};

/// Backup configuration.
#[derive(Debug, Clone)]
pub struct BackupConfig {
    pub n8n_url: String,
    pub api_key: Option<String>,
    pub backup_dir: PathBuf,
    pub retention_days: u32,
    pub max_backups: u32,
}

impl BackupConfig {
    /// Load configuration from environment variables.
    pub fn from_env() -> Result<Self> {
        let n8n_url = env::var("N8N_URL")
            .map_err(|_| Error::InvalidArgument("N8N_URL not set".to_string()))?;

        let backup_dir = env::var("BACKUP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/srv/backups/n8n"));

        Ok(Self {
            n8n_url,
            api_key: env::var("N8N_API_KEY").ok(),
            backup_dir,
            retention_days: env::var("RETENTION_DAYS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30),
            max_backups: env::var("MAX_BACKUPS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(10),
        })
    }
}

/// Workflow data from N8N API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub id: String,
    pub name: String,
    pub active: bool,
    #[serde(flatten)]
    pub extra: serde_json::Value,
}

/// Credentials metadata from N8N API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialMeta {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub cred_type: String,
    #[serde(flatten)]
    pub extra: serde_json::Value,
}

/// API response wrapper.
#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    data: Vec<T>,
}

/// Backup info metadata.
#[derive(Debug, Serialize, Deserialize)]
pub struct BackupInfo {
    pub timestamp: String,
    pub datetime: String,
    pub n8n_url: String,
    pub workflows_count: usize,
    pub credentials_count: usize,
}

/// N8N backup manager.
pub struct N8NBackup {
    config: BackupConfig,
    http: Client,
}

impl N8NBackup {
    /// Create new backup manager.
    pub fn new(config: BackupConfig) -> Result<Self> {
        let http = Client::builder()
            .user_agent("n8n_backup/0.1.0")
            .danger_accept_invalid_certs(super::accept_invalid_certs())
            .build()
            .map_err(|e| Error::InvalidArgument(format!("HTTP client error: {}", e)))?;

        Ok(Self { config, http })
    }

    /// Create from environment.
    pub fn from_env() -> Result<Self> {
        let config = BackupConfig::from_env()?;
        Self::new(config)
    }

    /// Get headers for API requests.
    fn get_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(ref api_key) = self.config.api_key {
            headers.insert("X-N8N-API-KEY", api_key.parse().expect("Invalid API key"));
        }
        headers
    }

    /// Get all workflows from N8N API.
    pub async fn get_workflows(&self) -> Result<Vec<Workflow>> {
        let url = format!("{}/api/v1/workflows", self.config.n8n_url);

        let response = self
            .http
            .get(&url)
            .headers(self.get_headers())
            .send()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to get workflows: {}", e)))?;

        if !response.status().is_success() {
            warn!(status = %response.status(), "Failed to get workflows");
            return Ok(vec![]);
        }

        let api_response: ApiResponse<Workflow> = response
            .json()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to parse workflows: {}", e)))?;

        info!(count = api_response.data.len(), "✅ Retrieved workflows");
        Ok(api_response.data)
    }

    /// Get all credentials from N8N API (metadata only).
    pub async fn get_credentials(&self) -> Result<Vec<CredentialMeta>> {
        let url = format!("{}/api/v1/credentials", self.config.n8n_url);

        let response = self.http.get(&url).headers(self.get_headers()).send().await;

        match response {
            Ok(resp) if resp.status().is_success() => {
                let api_response: ApiResponse<CredentialMeta> = resp.json().await.map_err(|e| {
                    Error::InvalidArgument(format!("Failed to parse credentials: {}", e))
                })?;

                info!(
                    count = api_response.data.len(),
                    "✅ Retrieved credentials metadata"
                );
                Ok(api_response.data)
            }
            Ok(resp) => {
                warn!(status = %resp.status(), "⚠️ Could not get credentials");
                Ok(vec![])
            }
            Err(e) => {
                warn!(error = %e, "⚠️ Could not get credentials");
                Ok(vec![])
            }
        }
    }

    /// Create a backup of N8N configuration.
    pub async fn create_backup(&self) -> Result<PathBuf> {
        let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
        let backup_name = format!("n8n_backup_{}", timestamp);
        let backup_path = self.config.backup_dir.join(&backup_name);

        // Create backup directory
        fs::create_dir_all(&backup_path).await?;

        info!(name = %backup_name, "🔄 Creating backup");

        // 1. Backup workflows
        let workflows = self.get_workflows().await?;
        if !workflows.is_empty() {
            let workflows_file = backup_path.join("workflows.json");
            let content = serde_json::to_string_pretty(&workflows)?;
            fs::write(&workflows_file, content).await?;
            info!(count = workflows.len(), "✅ Saved workflows");
        }

        // 2. Backup credentials metadata
        let credentials = self.get_credentials().await?;
        if !credentials.is_empty() {
            let creds_file = backup_path.join("credentials_meta.json");
            let content = serde_json::to_string_pretty(&credentials)?;
            fs::write(&creds_file, content).await?;
            info!(count = credentials.len(), "✅ Saved credentials metadata");
        }

        // 3. Create backup info file
        let backup_info = BackupInfo {
            timestamp: timestamp.clone(),
            datetime: Utc::now().to_rfc3339(),
            n8n_url: self.config.n8n_url.clone(),
            workflows_count: workflows.len(),
            credentials_count: credentials.len(),
        };
        let info_file = backup_path.join("backup_info.json");
        let content = serde_json::to_string_pretty(&backup_info)?;
        fs::write(&info_file, content).await?;

        // 4. Create tar.gz archive
        let archive_path = self
            .config
            .backup_dir
            .join(format!("{}.tar.gz", backup_name));
        self.create_tar_gz(&backup_path, &archive_path).await?;

        info!(path = %archive_path.display(), "✅ Created archive");

        // 5. Cleanup temporary directory
        fs::remove_dir_all(&backup_path).await?;

        Ok(archive_path)
    }

    /// Create tar.gz archive.
    async fn create_tar_gz(&self, source: &Path, dest: &Path) -> Result<()> {
        use std::process::Command;

        let status = Command::new("tar")
            .arg("-czf")
            .arg(dest)
            .arg("-C")
            .arg(source.parent().unwrap_or(Path::new(".")))
            .arg(source.file_name().unwrap())
            .status()
            .map_err(|e| Error::InvalidArgument(format!("Failed to create archive: {}", e)))?;

        if !status.success() {
            return Err(Error::InvalidArgument(
                "Failed to create tar archive".to_string(),
            ));
        }

        Ok(())
    }

    /// Remove old backups based on retention policy.
    pub async fn cleanup_old_backups(&self) -> Result<()> {
        let mut entries = fs::read_dir(&self.config.backup_dir).await?;
        let mut backups: Vec<(PathBuf, DateTime<Utc>)> = Vec::new();

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "gz")
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("n8n_backup_"))
            {
                let metadata = fs::metadata(&path).await?;
                let modified: DateTime<Utc> = metadata.modified()?.into();
                backups.push((path, modified));
            }
        }

        backups.sort_by_key(|(_, mtime)| *mtime);

        let now = Utc::now();
        let mut removed_by_age = 0;
        let mut removed_by_count = 0;

        // Remove by age
        for (path, mtime) in &backups {
            let age_days = (now - *mtime).num_days();
            if age_days > self.config.retention_days as i64 {
                fs::remove_file(path).await?;
                info!(
                    file = %path.display(),
                    age_days = age_days,
                    "🗑️ Removed old backup"
                );
                removed_by_age += 1;
            }
        }

        // Refresh list after age removal
        backups.retain(|(path, _)| path.exists());

        // Remove by count
        while backups.len() > self.config.max_backups as usize {
            if let Some((oldest, _)) = backups.first() {
                fs::remove_file(oldest).await?;
                info!(file = %oldest.display(), "🗑️ Removed excess backup");
                removed_by_count += 1;
                backups.remove(0);
            }
        }

        if removed_by_age > 0 || removed_by_count > 0 {
            info!(
                by_age = removed_by_age,
                by_count = removed_by_count,
                "✅ Cleanup completed"
            );
        } else {
            info!("✅ No backups to remove");
        }

        Ok(())
    }

    /// List all available backups.
    pub async fn list_backups(&self) -> Result<Vec<BackupEntry>> {
        let mut entries = fs::read_dir(&self.config.backup_dir).await?;
        let mut backups: Vec<BackupEntry> = Vec::new();

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "gz")
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("n8n_backup_"))
            {
                let metadata = fs::metadata(&path).await?;
                let modified: DateTime<Utc> = metadata.modified()?.into();
                let size_mb = metadata.len() as f64 / (1024.0 * 1024.0);
                let age_days = (Utc::now() - modified).num_days();

                backups.push(BackupEntry {
                    path,
                    modified,
                    size_mb,
                    age_days,
                });
            }
        }

        backups.sort_by_key(|b| std::cmp::Reverse(b.modified));
        Ok(backups)
    }

    /// Restore N8N configuration from backup.
    pub async fn restore_backup(&self, backup_file: &Path) -> Result<()> {
        if !backup_file.exists() {
            return Err(Error::InvalidArgument(format!(
                "Backup file not found: {}",
                backup_file.display()
            )));
        }

        info!(file = %backup_file.display(), "🔄 Restoring from backup");

        let temp_dir = self.config.backup_dir.join("restore_temp");
        fs::create_dir_all(&temp_dir).await?;

        // Remove the temporary directory on every path, also after an error.
        let result = extract_and_inspect(backup_file, &temp_dir).await;
        fs::remove_dir_all(&temp_dir).await.ok();
        result
    }
}

/// Extract the archive into `temp_dir` and report the workflows it contains.
async fn extract_and_inspect(backup_file: &Path, temp_dir: &Path) -> Result<()> {
    // Extract archive
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(backup_file)
        .arg("-C")
        .arg(temp_dir)
        .status()
        .map_err(|e| Error::InvalidArgument(format!("Failed to extract archive: {}", e)))?;

    if !status.success() {
        return Err(Error::InvalidArgument(
            "Failed to extract tar archive".to_string(),
        ));
    }

    // Find extracted directory
    let mut entries = fs::read_dir(temp_dir).await?;
    let mut backup_data_dir = None;

    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.is_dir()
            && path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("n8n_backup_"))
        {
            backup_data_dir = Some(path);
            break;
        }
    }

    let backup_data_dir = backup_data_dir
        .ok_or_else(|| Error::InvalidArgument("No backup data found in archive".to_string()))?;

    // Check workflows file
    let workflows_file = backup_data_dir.join("workflows.json");
    if workflows_file.exists() {
        let content = fs::read_to_string(&workflows_file).await?;
        let workflows: Vec<Workflow> = serde_json::from_str(&content)?;
        info!(count = workflows.len(), "🔄 Found workflows in backup");
        warn!("⚠️ Workflow restoration via API not yet implemented");
        info!(file = %workflows_file.display(), "ℹ️ You can manually import workflows from this file");
    }

    info!("✅ Backup extracted successfully");
    Ok(())
}

/// Backup entry for listing.
#[derive(Debug)]
pub struct BackupEntry {
    pub path: PathBuf,
    pub modified: DateTime<Utc>,
    pub size_mb: f64,
    pub age_days: i64,
}

impl std::fmt::Display for BackupEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "• {} ({:.2} MB, {} days old)",
            self.path.file_name().unwrap_or_default().to_string_lossy(),
            self.size_mb,
            self.age_days
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::n8n::monitor::tests::ENV_LOCK;
    use crate::test_support::unreachable_url;
    use httpmock::prelude::*;
    use serde_json::json;
    use std::time::{Duration, SystemTime};
    use tempfile::tempdir;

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
    fn backup_config_from_env_requires_n8n_url() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _unset = EnvGuard::unset("N8N_URL");
        let err = BackupConfig::from_env().unwrap_err();
        assert!(err.to_string().contains("N8N_URL not set"));
    }

    #[test]
    fn backup_config_from_env_parses_values_and_defaults() {
        let _lock = ENV_LOCK.lock().unwrap();
        let tmp = tempdir().expect("tempdir");
        let tmp_path = tmp.path().to_string_lossy().to_string();

        let _guards = [
            EnvGuard::set("N8N_URL", "http://localhost:5678"),
            EnvGuard::set("BACKUP_DIR", &tmp_path),
            EnvGuard::set("N8N_API_KEY", "k"),
            EnvGuard::set("RETENTION_DAYS", "7"),
            EnvGuard::set("MAX_BACKUPS", "3"),
        ];

        let cfg = BackupConfig::from_env().unwrap();
        assert_eq!(cfg.n8n_url, "http://localhost:5678");
        assert_eq!(cfg.api_key.as_deref(), Some("k"));
        assert_eq!(cfg.backup_dir, PathBuf::from(tmp_path));
        assert_eq!(cfg.retention_days, 7);
        assert_eq!(cfg.max_backups, 3);
    }

    fn backup_for(server: &MockServer, backup_dir: &Path) -> N8NBackup {
        let cfg = BackupConfig {
            n8n_url: server.base_url(),
            api_key: Some("k".to_string()),
            backup_dir: backup_dir.to_path_buf(),
            retention_days: 365,
            max_backups: 10,
        };
        N8NBackup::new(cfg).expect("backup")
    }

    #[test]
    fn get_headers_includes_api_key_when_present() {
        let tmp = tempdir().expect("tempdir");
        let server = MockServer::start();
        let backup = backup_for(&server, tmp.path());

        let headers = backup.get_headers();
        assert_eq!(headers.get("X-N8N-API-KEY").unwrap(), "k");
    }

    #[test]
    fn get_headers_is_empty_without_api_key() {
        let tmp = tempdir().expect("tempdir");
        let cfg = BackupConfig {
            n8n_url: "http://localhost".to_string(),
            api_key: None,
            backup_dir: tmp.path().to_path_buf(),
            retention_days: 30,
            max_backups: 10,
        };
        let backup = N8NBackup::new(cfg).expect("backup");

        let headers = backup.get_headers();
        assert!(headers.get("X-N8N-API-KEY").is_none());
    }

    #[tokio::test]
    async fn get_workflows_parses_data_and_extra_fields() {
        let server = MockServer::start_async().await;

        let workflows_mock = server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/workflows")
                .header("X-N8N-API-KEY", "k");
            then.status(200).json_body(json!({
                "data": [
                    {
                        "id": "1",
                        "name": "Main",
                        "active": true,
                        "extra_field": "x"
                    }
                ]
            }));
        });

        let tmp = tempdir().expect("tempdir");
        let backup = backup_for(&server, tmp.path());

        let workflows = backup.get_workflows().await.unwrap();
        assert_eq!(workflows.len(), 1);
        assert_eq!(workflows[0].id, "1");
        assert_eq!(workflows[0].name, "Main");
        assert!(workflows[0].active);
        assert_eq!(
            workflows[0]
                .extra
                .get("extra_field")
                .and_then(|v| v.as_str()),
            Some("x")
        );

        workflows_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn get_workflows_returns_empty_vec_on_http_error() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/workflows");
            then.status(500);
        });

        let tmp = tempdir().expect("tempdir");
        let backup = backup_for(&server, tmp.path());

        let workflows = backup.get_workflows().await.unwrap();
        assert!(workflows.is_empty());
    }

    #[tokio::test]
    async fn get_credentials_returns_empty_vec_on_error_status() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/credentials");
            then.status(403);
        });

        let tmp = tempdir().expect("tempdir");
        let backup = backup_for(&server, tmp.path());

        let creds = backup.get_credentials().await.unwrap();
        assert!(creds.is_empty());
    }

    #[tokio::test]
    async fn create_backup_writes_archive_and_cleans_up_temp_dir() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/workflows")
                .header("X-N8N-API-KEY", "k");
            then.status(200).json_body(json!({
                "data": [
                    { "id": "1", "name": "WF", "active": true }
                ]
            }));
        });

        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/credentials")
                .header("X-N8N-API-KEY", "k");
            then.status(200).json_body(json!({
                "data": [
                    { "id": "c1", "name": "Cred", "type": "some" }
                ]
            }));
        });

        let tmp = tempdir().expect("tempdir");
        let backup = backup_for(&server, tmp.path());

        let archive_path = backup.create_backup().await.unwrap();
        assert!(archive_path.exists());

        let filename = archive_path
            .file_name()
            .expect("filename")
            .to_string_lossy();
        assert!(filename.starts_with("n8n_backup_"));
        assert!(filename.ends_with(".tar.gz"));

        let backup_name = filename.strip_suffix(".tar.gz").expect("suffix");
        assert!(!tmp.path().join(backup_name).exists());

        let output = std::process::Command::new("tar")
            .arg("-tzf")
            .arg(&archive_path)
            .output()
            .expect("tar list");
        assert!(output.status.success());
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(listing.contains("workflows.json"));
        assert!(listing.contains("credentials_meta.json"));
        assert!(listing.contains("backup_info.json"));
    }

    #[tokio::test]
    async fn restore_backup_extracts_and_cleans_up_restore_dir() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(GET).path("/api/v1/workflows");
            then.status(200).json_body(json!({
                "data": [
                    { "id": "1", "name": "WF", "active": true }
                ]
            }));
        });

        server.mock(|when, then| {
            when.method(GET).path("/api/v1/credentials");
            then.status(200).json_body(json!({ "data": [] }));
        });

        let tmp = tempdir().expect("tempdir");
        let cfg = BackupConfig {
            n8n_url: server.base_url(),
            api_key: None,
            backup_dir: tmp.path().to_path_buf(),
            retention_days: 365,
            max_backups: 10,
        };
        let backup = N8NBackup::new(cfg).expect("backup");

        let archive_path = backup.create_backup().await.unwrap();
        backup.restore_backup(&archive_path).await.unwrap();

        assert!(!tmp.path().join("restore_temp").exists());
    }

    #[tokio::test]
    async fn cleanup_old_backups_respects_max_backups_and_ignores_unrelated_files() {
        let server = MockServer::start_async().await;
        let tmp = tempdir().expect("tempdir");

        let cfg = BackupConfig {
            n8n_url: server.base_url(),
            api_key: None,
            backup_dir: tmp.path().to_path_buf(),
            retention_days: 365,
            max_backups: 2,
        };
        let backup = N8NBackup::new(cfg).expect("backup");

        for name in [
            "n8n_backup_20250101_000000.tar.gz",
            "n8n_backup_20250102_000000.tar.gz",
            "n8n_backup_20250103_000000.tar.gz",
        ] {
            tokio::fs::write(tmp.path().join(name), b"x")
                .await
                .expect("write dummy");
        }
        tokio::fs::write(tmp.path().join("unrelated.gz"), b"y")
            .await
            .expect("write unrelated");

        backup.cleanup_old_backups().await.unwrap();

        let mut kept = 0;
        let mut entries = tokio::fs::read_dir(tmp.path()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let path = entry.path();
            if path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("n8n_backup_"))
                && path.extension().is_some_and(|e| e == "gz")
            {
                kept += 1;
            }
        }

        assert_eq!(kept, 2);
        assert!(tmp.path().join("unrelated.gz").exists());
    }

    fn offline_backup(backup_dir: &Path, retention_days: u32, max_backups: u32) -> N8NBackup {
        N8NBackup::new(BackupConfig {
            n8n_url: unreachable_url(),
            api_key: None,
            backup_dir: backup_dir.to_path_buf(),
            retention_days,
            max_backups,
        })
        .expect("backup")
    }

    fn write_aged_file(dir: &Path, name: &str, size: usize, age_days: u64) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; size]).expect("write");
        let mtime = SystemTime::now() - Duration::from_secs(age_days * 24 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open")
            .set_modified(mtime)
            .expect("set mtime");
        path
    }

    fn tar_dir(archive: &Path, parent: &Path, member: &str) {
        let status = std::process::Command::new("tar")
            .arg("-czf")
            .arg(archive)
            .arg("-C")
            .arg(parent)
            .arg(member)
            .status()
            .expect("tar");
        assert!(status.success());
    }

    #[test]
    fn test_n8n_backup_from_env_uses_defaults() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guards = [
            EnvGuard::set("N8N_URL", "http://n8n.local:5678"),
            EnvGuard::unset("N8N_API_KEY"),
            EnvGuard::unset("BACKUP_DIR"),
            EnvGuard::unset("RETENTION_DAYS"),
            EnvGuard::unset("MAX_BACKUPS"),
        ];

        let backup = N8NBackup::from_env().expect("backup");

        assert_eq!(backup.config.n8n_url, "http://n8n.local:5678");
        assert!(backup.config.api_key.is_none());
        assert_eq!(backup.config.backup_dir, PathBuf::from("/srv/backups/n8n"));
        assert_eq!(backup.config.retention_days, 30);
        assert_eq!(backup.config.max_backups, 10);
    }

    #[test]
    fn test_n8n_backup_from_env_requires_n8n_url() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _unset = EnvGuard::unset("N8N_URL");

        assert!(N8NBackup::from_env().is_err());
    }

    #[tokio::test]
    async fn test_get_workflows_unreachable_returns_error() {
        let tmp = tempdir().expect("tempdir");

        let err = offline_backup(tmp.path(), 30, 10)
            .get_workflows()
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to get workflows"));
    }

    #[tokio::test]
    async fn test_get_workflows_invalid_json_returns_error() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/workflows");
            then.status(200).body("<html>login</html>");
        });
        let tmp = tempdir().expect("tempdir");

        let err = backup_for(&server, tmp.path())
            .get_workflows()
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to parse workflows"));
    }

    #[tokio::test]
    async fn test_get_credentials_parses_metadata() {
        let server = MockServer::start_async().await;
        let creds_mock = server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/credentials")
                .header("X-N8N-API-KEY", "k");
            then.status(200).json_body(json!({
                "data": [{ "id": "c1", "name": "Slack", "type": "slackApi", "createdAt": "2025" }]
            }));
        });
        let tmp = tempdir().expect("tempdir");

        let creds = backup_for(&server, tmp.path())
            .get_credentials()
            .await
            .unwrap();

        creds_mock.assert_calls(1);
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].id, "c1");
        assert_eq!(creds[0].name, "Slack");
        assert_eq!(creds[0].cred_type, "slackApi");
        assert_eq!(creds[0].extra["createdAt"], "2025");
    }

    #[tokio::test]
    async fn test_get_credentials_invalid_json_returns_error() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/credentials");
            then.status(200).json_body(json!({ "data": [{ "id": 1 }] }));
        });
        let tmp = tempdir().expect("tempdir");

        let err = backup_for(&server, tmp.path())
            .get_credentials()
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to parse credentials"));
    }

    #[tokio::test]
    async fn test_get_credentials_unreachable_returns_empty() {
        let tmp = tempdir().expect("tempdir");

        let creds = offline_backup(tmp.path(), 30, 10)
            .get_credentials()
            .await
            .unwrap();

        assert!(creds.is_empty());
    }

    #[tokio::test]
    async fn test_create_backup_without_data_archives_only_info() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/workflows");
            then.status(200).json_body(json!({ "data": [] }));
        });
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/credentials");
            then.status(404);
        });
        let tmp = tempdir().expect("tempdir");

        let archive = backup_for(&server, tmp.path())
            .create_backup()
            .await
            .unwrap();

        let output = std::process::Command::new("tar")
            .arg("-tzf")
            .arg(&archive)
            .output()
            .expect("tar list");
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(listing.contains("backup_info.json"));
        assert!(!listing.contains("workflows.json"));
        assert!(!listing.contains("credentials_meta.json"));
    }

    #[tokio::test]
    async fn test_create_tar_gz_missing_source_returns_error() {
        let tmp = tempdir().expect("tempdir");
        let backup = offline_backup(tmp.path(), 30, 10);

        let err = backup
            .create_tar_gz(&tmp.path().join("missing"), &tmp.path().join("out.tar.gz"))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to create tar archive"));
    }

    #[tokio::test]
    async fn test_cleanup_old_backups_removes_expired_by_age() {
        let tmp = tempdir().expect("tempdir");
        let expired = write_aged_file(tmp.path(), "n8n_backup_old.tar.gz", 1, 10);
        let fresh = write_aged_file(tmp.path(), "n8n_backup_new.tar.gz", 1, 1);

        offline_backup(tmp.path(), 7, 10)
            .cleanup_old_backups()
            .await
            .unwrap();

        assert!(!expired.exists());
        assert!(fresh.exists());
    }

    #[tokio::test]
    async fn test_cleanup_old_backups_keeps_everything_within_policy() {
        let tmp = tempdir().expect("tempdir");
        let first = write_aged_file(tmp.path(), "n8n_backup_1.tar.gz", 1, 1);
        let second = write_aged_file(tmp.path(), "n8n_backup_2.tar.gz", 1, 2);

        offline_backup(tmp.path(), 7, 10)
            .cleanup_old_backups()
            .await
            .unwrap();

        assert!(first.exists());
        assert!(second.exists());
    }

    #[tokio::test]
    async fn test_list_backups_filters_and_sorts_newest_first() {
        let tmp = tempdir().expect("tempdir");
        write_aged_file(tmp.path(), "n8n_backup_old.tar.gz", 1024 * 1024, 4);
        write_aged_file(tmp.path(), "n8n_backup_new.tar.gz", 512 * 1024, 1);
        write_aged_file(tmp.path(), "notes.tar.gz", 1, 0);
        write_aged_file(tmp.path(), "n8n_backup_x.zip", 1, 0);

        let backups = offline_backup(tmp.path(), 30, 10)
            .list_backups()
            .await
            .unwrap();

        let names: Vec<String> = backups
            .iter()
            .map(|b| b.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["n8n_backup_new.tar.gz", "n8n_backup_old.tar.gz"]);
        assert!((backups[0].size_mb - 0.5).abs() < 1e-9);
        assert_eq!(backups[0].age_days, 1);
        assert!((backups[1].size_mb - 1.0).abs() < 1e-9);
        assert_eq!(backups[1].age_days, 4);
    }

    #[test]
    fn test_backup_entry_display_shows_name_size_and_age() {
        let entry = BackupEntry {
            path: PathBuf::from("/backups/n8n_backup_20250101_000000.tar.gz"),
            modified: Utc::now(),
            size_mb: 1.5,
            age_days: 3,
        };

        assert_eq!(
            entry.to_string(),
            "• n8n_backup_20250101_000000.tar.gz (1.50 MB, 3 days old)"
        );
    }

    #[tokio::test]
    async fn test_restore_backup_missing_file_returns_error() {
        let tmp = tempdir().expect("tempdir");

        let err = offline_backup(tmp.path(), 30, 10)
            .restore_backup(&tmp.path().join("absent.tar.gz"))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Backup file not found"));
    }

    #[tokio::test]
    async fn test_restore_backup_corrupt_archive_returns_error_and_cleans_up() {
        let tmp = tempdir().expect("tempdir");
        let corrupt = tmp.path().join("n8n_backup_bad.tar.gz");
        std::fs::write(&corrupt, b"not a tarball").expect("write");

        let err = offline_backup(tmp.path(), 30, 10)
            .restore_backup(&corrupt)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to extract tar archive"));
        assert!(!tmp.path().join("restore_temp").exists());
    }

    #[tokio::test]
    async fn test_restore_backup_without_backup_dir_returns_error() {
        let tmp = tempdir().expect("tempdir");
        let source = tmp.path().join("source");
        std::fs::create_dir_all(source.join("unrelated")).expect("mkdir");
        let archive = tmp.path().join("foreign.tar.gz");
        tar_dir(&archive, &source, "unrelated");

        let err = offline_backup(tmp.path(), 30, 10)
            .restore_backup(&archive)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("No backup data found in archive"));
        assert!(
            !tmp.path().join("restore_temp").exists(),
            "restore_temp must be removed after a failed restore"
        );
    }

    #[tokio::test]
    async fn test_restore_backup_without_workflows_file_succeeds() {
        let tmp = tempdir().expect("tempdir");
        let source = tmp.path().join("source");
        let backup_dir = source.join("n8n_backup_20250101_000000");
        std::fs::create_dir_all(&backup_dir).expect("mkdir");
        std::fs::write(backup_dir.join("backup_info.json"), b"{}").expect("write");
        let archive = tmp.path().join("n8n_backup_20250101_000000.tar.gz");
        tar_dir(&archive, &source, "n8n_backup_20250101_000000");

        offline_backup(tmp.path(), 30, 10)
            .restore_backup(&archive)
            .await
            .unwrap();

        assert!(!tmp.path().join("restore_temp").exists());
    }

    #[tokio::test]
    async fn test_logging_paths_and_env_guard_restore_original() {
        let _logs = crate::test_support::LogCapture::start();
        if crate::test_support::isolated(&[("N8N_TEST_BACKUP_GUARD", Some("before"))]) {
            {
                let _guard = EnvGuard::set("N8N_TEST_BACKUP_GUARD", "after");
                assert_eq!(
                    std::env::var("N8N_TEST_BACKUP_GUARD").as_deref(),
                    Ok("after")
                );
            }
            assert_eq!(
                std::env::var("N8N_TEST_BACKUP_GUARD").as_deref(),
                Ok("before")
            );
        }

        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/credentials");
            then.status(200)
                .json_body(json!({ "data": [{ "id": "c1", "name": "Cred", "type": "http" }] }));
        });
        let tmp = tempdir().expect("tempdir");
        let manager = backup_for(&server, tmp.path());
        assert_eq!(manager.get_credentials().await.unwrap().len(), 1);

        let expired = write_aged_file(tmp.path(), "n8n_backup_old.tar.gz", 1, 40);
        let newest = write_aged_file(tmp.path(), "n8n_backup_newest.tar.gz", 1, 1);
        let excess = write_aged_file(tmp.path(), "n8n_backup_middle.tar.gz", 1, 5);
        let policy = N8NBackup::new(BackupConfig {
            n8n_url: server.base_url(),
            api_key: None,
            backup_dir: tmp.path().to_path_buf(),
            retention_days: 30,
            max_backups: 1,
        })
        .unwrap();
        policy.cleanup_old_backups().await.unwrap();
        assert!(!expired.exists());
        assert!(!excess.exists());
        assert!(newest.exists());
    }
}
