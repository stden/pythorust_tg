//! Delete Zoom messages command
//!
//! Equivalent to Python's delete_zoom_messages.py

use crate::chat::{delete_message, fetch_messages, peer_title, resolve_chat};
use crate::config::ChatEntity;
use crate::error::Result;
use crate::session::{get_client, SessionLock};
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::Client;

const ZOOM_URL_PATTERN: &str = "zoom.us";

pub(super) fn contains_zoom_link(text: &str) -> bool {
    let pattern =
        std::env::var("ZOOM_URL_PATTERN").unwrap_or_else(|_| ZOOM_URL_PATTERN.to_string());
    text.contains(&pattern)
}

fn preview_text(text: &str, max_chars: usize) -> String {
    let mut preview: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        preview.push_str("...");
    }
    preview
}

pub async fn run(username: &str, limit: usize) -> Result<()> {
    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    // Resolve username
    let chat = resolve_chat(&client, &ChatEntity::Username(username.to_string())).await?;
    let name = peer_title(&chat);

    println!("Поиск сообщений с Zoom ссылками в чате с @{}", username);

    let messages = fetch_messages(&client, &chat, limit).await?;
    let deleted_count = delete_zoom_messages(&client, &chat, &name, &messages).await?;

    println!("\nУдалено {} сообщений с Zoom ссылками", deleted_count);

    Ok(())
}

/// Delete every message with a Zoom link, printing each one first.
///
/// Returns how many messages Telegram actually deleted.
async fn delete_zoom_messages(
    client: &Client,
    chat: &Peer,
    name: &str,
    messages: &[Message],
) -> Result<usize> {
    let mut deleted_count = 0;
    for msg in messages.iter().filter(|msg| contains_zoom_link(msg.text())) {
        println!("{}", deletion_line(msg, name));
        // Delete message for both users (revoke)
        if delete_message(client, chat, msg.id()).await? {
            deleted_count += 1;
        }
    }
    Ok(deleted_count)
}

/// Log line for a message about to be deleted; the user's own messages are signed "Я".
fn deletion_line(msg: &Message, name: &str) -> String {
    let timestamp = crate::chat::message_date(msg).format("%d.%m.%Y %H:%M:%S");
    let sender = if msg.outgoing() { "Я" } else { name };
    format!(
        "Удаляю: {} {}: {}",
        timestamp,
        sender,
        preview_text(msg.text(), 50)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        chat_peer, incoming_text, message_from_raw, offline_telegram_client, tl_channel,
        tl_message, EnvVarGuard,
    };
    use grammers_tl_types as tl;

    #[test]
    fn test_deletion_line_signs_own_messages_and_truncates() {
        let client = offline_telegram_client();
        let own = message_from_raw(
            &client,
            tl::types::Message {
                message: format!("{} zoom.us", "x".repeat(60)),
                ..tl_message(0)
            },
        );
        let theirs = incoming_text(&client, 2, "join zoom.us/j/1", 60);

        assert_eq!(
            deletion_line(&own, "Ann"),
            format!("Удаляю: 01.01.1970 00:00:00 Я: {}...", "x".repeat(50))
        );
        assert_eq!(
            deletion_line(&theirs, "Ann"),
            "Удаляю: 01.01.1970 00:01:00 Ann: join zoom.us/j/1"
        );
    }

    #[tokio::test]
    async fn test_delete_zoom_messages_counts_only_confirmed_deletions() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));
        let messages = vec![
            incoming_text(&client, 1, "https://zoom.us/j/1", 0),
            incoming_text(&client, 2, "no link here", 0),
        ];

        // The offline client refuses the deletion, so nothing counts as deleted.
        let deleted = delete_zoom_messages(&client, &chat, "Ann", &messages).await;

        assert!(matches!(deleted, Ok(0)));
    }

    #[tokio::test]
    async fn test_delete_zoom_messages_without_links_never_touches_chat() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        // No cached reference: any deletion attempt would fail with an error.
        let uncached = chat_peer(
            &client,
            tl::types::Channel {
                access_hash: None,
                ..tl_channel(1, "News")
            },
        );
        let messages = vec![incoming_text(&client, 1, "no link here", 0)];

        let deleted = delete_zoom_messages(&client, &uncached, "Ann", &messages).await;

        assert!(matches!(deleted, Ok(0)));
        let with_link = vec![incoming_text(&client, 2, "zoom.us/j/9", 0)];
        assert!(delete_zoom_messages(&client, &uncached, "Ann", &with_link)
            .await
            .is_err());
    }

    #[test]
    fn contains_zoom_link_detects_zoom_urls() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        assert!(contains_zoom_link("Join: https://us06web.zoom.us/j/123"));
        assert!(!contains_zoom_link("https://example.com/zoom"));
    }

    #[test]
    fn contains_zoom_link_uses_env_pattern() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", Some("custom.zoom.example"));

        assert!(contains_zoom_link(
            "Join: https://custom.zoom.example/j/123"
        ));
        assert!(!contains_zoom_link("Join: https://us06web.zoom.us/j/123"));
    }

    #[test]
    fn preview_text_returns_full_text_when_short() {
        assert_eq!(preview_text("hello", 50), "hello");
    }

    #[test]
    fn preview_text_truncates_and_adds_ellipsis() {
        let text = "a".repeat(60);
        let preview = preview_text(&text, 50);
        assert_eq!(preview, format!("{}...", "a".repeat(50)));
    }

    #[test]
    fn preview_text_handles_unicode_safely() {
        let text = "Привет".repeat(20);
        let preview = preview_text(&text, 50);
        assert!(preview.ends_with("..."));
        assert!(preview.len() > 50);
    }
}
