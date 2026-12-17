//! N8N monitoring and backup utilities.
//!
//! Provides:
//! - Service health monitoring with auto-restart
//! - Configuration backup and restore

pub mod backup;
pub mod monitor;

pub use backup::N8NBackup;
pub use monitor::N8NMonitor;

fn http_client(builder: reqwest::ClientBuilder) -> crate::Result<reqwest::Client> {
    builder
        .danger_accept_invalid_certs(true) // Support self-signed n8n installations.
        .build()
        .map_err(|e| crate::Error::InvalidArgument(format!("HTTP client error: {e}")))
}

#[test]
fn test_invalid_user_agent_reports_n8n_client_error() {
    let builder = reqwest::Client::builder().user_agent("invalid\nheader");
    let error = http_client(builder).unwrap_err();
    assert!(
        matches!(error, crate::Error::InvalidArgument(s) if s.starts_with("HTTP client error: "))
    );
}
