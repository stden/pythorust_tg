//! Send message to Telegram user or chat
//!
//! Sends messages to Telegram.

use super::delivery::Delivery;
use crate::chat::get_sender_id;
use crate::history::ChatHistory;
use grammers_client::peer::Peer;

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

/// Send a message to a user by ID
pub async fn send_to_user(user_id: i64, message: &str) -> Result<()> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    // Find user in dialogs
    let mut dialogs = client.dialog_history();
    while let Some(dialog) = dialogs.next().await.transpose() {
        if let Ok(dialog) = dialog {
            if let Peer::User(_) = &dialog.peer {
                if get_sender_id(Some(&dialog.peer)) == user_id {
                    Delivery::Text(crate::chat::peer_ref(&dialog.peer).await?, message)
                        .send(&client)
                        .await?;
                    println!("✓ Сообщение отправлено пользователю {}", user_id);
                    return Ok(());
                }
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

    match chat_entity {
        ChatEntity::Channel(id) | ChatEntity::Chat(id) => {
            // Find channel/chat in dialogs
            let mut dialogs = client.dialog_history();
            while let Some(dialog) = dialogs.next().await.transpose() {
                if let Ok(dialog) = dialog {
                    let is_channel_or_group =
                        matches!(&dialog.peer, Peer::Channel(_) | Peer::Group(_));
                    if is_channel_or_group && get_sender_id(Some(&dialog.peer)) == id {
                        Delivery::Text(crate::chat::peer_ref(&dialog.peer).await?, message)
                            .send(&client)
                            .await?;
                        println!("✓ Сообщение отправлено в {}", chat_name);
                        return Ok(());
                    }
                }
            }
            Err(Error::InvalidArgument(format!("Чат {} не найден", id)))
        }
        ChatEntity::Username(username) => {
            let entity = client.lookup_username(&username).await?.ok_or_else(|| {
                Error::InvalidArgument(format!("Username @{} не найден", username))
            })?;

            Delivery::Text(crate::chat::peer_ref(&entity).await?, message)
                .send(&client)
                .await?;
            println!("✓ Сообщение отправлено @{}", username);
            Ok(())
        }
        ChatEntity::UserId(id) => {
            // Need to drop lock before recursive call
            drop(_lock);
            send_to_user(id, message).await
        }
    }
}

/// Send a message to username directly
pub async fn send_to_username(username: &str, message: &str) -> Result<()> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    let username = username.strip_prefix('@').unwrap_or(username);

    let entity = client
        .lookup_username(username)
        .await?
        .ok_or_else(|| Error::InvalidArgument(format!("Username @{} не найден", username)))?;

    Delivery::Text(crate::chat::peer_ref(&entity).await?, message)
        .send(&client)
        .await?;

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
}
