//! N8N Backup CLI.
//!
//! Usage:
//!   cargo run --bin n8n_backup -- backup
//!   cargo run --bin n8n_backup -- list
//!   cargo run --bin n8n_backup -- cleanup
//!   cargo run --bin n8n_backup -- restore --file /path/to/backup.tar.gz

use anyhow::Result;
use clap::{Parser, Subcommand};
use dotenvy::dotenv;
use std::path::PathBuf;
use telegram_reader::n8n::N8NBackup;

#[derive(Parser, Debug)]
#[command(name = "n8n_backup")]
#[command(about = "N8N Configuration Backup Manager")]
struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand, Debug)]
enum Action {
    /// Create a new backup
    Backup,
    /// Restore from a backup file
    Restore {
        /// Path to backup file
        #[arg(long)]
        file: PathBuf,
    },
    /// List all available backups
    List,
    /// Remove old backups based on retention policy
    Cleanup,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let args = Args::parse();
    let backup = N8NBackup::from_env()?;
    run_action(&backup, args.action).await
}

async fn run_action(backup: &N8NBackup, action: Action) -> Result<()> {
    match action {
        Action::Backup => {
            let archive = backup.create_backup().await?;
            println!("✅ Backup created: {}", archive.display());
        }
        Action::Restore { file } => {
            backup.restore_backup(&file).await?;
        }
        Action::List => {
            let backups = backup.list_backups().await?;
            if backups.is_empty() {
                println!("📦 No backups found");
            } else {
                println!("📦 Available backups ({}):", backups.len());
                for entry in backups {
                    println!("  {}", entry);
                }
            }
        }
        Action::Cleanup => {
            backup.cleanup_old_backups().await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;
    use telegram_reader::n8n::backup::BackupConfig;
    use tempfile::TempDir;

    #[test]
    fn test_args_parse_all_actions() {
        assert!(matches!(
            Args::try_parse_from(["n8n_backup", "backup"])
                .unwrap()
                .action,
            Action::Backup
        ));
        assert!(matches!(
            Args::try_parse_from(["n8n_backup", "list"]).unwrap().action,
            Action::List
        ));
        assert!(matches!(
            Args::try_parse_from(["n8n_backup", "cleanup"])
                .unwrap()
                .action,
            Action::Cleanup
        ));
        assert!(matches!(
            Args::try_parse_from(["n8n_backup", "restore", "--file", "/tmp/b.tar.gz"])
                .unwrap()
                .action,
            Action::Restore { .. }
        ));
    }

    #[tokio::test]
    async fn test_run_action_list_backup_cleanup_and_restore_error() {
        let dir = TempDir::new().unwrap();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/workflows");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"data":[]}"#);
        });
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/credentials");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"data":[]}"#);
        });

        let backup = N8NBackup::new(BackupConfig {
            n8n_url: server.base_url(),
            api_key: Some("test-key".to_string()),
            backup_dir: dir.path().to_path_buf(),
            retention_days: 7,
            max_backups: 5,
        })
        .unwrap();

        run_action(&backup, Action::List).await.unwrap();
        run_action(&backup, Action::Backup).await.unwrap();
        run_action(&backup, Action::List).await.unwrap();
        run_action(&backup, Action::Cleanup).await.unwrap();
        assert!(run_action(
            &backup,
            Action::Restore {
                file: dir.path().join("missing.tar.gz")
            }
        )
        .await
        .is_err());
    }
}
