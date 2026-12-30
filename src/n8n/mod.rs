//! N8N monitoring and backup utilities.
//!
//! Provides:
//! - Service health monitoring with auto-restart
//! - Configuration backup and restore

pub mod backup;
pub mod monitor;

pub use backup::N8NBackup;
pub use monitor::N8NMonitor;

/// Whether N8N certificates may go unverified. Verification stays on unless the operator
/// sets `N8N_INSECURE_TLS=1` (or `true`) for an N8N with a self-signed certificate.
pub fn accept_invalid_certs() -> bool {
    insecure_tls_requested(std::env::var("N8N_INSECURE_TLS").ok().as_deref())
}

/// Reads the `N8N_INSECURE_TLS` value. Only an explicit `1` or `true` turns verification off.
fn insecure_tls_requested(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true"))
}

#[cfg(test)]
mod tests {
    use super::insecure_tls_requested;

    #[test]
    fn test_insecure_tls_is_off_unless_explicitly_requested() {
        assert!(!insecure_tls_requested(None));
        assert!(!insecure_tls_requested(Some("")));
        assert!(!insecure_tls_requested(Some("yes")));
        assert!(!insecure_tls_requested(Some("0")));
    }

    #[test]
    fn test_insecure_tls_accepts_explicit_opt_in_values() {
        assert!(insecure_tls_requested(Some("1")));
        assert!(insecure_tls_requested(Some(" true ")));
    }
}
