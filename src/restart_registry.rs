//! Keeps two disruptive operations with the same name from running at once.
//!
//! A bot confirms an operation and then runs it for a while. A second confirmation
//! for the same name is refused until the first finishes, so one restart or backup
//! never overlaps itself. The name is released when its ticket is dropped.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The names that are running right now.
#[derive(Debug, Default)]
pub struct RestartRegistry {
    active: Mutex<HashSet<String>>,
}

/// Holds one name's slot until it is dropped.
#[derive(Debug)]
pub struct RestartTicket {
    registry: Arc<RestartRegistry>,
    name: String,
}

impl RestartRegistry {
    /// Claims `name`, or returns `None` when it is already claimed.
    pub fn try_begin(self: &Arc<Self>, name: &str) -> Option<RestartTicket> {
        if !self.lock().insert(name.to_string()) {
            return None;
        }
        Some(RestartTicket {
            registry: Arc::clone(self),
            name: name.to_string(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
        // The set is consistent even if a holder panicked, so a poisoned lock is used as is.
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for RestartTicket {
    fn drop(&mut self) {
        self.registry.lock().remove(&self.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_restart_registry_refuses_second_begin_of_same_name() {
        let registry = Arc::new(RestartRegistry::default());
        let first = registry.try_begin("n8n-restart");
        assert!(first.is_some());
        assert!(registry.try_begin("n8n-restart").is_none());
    }

    #[test]
    fn test_restart_registry_frees_name_when_ticket_is_dropped() {
        let registry = Arc::new(RestartRegistry::default());
        let first = registry.try_begin("n8n-restart");
        drop(first);
        assert!(registry.try_begin("n8n-restart").is_some());
    }

    #[test]
    fn test_restart_registry_runs_different_names_side_by_side() {
        let registry = Arc::new(RestartRegistry::default());
        let _restart = registry.try_begin("n8n-restart");
        assert!(registry.try_begin("n8n-backup").is_some());
    }
}
