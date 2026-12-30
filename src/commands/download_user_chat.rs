//! Download chat with a user by username.

use std::path::Path;

use grammers_client::Client;
use regex::Regex;

use super::download_chat::{fetch_messages, write_chat_markdown, CHATS_DIR};
use crate::error::{Error, Result};

/// Sanitize to safe filename.
fn sanitize_filename(name: &str) -> String {
    let re = Regex::new(r"[^\w\s\-]").unwrap();
    let cleaned = re.replace_all(name, "");
    let re_spaces = Regex::new(r"\s+").unwrap();
    let result = re_spaces.replace_all(cleaned.trim(), "_");
    let truncated: String = result.chars().take(50).collect();
    if truncated.is_empty() {
        "unknown".to_string()
    } else {
        truncated
    }
}

/// Download chat messages with a user by username.
pub async fn download_user_chat(client: &Client, username: &str, limit: usize) -> Result<String> {
    let username = username.trim_start_matches('@');
    tracing::info!("Connecting to @{}...", username);

    let chat = client
        .resolve_username(username)
        .await?
        .ok_or_else(|| Error::ChatNotFound(username.to_string()))?;

    let display_name = chat.name().unwrap_or("Unknown");
    let filename = sanitize_filename(username);
    tracing::info!("User: {} (@{}) -> {}.md", display_name, username, filename);

    let messages = fetch_messages(client, &chat, limit).await?;
    let header = format!("# Chat with {}\nUsername: @{}\n", display_name, username);
    write_chat_markdown(Path::new(CHATS_DIR), &filename, &header, &messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("@exampleuser"), "exampleuser");
        assert_eq!(sanitize_filename("some user"), "some_user");
        assert_eq!(sanitize_filename(""), "unknown");
    }

    // --- group C2 tests ---

    #[tokio::test]
    async fn test_download_user_chat_reports_resolve_errors() {
        let client = crate::test_support::offline_telegram_client();

        let err = download_user_chat(&client, "@someone", 10)
            .await
            .expect_err("offline client cannot resolve");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }
}
