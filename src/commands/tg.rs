//! Simple chat export command
//!
//! Equivalent to Python's tg.py

use crate::chat::resolve_chat;
use crate::config::{ChatEntity, Config, MEDIA_REACTION_THRESHOLD_TG};
use crate::error::Result;
use crate::export::{create_media_dir, ExportWriter};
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
    let mut messages = crate::chat::fetch_messages(&client, &chat, limit).await?;

    // Reverse for chronological order
    messages.reverse();

    write_export(chat_name, &messages)?;

    println!("Экспорт завершён: {}.md", chat_name);

    Ok(())
}

/// Write `messages` (oldest first) to `<chat_name>.md` under the "most likes" prompt.
fn write_export(chat_name: &str, messages: &[Message]) -> Result<()> {
    let mut writer = ExportWriter::new(chat_name)?;
    writer.write_header(
        "Напиши сообщение которое соберёт максимум лайков (сердечек). Используй эмоджи:",
    )?;

    for msg in messages {
        let sender_id = crate::chat::sender_raw_id(msg);

        let sender_name = writer.get_sender_name(sender_id, msg);
        let text = msg.text().to_string();
        // Note: reactions are not directly accessible in grammers 0.8
        let (reactions, emojis) = (0i32, String::new());
        let timestamp = crate::chat::message_date(msg);

        // Handle media
        if msg.media().is_some() {
            if reactions >= MEDIA_REACTION_THRESHOLD_TG {
                create_media_dir(chat_name)?;
                let file_path = format!("{}/media_{}.bin", chat_name, msg.id());
                println!(
                    "{} {}: {} {} --->",
                    timestamp.format("%d.%m.%Y %H:%M:%S"),
                    sender_name,
                    text,
                    emojis
                );
                // Note: actual download would need implementation
                println!(
                    "{} {}: {} {} {}",
                    timestamp.format("%d.%m.%Y %H:%M:%S"),
                    sender_name,
                    text,
                    emojis,
                    file_path
                );
                writer.write_message(
                    &sender_name,
                    &text,
                    &emojis,
                    Some(timestamp),
                    Some(&file_path),
                )?;
            } else {
                writer.write_message(
                    &sender_name,
                    &text,
                    &emojis,
                    Some(timestamp),
                    Some("[Media]"),
                )?;
            }
        } else {
            writer.write_message(&sender_name, &text, &emojis, None, None)?;
        }
    }

    writer.finish()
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
    use crate::test_support::{
        dice_media, incoming_text, message_from_raw, offline_telegram_client, tl_message,
    };
    use grammers_tl_types as tl;

    #[test]
    fn test_write_export_writes_header_text_and_media_markers() {
        let client = offline_telegram_client();
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = dir.path().join("chat").to_string_lossy().into_owned();
        let messages = vec![
            incoming_text(&client, 1, "hello", 0),
            message_from_raw(
                &client,
                tl::types::Message {
                    media: dice_media(),
                    message: "dice".to_string(),
                    ..tl_message(120)
                },
            ),
        ];

        write_export(&chat_name, &messages).expect("export");

        let exported = std::fs::read_to_string(format!("{chat_name}.md")).expect("read export");
        assert_eq!(
            exported,
            "Напиши сообщение которое соберёт максимум лайков (сердечек). Используй эмоджи:\n\
             Неизвестный отправитель: hello\n\
             01.01.1970 00:02:00 Неизвестный отправитель: dice  [Media]\n"
        );
    }

    #[test]
    fn test_write_export_fails_when_file_cannot_be_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = dir
            .path()
            .join("missing/chat")
            .to_string_lossy()
            .into_owned();

        assert!(write_export(&chat_name, &[]).is_err());
    }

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
