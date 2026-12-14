//! Download chat by ID command.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::Client;
use regex::Regex;

use super::peer_info::sender_id;
use crate::config::KNOWN_SENDERS;
use crate::error::{Error, Result};

/// Sanitize chat title to safe filename.
fn sanitize_filename(name: &str) -> String {
    let re = Regex::new(r"[^\w\s\-]").unwrap();
    let cleaned = re.replace_all(name, "");
    let re_spaces = Regex::new(r"\s+").unwrap();
    let result = re_spaces.replace_all(cleaned.trim(), "_");
    let truncated: String = result.chars().take(50).collect();
    if truncated.is_empty() {
        "unknown_chat".to_string()
    } else {
        truncated
    }
}

/// Download chat messages by channel ID.
pub async fn download_chat(client: &Client, chat_id: i64, limit: usize) -> Result<String> {
    tracing::info!("Connecting to chat {}...", chat_id);

    // Try to resolve by ID as string
    let chat = client
        .resolve_username(&chat_id.to_string())
        .await
        .ok()
        .flatten()
        .ok_or_else(|| Error::ChatNotFound(chat_id.to_string()))?;

    let chat_title = chat.name().unwrap_or("Unknown");
    let filename = sanitize_filename(chat_title);
    tracing::info!("Chat: {} -> {}.md", chat_title, filename);

    let messages = fetch_messages(client, &chat, limit).await?;
    let header = format!("# {}\nChat ID: {}\n", chat_title, chat_id);
    write_chat_markdown(Path::new(CHATS_DIR), &filename, &header, &messages)
}

/// Directory that downloaded chats are saved to.
pub(super) const CHATS_DIR: &str = "chats";

/// Newest `limit` messages of `chat`, newest first.
pub(super) async fn fetch_messages(
    client: &Client,
    chat: &Peer,
    limit: usize,
) -> Result<Vec<Message>> {
    tracing::info!("Downloading {} messages...", limit);

    let mut messages: Vec<Message> = Vec::new();
    let mut iter = client.iter_messages(crate::chat::peer_ref(chat).await?);

    while let Some(msg) = iter.next().await? {
        messages.push(msg);
        if messages.len() >= limit {
            break;
        }
    }

    tracing::info!("Got {} messages", messages.len());
    Ok(messages)
}

/// Save `header`, the message count and the messages (oldest first) to
/// `<dir>/<filename>.md`, creating `dir`; returns the file path.
pub(super) fn write_chat_markdown(
    dir: &Path,
    filename: &str,
    header: &str,
    messages: &[Message],
) -> Result<String> {
    fs::create_dir_all(dir)?;
    let output_path = dir.join(format!("{}.md", filename));

    let mut content = String::from(header);
    content.push_str(&format!("Messages: {}\n\n---\n\n", messages.len()));
    content.push_str(&render_messages(messages));

    fs::write(&output_path, content)?;
    let path_str = output_path.to_string_lossy().to_string();
    tracing::info!("Saved: {}", path_str);

    Ok(path_str)
}

/// Markdown for newest-first `messages`, oldest first; messages without text or media are skipped.
fn render_messages(messages: &[Message]) -> String {
    let mut content = String::new();
    let mut known_senders: HashMap<i64, String> = KNOWN_SENDERS
        .iter()
        .map(|(k, v)| (*k, v.to_string()))
        .collect();

    // Reverse to get oldest first
    for msg in messages.iter().rev() {
        let sender_name = known_senders
            .entry(sender_id(msg.sender()))
            .or_insert_with(|| {
                msg.sender()
                    .and_then(|s| s.name())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "Unknown".to_string())
            })
            .clone();

        let timestamp = crate::chat::message_date(msg)
            .format("%d.%m.%Y %H:%M")
            .to_string();

        // Build text
        let mut text = msg.text().to_string();
        if msg.media().is_some() {
            if text.is_empty() {
                text = "[Media]".to_string();
            } else {
                text.push_str(" [Media]");
            }
        }

        if !text.trim().is_empty() {
            content.push_str(&format!(
                "**{}** ({}):\n{}\n\n",
                sender_name, timestamp, text
            ));
        }
    }

    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("Hello World!"), "Hello_World");
        assert_eq!(sanitize_filename("Тест чат 😀"), "Тест_чат");
        assert_eq!(sanitize_filename("   spaces   "), "spaces");
        assert_eq!(sanitize_filename(""), "unknown_chat");
    }

    // --- group C2 tests ---

    use crate::test_support::{
        chat_peer, message_from_raw, offline_telegram_client, tl_channel, tl_message,
    };
    use grammers_tl_types as tl;

    fn message(client: &Client, id: i32, text: &str, dice: bool) -> Message {
        let media = dice.then(|| {
            tl::types::MessageMediaDice {
                value: 6,
                emoticon: "🎲".to_string(),
                game_outcome: None,
            }
            .into()
        });
        message_from_raw(
            client,
            tl::types::Message {
                id,
                message: text.to_string(),
                media,
                ..tl_message(1_700_000_000 + id * 60)
            },
        )
    }

    #[test]
    fn test_render_messages_oldest_first_with_media_markers() {
        let client = offline_telegram_client();
        let newest_first = [
            message(&client, 4, "", false),
            message(&client, 3, "Roll", true),
            message(&client, 2, "", true),
            message(&client, 1, "Hello", false),
        ];

        assert_eq!(
            render_messages(&newest_first),
            "**Unknown** (14.11.2023 22:14):\nHello\n\n\
             **Unknown** (14.11.2023 22:15):\n[Media]\n\n\
             **Unknown** (14.11.2023 22:16):\nRoll [Media]\n\n"
        );
    }

    #[test]
    fn test_write_chat_markdown_creates_directory_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let chats_dir = dir.path().join("chats");
        let client = offline_telegram_client();

        let path = write_chat_markdown(
            &chats_dir,
            "news",
            "# News\nChat ID: 1\n",
            &[message(&client, 1, "Hello", false)],
        )
        .unwrap();

        assert_eq!(path, chats_dir.join("news.md").to_string_lossy());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# News\nChat ID: 1\nMessages: 1\n\n---\n\n**Unknown** (14.11.2023 22:14):\nHello\n\n"
        );
    }

    #[test]
    fn test_write_chat_markdown_reports_unwritable_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("taken");
        fs::write(&file, "").unwrap();

        let err = write_chat_markdown(&file, "news", "", &[]).expect_err("not a directory");

        assert!(matches!(err, Error::IoError(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_download_chat_reports_unresolvable_chat() {
        let err = download_chat(&offline_telegram_client(), 42, 10)
            .await
            .expect_err("offline client cannot resolve");

        assert!(
            matches!(err, Error::ChatNotFound(ref id) if id == "42"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_fetch_messages_reports_telegram_errors() {
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));

        let err = fetch_messages(&client, &chat, 10)
            .await
            .expect_err("offline client cannot read messages");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }
}
