use std::fmt;
/// A signed Bot API dialog id distinguishes users, groups and channels.
/// The account is obtained from the authenticated identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct MessageKey {
    pub account: i64,
    pub dialog: i64,
    pub message: i64,
}
impl MessageKey {
    pub const fn new(account: i64, dialog: i64, message: i64) -> Self {
        Self {
            account,
            dialog,
            message,
        }
    }
    pub fn event(self, revision: &str) -> EventKey {
        EventKey(format!("{self}:{revision}"))
    }
}
impl fmt::Display for MessageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tg:{}:{}:{}", self.account, self.dialog, self.message)
    }
}
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct EventKey(pub String);
impl EventKey {
    pub fn action(&self, kind: &str) -> String {
        format!("{}:{kind}", self.0)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conversation {
    pub account: i64,
    pub chat: i64,
    pub user: i64,
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_peer_namespace_and_edit_identity() {
        let key = MessageKey::new(1, -2, 3);
        assert_eq!(key.to_string(), "tg:1:-2:3");
        assert_ne!(key, MessageKey::new(1, 2, 3));
        assert_ne!(key, MessageKey::new(4, -2, 3));
        assert_ne!(key.event("new"), key.event("edit:42"));
        assert_ne!(
            key.event("new").action("linear"),
            key.event("new").action("reply")
        );
    }

    #[test]
    fn test_message_key_uniqueness_and_extreme_ids() {
        let mut keys = HashSet::new();
        for account in [1, 2] {
            for dialog in [-1001234567890, -42, 42] {
                for message in [1, 2] {
                    assert!(keys.insert(MessageKey::new(account, dialog, message)));
                }
            }
        }
        assert_eq!(keys.len(), 12);

        let min_key = MessageKey::new(i64::MIN, i64::MIN, i64::MIN);
        let max_key = MessageKey::new(i64::MAX, i64::MAX, i64::MAX);
        assert_eq!(
            min_key.to_string(),
            format!("tg:{}:{}:{}", i64::MIN, i64::MIN, i64::MIN)
        );
        assert_eq!(
            max_key.to_string(),
            format!("tg:{}:{}:{}", i64::MAX, i64::MAX, i64::MAX)
        );
        assert_ne!(min_key, max_key);
    }

    #[test]
    fn test_conversation_copy_eq_and_event_actions() {
        let c1 = Conversation {
            account: 7,
            chat: -100,
            user: 99,
        };
        let c2 = c1;
        assert_eq!(c1, c2);
        assert_ne!(
            c1,
            Conversation {
                account: 7,
                chat: -101,
                user: 99,
            }
        );

        let ev = MessageKey::new(7, -100, 12).event("edit:3");
        assert_eq!(ev.action("reply"), "tg:7:-100:12:edit:3:reply");
        assert_eq!(ev.action("linear"), "tg:7:-100:12:edit:3:linear");
    }
}
