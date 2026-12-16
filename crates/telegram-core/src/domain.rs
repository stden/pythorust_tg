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
}
