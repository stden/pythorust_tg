//! Export chat command
//!
//! Equivalent to Python's export_chat.py

use std::fs::File;
use std::io::Write;

use crate::chat::{fetch_messages, peer_title, resolve_chat};
use crate::config::ChatEntity;
use crate::error::Result;
use crate::session::{get_client, SessionLock};
use grammers_client::message::Message;

pub async fn run(username: &str, output: Option<&str>, limit: usize) -> Result<()> {
    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    // Resolve username
    let chat = resolve_chat(&client, &ChatEntity::Username(username.to_string())).await?;
    let name = peer_title(&chat);

    println!("Экспортирую чат: {} (@{})", name, username);

    let mut messages = fetch_messages(&client, &chat, limit).await?;

    // Reverse for chronological order
    messages.reverse();

    // Create output file
    let output_file = output_file_name(output, username);
    let mut file = File::create(&output_file)?;
    write_chat(&mut file, username, &name, &messages)?;

    println!(
        "Экспортировано {} сообщений в {}",
        messages.len(),
        output_file
    );

    Ok(())
}

/// `output` when given, else `<username>.md`.
fn output_file_name(output: Option<&str>, username: &str) -> String {
    output
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}.md", username))
}

/// Markdown export: a header, then one line per text or media message.
///
/// The user's own messages are signed "Я", the others with the chat `name`.
fn write_chat(
    out: &mut impl Write,
    username: &str,
    name: &str,
    messages: &[Message],
) -> Result<()> {
    writeln!(out, "# Чат с @{}\n", username)?;

    for msg in messages {
        let timestamp = crate::chat::message_date(msg)
            .format("%d.%m.%Y %H:%M:%S")
            .to_string();
        let sender = if msg.outgoing() { "Я" } else { name };

        let text = msg.text();
        if !text.is_empty() {
            writeln!(out, "{} {}: {}", timestamp, sender, text)?;
        } else if msg.media().is_some() {
            writeln!(out, "{} {}: [Media]", timestamp, sender)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        dice_media, incoming_text, message_from_raw, offline_telegram_client, tl_message,
    };
    use grammers_tl_types as tl;

    #[test]
    fn test_output_file_name_defaults_to_username() {
        assert_eq!(output_file_name(Some("out/chat.md"), "ann"), "out/chat.md");
        assert_eq!(output_file_name(None, "ann"), "ann.md");
    }

    #[test]
    fn test_write_chat_signs_messages_and_marks_media() {
        let client = offline_telegram_client();
        let messages = vec![
            message_from_raw(
                &client,
                tl::types::Message {
                    message: "hi Ann".to_string(),
                    ..tl_message(0)
                },
            ),
            incoming_text(&client, 2, "hello", 60),
            message_from_raw(
                &client,
                tl::types::Message {
                    out: false,
                    media: dice_media(),
                    ..tl_message(120)
                },
            ),
            incoming_text(&client, 4, "", 180),
        ];
        let mut out = Vec::new();

        write_chat(&mut out, "ann", "Ann Lee", &messages).expect("write");

        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "# Чат с @ann\n\n\
             01.01.1970 00:00:00 Я: hi Ann\n\
             01.01.1970 00:01:00 Ann Lee: hello\n\
             01.01.1970 00:02:00 Ann Lee: [Media]\n"
        );
    }

    #[test]
    fn test_write_chat_reports_write_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat.md");
        std::fs::write(&path, "").expect("create file");
        let mut read_only = File::open(&path).expect("open read-only");

        assert!(write_chat(&mut read_only, "ann", "Ann", &[]).is_err());
    }
}
