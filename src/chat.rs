//! Chat operations and entity resolution

use chrono::{DateTime, Utc};
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::Client;

use crate::config::{ChatEntity, Config};
use crate::error::{Error, Result};

/// Resolve the cached API reference for a peer, preserving session errors.
pub async fn peer_ref(peer: &Peer) -> Result<grammers_session::types::PeerRef> {
    peer.to_ref()
        .await
        .map_err(|error| Error::TelegramError(error.to_string()))?
        .ok_or_else(|| {
            Error::TelegramError(format!("Peer reference unavailable for {:?}", peer.id()))
        })
}

/// Message send time in UTC.
///
/// grammers returns a `jiff::Timestamp`; the crate works with `chrono`.
/// Telegram dates are whole seconds from an `i32`, so the conversion is exact
/// and the epoch fallback is unreachable.
pub fn message_date(message: &Message) -> DateTime<Utc> {
    DateTime::from_timestamp_secs(message.date().as_second()).unwrap_or_default()
}

/// Resolve a ChatEntity to an actual Peer
pub async fn resolve_chat(client: &Client, entity: &ChatEntity) -> Result<Peer> {
    let found = match entity {
        ChatEntity::Username(username) => client
            .resolve_username(username)
            .await
            .map_err(|e| Error::TelegramError(e.to_string()))?,
        // Id-based chats must already be among the user's dialogs.
        _ => find_dialog_peer(client, |peer| entity_matches(entity, peer)).await?,
    };
    found.ok_or_else(|| Error::ChatNotFound(not_found_message(entity)))
}

/// First dialog peer accepted by `wanted`, or `None` when the dialogs run out.
async fn find_dialog_peer(client: &Client, wanted: impl Fn(&Peer) -> bool) -> Result<Option<Peer>> {
    let mut dialogs = client.iter_dialogs();
    while let Some(dialog) = dialogs
        .next()
        .await
        .map_err(|e| Error::TelegramError(e.to_string()))?
    {
        if wanted(&dialog.peer) {
            return Ok(Some(dialog.peer));
        }
    }
    Ok(None)
}

/// Whether a dialog peer is the chat an id-based entity points to.
fn entity_matches(entity: &ChatEntity, peer: &Peer) -> bool {
    match (entity, peer) {
        (ChatEntity::Channel(id), Peer::Channel(_))
        | (ChatEntity::Chat(id), Peer::Group(_))
        | (ChatEntity::UserId(id), Peer::User(_)) => has_bare_id(peer, *id),
        _ => false,
    }
}

/// Whether `peer` is a user, group or channel with bare id `id`; communities never match.
fn has_bare_id(peer: &Peer, id: i64) -> bool {
    !matches!(peer, Peer::Community(_)) && peer_raw_id(peer) == id
}

fn not_found_message(entity: &ChatEntity) -> String {
    match entity {
        ChatEntity::Channel(id) => format!("Channel {} not found in dialogs", id),
        ChatEntity::Chat(id) => format!("Chat {} not found in dialogs", id),
        ChatEntity::UserId(id) => format!("User {} not found in dialogs", id),
        ChatEntity::Username(username) => format!("Username @{} not found", username),
    }
}

/// Bare Telegram id of a peer, as stored in its raw TL object.
pub fn peer_raw_id(peer: &Peer) -> i64 {
    match peer {
        Peer::User(user) => user.raw.id(),
        Peer::Group(group) => group.raw.id(),
        Peer::Channel(channel) => channel.raw.id,
        Peer::Community(community) => community.raw.id,
    }
}

/// Bare id of a message's sender, or 0 when the sender is not cached.
pub fn sender_raw_id(message: &Message) -> i64 {
    message.sender().map(peer_raw_id).unwrap_or(0)
}

/// Newest messages of `chat`, newest first, stopping once `limit` are collected
/// (the first message is always taken, even for a zero limit).
pub async fn fetch_messages(client: &Client, chat: &Peer, limit: usize) -> Result<Vec<Message>> {
    let mut messages = Vec::new();
    let mut iter = client.iter_messages(peer_ref(chat).await?);
    while let Some(msg) = iter.next().await.transpose() {
        let msg = msg.map_err(|e| Error::TelegramError(e.to_string()))?;
        messages.push(msg);
        if messages.len() >= limit {
            break;
        }
    }
    Ok(messages)
}

/// Delete one message for everyone in `chat`.
///
/// Returns whether Telegram deleted it; a refusal is printed, not returned.
pub async fn delete_message(client: &Client, chat: &Peer, message_id: i32) -> Result<bool> {
    let reference = peer_ref(chat).await?;
    if let Err(e) = client.delete_messages(reference, &[message_id]).await {
        eprintln!("Failed to delete message: {}", e);
        return Ok(false);
    }
    Ok(true)
}

/// Chat title, or the user's full name for a private chat.
pub fn peer_title(peer: &Peer) -> String {
    match peer {
        Peer::User(user) => user.full_name(),
        Peer::Group(group) => group.title().unwrap_or("Group").to_string(),
        Peer::Channel(channel) => channel.title().to_string(),
        Peer::Community(community) => community.title().to_string(),
    }
}

/// Label for a message sender: `@username` when the user has one, else [`peer_title`].
pub fn sender_label(sender: Option<&Peer>) -> String {
    let Some(peer) = sender else {
        return "Unknown".to_string();
    };
    if let Peer::User(user) = peer {
        if let Some(username) = user.username() {
            return format!("@{}", username);
        }
    }
    peer_title(peer)
}

/// Get the display name for a peer
pub fn peer_name(peer: &Peer) -> String {
    peer.name()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Unknown".to_string())
}

/// Find chat by name (searches in config, then tries as username)
pub async fn find_chat(client: &Client, name: &str) -> Result<Peer> {
    find_chat_in(client, &Config::new(), name).await
}

/// [`find_chat`] against an explicit configuration.
async fn find_chat_in(client: &Client, config: &Config, name: &str) -> Result<Peer> {
    if let Some(entity) = config.chats.get(name) {
        return resolve_chat(client, entity).await;
    }

    // Try numeric id (channel/group/user) by scanning dialogs
    if let Ok(target_id) = name.parse::<i64>() {
        if let Some(peer) = find_dialog_peer(client, |peer| has_bare_id(peer, target_id)).await? {
            return Ok(peer);
        }
    }

    // Try as username (with or without @)
    let username = name.trim_start_matches('@');
    client
        .resolve_username(username)
        .await
        .map_err(|e| Error::TelegramError(e.to_string()))?
        .ok_or_else(|| Error::ChatNotFound(format!("Chat '{}' not found", name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_peer_ref_basic_group_preserves_id() {
        let pool = grammers_mtsender::SenderPool::new(
            std::sync::Arc::new(grammers_session::storages::MemorySession::default()),
            1,
        );
        let client = Client::new(pool.handle);
        let peer = Peer::from_raw(
            &client,
            grammers_tl_types::types::ChatEmpty { id: 42 }.into(),
        );

        let reference = peer_ref(&peer).await.expect("basic group has a reference");
        assert_eq!(reference.id, peer.id());
    }

    #[tokio::test]
    async fn test_peer_ref_uncached_user_reports_missing_reference() {
        let pool = grammers_mtsender::SenderPool::new(
            std::sync::Arc::new(grammers_session::storages::MemorySession::default()),
            1,
        );
        let client = Client::new(pool.handle);
        let peer = Peer::User(grammers_client::peer::User::from_raw(
            &client,
            grammers_tl_types::types::UserEmpty { id: 42 }.into(),
        ));

        assert!(matches!(
            peer_ref(&peer).await,
            Err(Error::TelegramError(_))
        ));
    }

    use crate::test_support::{
        chat_peer, offline_telegram_client, tl_channel, tl_chat, tl_megagroup, tl_user, user_peer,
    };
    use grammers_tl_types as tl;

    fn named_user(client: &Client, id: i64, first: &str, username: Option<&str>) -> Peer {
        user_peer(
            client,
            tl::types::User {
                first_name: Some(first.to_string()),
                last_name: Some("Lee".to_string()),
                username: username.map(str::to_string),
                ..tl_user(id)
            },
        )
    }

    fn megagroup(client: &Client, id: i64) -> Peer {
        chat_peer(client, tl_megagroup(id, "Mega"))
    }

    fn community(client: &Client, id: i64) -> Peer {
        chat_peer(
            client,
            tl::types::CommunityForbidden {
                id,
                access_hash: Some(1),
                title: "Club".to_string(),
            },
        )
    }

    #[test]
    fn test_entity_matches_requires_same_kind_and_id() {
        let client = offline_telegram_client();
        let channel = chat_peer(&client, tl_channel(10, "News"));
        let group = chat_peer(&client, tl_chat(10, "Family"));
        let user = named_user(&client, 10, "Ann", None);

        assert!(entity_matches(&ChatEntity::Channel(10), &channel));
        assert!(!entity_matches(&ChatEntity::Channel(11), &channel));
        assert!(!entity_matches(&ChatEntity::Channel(10), &group));
        assert!(entity_matches(&ChatEntity::Chat(10), &group));
        assert!(entity_matches(
            &ChatEntity::Chat(20),
            &megagroup(&client, 20)
        ));
        assert!(!entity_matches(&ChatEntity::Chat(10), &user));
        assert!(entity_matches(&ChatEntity::UserId(10), &user));
        assert!(!entity_matches(&ChatEntity::UserId(10), &channel));
        assert!(!entity_matches(&ChatEntity::username("news"), &channel));
    }

    #[test]
    fn test_has_bare_id_matches_any_kind_except_community() {
        let client = offline_telegram_client();

        assert!(has_bare_id(&chat_peer(&client, tl_channel(7, "News")), 7));
        assert!(has_bare_id(&chat_peer(&client, tl_chat(7, "Family")), 7));
        assert!(has_bare_id(&named_user(&client, 7, "Ann", None), 7));
        assert!(!has_bare_id(&named_user(&client, 7, "Ann", None), 8));
        assert!(!has_bare_id(&community(&client, 7), 7));
    }

    #[test]
    fn test_peer_raw_id_reads_every_peer_kind() {
        let client = offline_telegram_client();

        assert_eq!(peer_raw_id(&named_user(&client, 1, "Ann", None)), 1);
        assert_eq!(peer_raw_id(&chat_peer(&client, tl_chat(2, "Family"))), 2);
        assert_eq!(peer_raw_id(&megagroup(&client, 3)), 3);
        assert_eq!(peer_raw_id(&chat_peer(&client, tl_channel(4, "News"))), 4);
        assert_eq!(peer_raw_id(&community(&client, 5)), 5);
    }

    #[test]
    fn test_peer_title_reads_every_peer_kind() {
        let client = offline_telegram_client();
        let untitled_group = chat_peer(&client, tl::types::ChatEmpty { id: 6 });

        assert_eq!(
            peer_title(&named_user(&client, 1, "Ann", Some("ann"))),
            "Ann Lee"
        );
        assert_eq!(
            peer_title(&chat_peer(&client, tl_chat(2, "Family"))),
            "Family"
        );
        assert_eq!(peer_title(&untitled_group), "Group");
        assert_eq!(
            peer_title(&chat_peer(&client, tl_channel(4, "News"))),
            "News"
        );
        assert_eq!(peer_title(&community(&client, 5)), "Club");
    }

    #[test]
    fn test_sender_label_prefers_username_then_title() {
        let client = offline_telegram_client();
        let with_username = named_user(&client, 1, "Ann", Some("ann"));
        let without_username = named_user(&client, 2, "Bob", None);
        let channel = chat_peer(&client, tl_channel(3, "News"));

        assert_eq!(sender_label(Some(&with_username)), "@ann");
        assert_eq!(sender_label(Some(&without_username)), "Bob Lee");
        assert_eq!(sender_label(Some(&channel)), "News");
        assert_eq!(sender_label(None), "Unknown");
    }

    #[test]
    fn test_peer_name_uses_first_name_or_unknown() {
        let client = offline_telegram_client();
        let nameless = user_peer(&client, tl_user(9));

        assert_eq!(peer_name(&named_user(&client, 1, "Ann", None)), "Ann");
        assert_eq!(peer_name(&nameless), "Unknown");
    }

    #[test]
    fn test_not_found_message_names_entity_kind() {
        assert_eq!(
            not_found_message(&ChatEntity::Channel(1)),
            "Channel 1 not found in dialogs"
        );
        assert_eq!(
            not_found_message(&ChatEntity::Chat(2)),
            "Chat 2 not found in dialogs"
        );
        assert_eq!(
            not_found_message(&ChatEntity::UserId(3)),
            "User 3 not found in dialogs"
        );
        assert_eq!(
            not_found_message(&ChatEntity::username("ann")),
            "Username @ann not found"
        );
    }

    #[tokio::test]
    async fn test_resolve_chat_offline_reports_telegram_error_for_every_entity() {
        let client = offline_telegram_client();
        let entities = [
            ChatEntity::Channel(1),
            ChatEntity::Chat(2),
            ChatEntity::UserId(3),
            ChatEntity::username("ann"),
        ];

        for entity in &entities {
            let result = resolve_chat(&client, entity).await;
            assert!(
                matches!(result, Err(Error::TelegramError(_))),
                "{entity:?} should fail with a Telegram error"
            );
        }
    }

    #[tokio::test]
    async fn test_find_chat_in_offline_tries_config_id_and_username() {
        let client = offline_telegram_client();
        let mut config = Config::new();
        config.chats.clear();
        config
            .chats
            .insert("alpha".to_string(), ChatEntity::Channel(1));

        for name in ["alpha", "12345", "@someone"] {
            let result = find_chat_in(&client, &config, name).await;
            assert!(
                matches!(result, Err(Error::TelegramError(_))),
                "{name} should fail with a Telegram error"
            );
        }
    }

    #[tokio::test]
    async fn test_find_chat_offline_unknown_name_reports_telegram_error() {
        let client = offline_telegram_client();

        let result = find_chat(&client, "c1_name_absent_from_config").await;

        assert!(matches!(result, Err(Error::TelegramError(_))));
    }

    #[test]
    fn test_sender_raw_id_is_zero_for_uncached_sender() {
        let client = offline_telegram_client();

        assert_eq!(
            sender_raw_id(&crate::test_support::message_at(&client, 0)),
            0
        );
    }

    #[tokio::test]
    async fn test_delete_message_offline_reports_refusal_as_false() {
        let client = offline_telegram_client();
        let channel = chat_peer(&client, tl_channel(1, "News"));

        let deleted = delete_message(&client, &channel, 5).await;

        assert!(matches!(deleted, Ok(false)));
    }

    #[tokio::test]
    async fn test_fetch_messages_offline_reports_telegram_error() {
        let client = offline_telegram_client();
        let channel = chat_peer(&client, tl_channel(1, "News"));

        let fetched = fetch_messages(&client, &channel, 10).await;

        assert!(matches!(fetched, Err(Error::TelegramError(_))));
    }

    #[tokio::test]
    async fn test_delete_message_without_peer_reference_fails() {
        let client = offline_telegram_client();
        let uncached = user_peer(&client, tl::types::UserEmpty { id: 42 });

        let deleted = delete_message(&client, &uncached, 5).await;

        assert!(matches!(deleted, Err(Error::TelegramError(_))));
    }

    #[test]
    fn test_chat_entity_channel() {
        let entity = ChatEntity::channel(123456);
        assert!(matches!(entity, ChatEntity::Channel(123456)));
    }

    #[test]
    fn test_chat_entity_chat() {
        let entity = ChatEntity::chat(789);
        assert!(matches!(entity, ChatEntity::Chat(789)));
    }

    #[test]
    fn test_chat_entity_username_strips_at() {
        let entity = ChatEntity::username("@testuser");
        assert!(matches!(entity, ChatEntity::Username(ref u) if u == "testuser"));
    }

    #[test]
    fn test_chat_entity_username_without_at() {
        let entity = ChatEntity::username("testuser");
        assert!(matches!(entity, ChatEntity::Username(ref u) if u == "testuser"));
    }

    #[test]
    fn test_chat_entity_user_id() {
        let entity = ChatEntity::user_id(999);
        assert!(matches!(entity, ChatEntity::UserId(999)));
    }

    #[test]
    fn test_chat_entity_username_empty() {
        let entity = ChatEntity::username("");
        assert!(matches!(entity, ChatEntity::Username(ref u) if u.is_empty()));
    }

    #[test]
    fn test_chat_entity_channel_negative_id() {
        let entity = ChatEntity::channel(-123456);
        assert!(matches!(entity, ChatEntity::Channel(-123456)));
    }

    #[test]
    fn test_chat_entity_chat_zero() {
        let entity = ChatEntity::chat(0);
        assert!(matches!(entity, ChatEntity::Chat(0)));
    }

    #[test]
    fn test_chat_entity_user_id_large() {
        let entity = ChatEntity::user_id(i64::MAX);
        assert!(matches!(entity, ChatEntity::UserId(id) if id == i64::MAX));
    }

    #[test]
    fn test_chat_entity_username_with_special_chars() {
        let entity = ChatEntity::username("user_123_test");
        assert!(matches!(entity, ChatEntity::Username(ref u) if u == "user_123_test"));
    }

    #[test]
    fn test_chat_entity_username_multiple_at_signs() {
        // Should only strip leading @
        let entity = ChatEntity::username("@@double");
        assert!(matches!(entity, ChatEntity::Username(ref u) if u == "@double"));
    }

    #[test]
    fn test_chat_entity_channel_debug() {
        let entity = ChatEntity::channel(123);
        let debug_str = format!("{:?}", entity);
        assert!(debug_str.contains("Channel"));
        assert!(debug_str.contains("123"));
    }

    #[test]
    fn test_chat_entity_clone() {
        let entity = ChatEntity::username("test");
        let cloned = entity.clone();
        assert!(matches!(cloned, ChatEntity::Username(ref u) if u == "test"));
    }

    #[test]
    fn test_chat_entity_username_unicode() {
        let entity = ChatEntity::username("пользователь_123");
        assert!(matches!(entity, ChatEntity::Username(ref u) if u == "пользователь_123"));
    }

    #[test]
    fn test_chat_entity_channel_clone() {
        let entity = ChatEntity::channel(999);
        let cloned = entity.clone();
        assert!(matches!(cloned, ChatEntity::Channel(999)));
    }

    #[test]
    fn test_chat_entity_chat_clone() {
        let entity = ChatEntity::chat(555);
        let cloned = entity.clone();
        assert!(matches!(cloned, ChatEntity::Chat(555)));
    }

    #[test]
    fn test_chat_entity_user_id_clone() {
        let entity = ChatEntity::user_id(777);
        let cloned = entity.clone();
        assert!(matches!(cloned, ChatEntity::UserId(777)));
    }

    #[test]
    fn test_chat_entity_username_long() {
        let long_username = "a".repeat(100);
        let entity = ChatEntity::username(&long_username);
        assert!(matches!(entity, ChatEntity::Username(ref u) if u.len() == 100));
    }

    #[test]
    fn test_chat_entity_channel_min_value() {
        let entity = ChatEntity::channel(i64::MIN);
        assert!(matches!(entity, ChatEntity::Channel(id) if id == i64::MIN));
    }

    #[test]
    fn test_chat_entity_user_id_min_value() {
        let entity = ChatEntity::user_id(i64::MIN);
        assert!(matches!(entity, ChatEntity::UserId(id) if id == i64::MIN));
    }

    #[test]
    fn test_chat_entity_eq_channel() {
        let a = ChatEntity::channel(123);
        let b = ChatEntity::channel(123);
        // PartialEq should be derived
        assert_eq!(format!("{:?}", a), format!("{:?}", b));
    }

    #[test]
    fn test_chat_entity_different_variants() {
        let channel = ChatEntity::channel(123);
        let chat = ChatEntity::chat(123);
        // Same ID but different types
        assert!(!matches!(channel, ChatEntity::Chat(_)));
        assert!(!matches!(chat, ChatEntity::Channel(_)));
    }
}
