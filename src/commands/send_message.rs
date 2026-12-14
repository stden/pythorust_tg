//! Send message to Telegram user or chat
//!
//! Sends messages to Telegram.

use grammers_client::peer::Peer;
use grammers_client::Client;

use crate::chat::peer_raw_id;
use crate::config::{ChatEntity, Config};
use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};

#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    Username(&'a str),
    UserId(i64),
    ChatName(&'a str),
}

fn parse_target(target: &str) -> Target<'_> {
    if target.starts_with('@') {
        Target::Username(target)
    } else if let Ok(user_id) = target.parse::<i64>() {
        Target::UserId(user_id)
    } else {
        Target::ChatName(target)
    }
}

/// Whether `peer` is the channel or group with `id`.
fn is_target_chat(peer: &Peer, id: i64) -> bool {
    matches!(peer, Peer::Channel(_) | Peer::Group(_)) && peer_raw_id(peer) == id
}

/// Send a message to a user by ID
pub async fn send_to_user(user_id: i64, message: &str) -> Result<()> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;
    send_to_dialog_user(&client, user_id, message).await
}

/// Send to the user with `user_id`, looked up among the dialogs.
async fn send_to_dialog_user(client: &Client, user_id: i64, message: &str) -> Result<()> {
    let mut dialogs = client.iter_dialogs();
    while let Some(dialog) = dialogs.next().await? {
        if let Peer::User(_) = &dialog.peer {
            if peer_raw_id(&dialog.peer) == user_id {
                client
                    .send_message(crate::chat::peer_ref(&dialog.peer).await?, message)
                    .await
                    .map_err(|e| Error::TelegramError(e.to_string()))?;
                println!("✓ Сообщение отправлено пользователю {}", user_id);
                return Ok(());
            }
        }
    }

    Err(Error::InvalidArgument(format!(
        "Пользователь {} не найден",
        user_id
    )))
}

/// Send a message to a chat by name (from config)
pub async fn send_to_chat(chat_name: &str, message: &str) -> Result<()> {
    let config = Config::new();
    let chat_entity = config
        .get_chat(chat_name)
        .ok_or_else(|| Error::InvalidArgument(format!("Чат '{}' не найден в конфиге", chat_name)))?
        .clone();

    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;
    send_to_entity(&client, chat_name, chat_entity, message).await
}

/// Send to a configured chat entity; `chat_name` is only used in the report.
async fn send_to_entity(
    client: &Client,
    chat_name: &str,
    chat_entity: ChatEntity,
    message: &str,
) -> Result<()> {
    match chat_entity {
        ChatEntity::Channel(id) | ChatEntity::Chat(id) => {
            send_to_dialog_chat(client, chat_name, id, message).await
        }
        ChatEntity::Username(username) => {
            send_to_resolved_username(client, &username, message).await
        }
        ChatEntity::UserId(id) => send_to_dialog_user(client, id, message).await,
    }
}

/// Send to the channel or group with `id`, looked up among the dialogs.
async fn send_to_dialog_chat(
    client: &Client,
    chat_name: &str,
    id: i64,
    message: &str,
) -> Result<()> {
    let mut dialogs = client.iter_dialogs();
    while let Some(dialog) = dialogs.next().await? {
        if is_target_chat(&dialog.peer, id) {
            client
                .send_message(crate::chat::peer_ref(&dialog.peer).await?, message)
                .await
                .map_err(|e| Error::TelegramError(e.to_string()))?;
            println!("✓ Сообщение отправлено в {}", chat_name);
            return Ok(());
        }
    }
    Err(Error::InvalidArgument(format!("Чат {} не найден", id)))
}

/// Send a message to username directly
pub async fn send_to_username(username: &str, message: &str) -> Result<()> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    let username = username.strip_prefix('@').unwrap_or(username);
    send_to_resolved_username(&client, username, message).await
}

/// Resolve `username` (without '@') and send to it.
async fn send_to_resolved_username(client: &Client, username: &str, message: &str) -> Result<()> {
    let entity = client
        .resolve_username(username)
        .await
        .map_err(|e| Error::TelegramError(e.to_string()))?
        .ok_or_else(|| Error::InvalidArgument(format!("Username @{} не найден", username)))?;

    client
        .send_message(crate::chat::peer_ref(&entity).await?, message)
        .await
        .map_err(|e| Error::TelegramError(e.to_string()))?;

    println!("✓ Сообщение отправлено @{}", username);
    Ok(())
}

/// CLI entry point
pub async fn run(target: &str, message: &str) -> Result<()> {
    match parse_target(target) {
        Target::Username(username) => send_to_username(username, message).await,
        Target::UserId(user_id) => send_to_user(user_id, message).await,
        Target::ChatName(chat_name) => send_to_chat(chat_name, message).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_target_detects_usernames() {
        assert_eq!(
            parse_target("@sample_user"),
            Target::Username("@sample_user")
        );
        assert_eq!(parse_target("@"), Target::Username("@"));
    }

    #[test]
    fn parse_target_detects_numeric_user_ids() {
        assert_eq!(parse_target("123"), Target::UserId(123));
        assert_eq!(parse_target("-7"), Target::UserId(-7));
        assert_eq!(parse_target("001"), Target::UserId(1));
    }

    #[test]
    fn parse_target_falls_back_to_chat_name() {
        assert_eq!(parse_target("chat_alpha"), Target::ChatName("chat_alpha"));
    }

    // --- group C2 tests ---

    use crate::test_support::{
        chat_peer, offline_telegram_client, run_with_deadline, tl_channel, tl_chat, tl_community,
        tl_megagroup, tl_user, user_peer,
    };
    use std::time::Duration;

    const DEADLINE: Duration = Duration::from_secs(10);
    const MISSING_CHAT: &str = "__c2_chat_missing_from_config__";

    #[test]
    fn test_is_target_chat_matches_channels_and_groups_by_id() {
        let client = offline_telegram_client();

        assert!(is_target_chat(
            &chat_peer(&client, tl_channel(40, "News")),
            40
        ));
        assert!(is_target_chat(
            &chat_peer(&client, tl_chat(41, "Family")),
            41
        ));
        assert!(!is_target_chat(
            &chat_peer(&client, tl_chat(41, "Family")),
            40
        ));
        assert!(!is_target_chat(&user_peer(&client, tl_user(42)), 42));
        // A community with the same id is never a send target.
        assert!(!is_target_chat(
            &chat_peer(&client, tl_community(43, "Hub")),
            43
        ));
    }

    #[test]
    fn test_is_target_chat_matches_supergroups_by_id() {
        let client = offline_telegram_client();

        assert!(is_target_chat(
            &chat_peer(&client, tl_megagroup(43, "Devs")),
            43
        ));
    }

    #[tokio::test]
    async fn test_send_to_chat_rejects_chat_missing_from_config() {
        let err = send_to_chat(MISSING_CHAT, "hi")
            .await
            .expect_err("not configured");

        assert!(matches!(err, Error::InvalidArgument(ref msg) if msg.contains(MISSING_CHAT)));
    }

    #[tokio::test]
    async fn test_run_routes_chat_names_to_config_lookup() {
        let err = run(MISSING_CHAT, "hi").await.expect_err("not configured");

        assert!(matches!(err, Error::InvalidArgument(ref msg) if msg.contains("в конфиге")));
    }

    #[test]
    fn test_send_to_dialog_user_stops_on_telegram_error() {
        let result = run_with_deadline(DEADLINE, async {
            send_to_dialog_user(&offline_telegram_client(), 1, "hi").await
        });

        let err = result
            .expect("must not retry forever")
            .expect_err("offline");
        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }

    #[test]
    fn test_send_to_entity_by_id_stops_on_telegram_error() {
        for entity in [
            ChatEntity::Channel(1),
            ChatEntity::Chat(2),
            ChatEntity::UserId(3),
        ] {
            let result = run_with_deadline(DEADLINE, async move {
                send_to_entity(&offline_telegram_client(), "chat", entity, "hi").await
            });

            let err = result
                .expect("must not retry forever")
                .expect_err("offline");
            assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
        }
    }

    #[tokio::test]
    async fn test_send_to_entity_by_username_reports_resolve_error() {
        let entity = ChatEntity::Username("someone".to_string());

        let err = send_to_entity(&offline_telegram_client(), "chat", entity, "hi")
            .await
            .expect_err("offline");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }
}
