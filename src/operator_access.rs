//! Allowlist for privileged operator bots.
//!
//! Access fails closed. With no user id configured the bot must not start, and
//! an entry that is not a positive Telegram user id is an error rather than a
//! skipped value, so a typo can never widen access.

use std::collections::BTreeSet;

/// Name of the config source, used in error messages.
const CONFIG_SOURCE: &str = "bot.allowed_users";

/// Why an allowlist could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AllowlistError {
    /// No source contributed a user id, so privileged access would be open to everyone.
    #[error(
        "no operator user ids configured: set {CONFIG_SOURCE} in the config file or {env_var}"
    )]
    Empty { env_var: String },
    /// An entry is not a positive Telegram user id. Nothing is skipped silently.
    #[error("{source_name} entry {entry:?} is not a positive Telegram user id")]
    InvalidEntry { source_name: String, entry: String },
}

/// The Telegram user ids allowed to run privileged operator commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorAllowlist {
    user_ids: BTreeSet<i64>,
}

impl OperatorAllowlist {
    /// Builds the allowlist from the config list and the comma-separated `env_value`
    /// of `env_var`. Both sources are merged. A blank `env_value` counts as unset.
    pub fn from_sources(
        config_ids: &[i64],
        env_value: Option<&str>,
        env_var: &str,
    ) -> Result<Self, AllowlistError> {
        let mut user_ids = BTreeSet::new();
        for &id in config_ids {
            if id <= 0 {
                return Err(AllowlistError::InvalidEntry {
                    source_name: CONFIG_SOURCE.to_string(),
                    entry: id.to_string(),
                });
            }
            user_ids.insert(id);
        }
        if let Some(value) = env_value.filter(|value| !value.trim().is_empty()) {
            for entry in value.split(',') {
                let trimmed = entry.trim();
                let id = trimmed
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| AllowlistError::InvalidEntry {
                        source_name: env_var.to_string(),
                        entry: trimmed.to_string(),
                    })?;
                user_ids.insert(id);
            }
        }
        if user_ids.is_empty() {
            return Err(AllowlistError::Empty {
                env_var: env_var.to_string(),
            });
        }
        Ok(Self { user_ids })
    }

    /// Whether `user_id` may run privileged commands.
    pub fn allows(&self, user_id: i64) -> bool {
        self.user_ids.contains(&user_id)
    }

    /// Number of distinct allowed user ids.
    pub fn len(&self) -> usize {
        self.user_ids.len()
    }

    /// Always false for a value built by `from_sources`, which rejects empty lists.
    pub fn is_empty(&self) -> bool {
        self.user_ids.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENV: &str = "DEVOPS_ALLOWED_USERS";

    #[test]
    fn test_operator_allowlist_rejects_missing_sources() {
        let result = OperatorAllowlist::from_sources(&[], None, ENV);
        assert!(matches!(result, Err(AllowlistError::Empty { .. })));
    }

    #[test]
    fn test_operator_allowlist_rejects_blank_env_value() {
        let result = OperatorAllowlist::from_sources(&[], Some("  "), ENV);
        assert!(matches!(result, Err(AllowlistError::Empty { .. })));
    }

    #[test]
    fn test_operator_allowlist_rejects_invalid_env_entry_instead_of_skipping_it() {
        let result = OperatorAllowlist::from_sources(&[], Some("123, abc"), ENV);
        assert!(matches!(
            result,
            Err(AllowlistError::InvalidEntry { ref entry, .. }) if entry == "abc"
        ));
    }

    #[test]
    fn test_operator_allowlist_rejects_trailing_comma() {
        let result = OperatorAllowlist::from_sources(&[], Some("123,"), ENV);
        assert!(matches!(
            result,
            Err(AllowlistError::InvalidEntry { ref entry, .. }) if entry.is_empty()
        ));
    }

    #[test]
    fn test_operator_allowlist_rejects_zero_and_negative_ids() {
        assert!(OperatorAllowlist::from_sources(&[], Some("0"), ENV).is_err());
        assert!(OperatorAllowlist::from_sources(&[-5], None, ENV).is_err());
    }

    #[test]
    fn test_operator_allowlist_merges_config_and_env_sources() {
        let list = OperatorAllowlist::from_sources(&[1], Some("2, 3"), ENV).expect("valid list");
        assert!(list.allows(1) && list.allows(2) && list.allows(3));
        assert!(!list.allows(4));
    }

    #[test]
    fn test_operator_allowlist_collapses_duplicate_ids() {
        let list = OperatorAllowlist::from_sources(&[1], Some("1"), ENV).expect("valid list");
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn test_operator_allowlist_accepts_config_only_when_env_unset() {
        let list = OperatorAllowlist::from_sources(&[42], None, ENV).expect("valid list");
        assert!(list.allows(42));
        assert!(!list.allows(7));
    }

    #[test]
    fn test_operator_allowlist_denies_zero_and_negative_user_ids() {
        let list = OperatorAllowlist::from_sources(&[42], None, ENV).expect("valid list");
        assert!(!list.allows(0));
        assert!(!list.allows(-42));
    }

    #[test]
    fn test_operator_allowlist_error_message_names_both_sources() {
        let message = OperatorAllowlist::from_sources(&[], None, ENV)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(message.contains("bot.allowed_users"), "{message}");
        assert!(message.contains(ENV), "{message}");
    }
}
