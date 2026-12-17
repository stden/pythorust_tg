//! Simple chat export command
//!
//! Equivalent to Python's tg.py

use crate::chat::resolve_chat;
use crate::config::{ChatEntity, Config};
use crate::error::Result;
use crate::export::{ExportMode, ExportWriter};
use crate::history::ChatHistory;
use crate::session::{get_client, SessionLock};
use grammers_client::message::Message;
use tracing::info;

pub async fn run(chat_name: &str, limit: usize) -> Result<()> {
    let config = Config::new();

    // Support direct ID input or config lookup
    let chat_entity = resolve_chat_entity(chat_name, &config)?;

    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    // Resolve chat
    let chat = resolve_chat(&client, &chat_entity).await?;

    info!("Reading messages from: {}", chat_name);

    // Collect messages
    let mut messages: Vec<Message> = Vec::new();
    let mut iter = client.message_history(crate::chat::peer_ref(&chat).await?);

    while let Some(msg) = iter.next().await.transpose() {
        let msg = msg?;
        messages.push(msg);
        if messages.len() >= limit {
            break;
        }
    }

    // Reverse for chronological order
    messages.reverse();

    // Create export writer
    let mut writer = ExportWriter::new(chat_name)?;
    writer.write_header(
        "Напиши сообщение которое соберёт максимум лайков (сердечек). Используй эмоджи:",
    )?;

    for msg in &messages {
        let sender_id = msg
            .sender()
            .map(|s| match s {
                grammers_client::peer::Peer::User(u) => u.raw.id(),
                grammers_client::peer::Peer::Group(g) => g.raw.id(),
                grammers_client::peer::Peer::Channel(c) => c.raw.id,
            })
            .unwrap_or(0);

        let sender_name = writer.get_sender_name(sender_id, msg);
        let text = msg.text().to_string();
        // The CLI does not currently load engagement data for exports.
        let (reactions, emojis) = (0i32, String::new());
        if msg.media().is_some() {
            writer.write_media(
                chat_name,
                &sender_name,
                msg,
                reactions,
                &emojis,
                ExportMode::Tg,
            )?;
        } else {
            writer.write_message(&sender_name, &text, &emojis, None, None)?;
        }
    }

    writer.finish()?;

    println!("Экспорт завершён: {}.md", chat_name);

    Ok(())
}

/// Resolve chat input into a ChatEntity.
/// Supports:
/// - Config name lookup (e.g., "chat_alpha")
/// - Direct numeric ID (e.g., "1001")
/// - Username with or without @ (e.g., "@username" or "username")
fn resolve_chat_entity(chat_input: &str, config: &Config) -> Result<ChatEntity> {
    // First, check config
    if let Some(entity) = config.get_chat(chat_input) {
        return Ok(entity.clone());
    }

    // Try parsing as numeric ID
    if let Ok(id) = chat_input.parse::<i64>() {
        // Return as group first (most common), resolve_chat will handle fallback
        return Ok(ChatEntity::Chat(id));
    }

    // Treat as username
    Ok(ChatEntity::username(chat_input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_chat_entity_prefers_config() {
        let mut config = Config::new();
        config.chats.clear();
        config
            .chats
            .insert("test_chat".into(), ChatEntity::Channel(12345));

        let entity = resolve_chat_entity("test_chat", &config).unwrap();
        assert!(matches!(entity, ChatEntity::Channel(12345)));
    }

    #[test]
    fn resolve_chat_entity_handles_numeric_id() {
        let mut config = Config::new();
        config.chats.clear();

        let entity = resolve_chat_entity("1001", &config).unwrap();
        assert!(matches!(entity, ChatEntity::Chat(1001)));
    }

    #[test]
    fn resolve_chat_entity_handles_username() {
        let mut config = Config::new();
        config.chats.clear();

        let entity = resolve_chat_entity("@testuser", &config).unwrap();
        assert!(matches!(entity, ChatEntity::Username(ref s) if s == "testuser"));
    }

    #[test]
    fn resolve_chat_entity_handles_username_without_at() {
        let mut config = Config::new();
        config.chats.clear();

        let entity = resolve_chat_entity("testuser", &config).unwrap();
        assert!(matches!(entity, ChatEntity::Username(ref s) if s == "testuser"));
    }
}
