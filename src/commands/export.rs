//! Export chat command
//!
//! Equivalent to Python's export_chat.py

use crate::history::ChatHistory;
use std::fs::File;
use std::io::Write;

use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};

pub async fn run(username: &str, output: Option<&str>, limit: usize) -> Result<()> {
    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    // Resolve username
    let chat = client
        .lookup_username(username)
        .await?
        .ok_or_else(|| Error::ChatNotFound(format!("Username @{} not found", username)))?;

    let name = match &chat {
        grammers_client::peer::Peer::User(u) => u.full_name(),
        grammers_client::peer::Peer::Group(g) => g.title().unwrap_or("Group").to_string(),
        grammers_client::peer::Peer::Channel(c) => c.title().to_string(),
    };

    println!("Экспортирую чат: {} (@{})", name, username);

    // Collect messages
    let mut messages = Vec::new();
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

    // Create output file
    let output_file = output
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}.md", username));

    let mut file = File::create(&output_file)?;
    writeln!(file, "# Чат с @{}\n", username)?;

    for msg in &messages {
        let timestamp = msg.date().format("%d.%m.%Y %H:%M:%S").to_string();
        let is_outgoing = msg.outgoing();
        let sender = if is_outgoing { "Я" } else { &name };

        let text = msg.text();
        if !text.is_empty() {
            writeln!(file, "{} {}: {}", timestamp, sender, text)?;
        } else if msg.media().is_some() {
            writeln!(file, "{} {}: [Media]", timestamp, sender)?;
        }
    }

    println!(
        "Экспортировано {} сообщений в {}",
        messages.len(),
        output_file
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{download_chat::download_chat, download_user_chat::download_user_chat};
    use crate::history::fixture::{sample, with_history};

    #[tokio::test]
    async fn empty_messages_without_media_leave_no_sender_lines_in_exports() -> Result<()> {
        if !crate::test_support::isolated(&[]) {
            return Ok(());
        }
        drop(crate::session::create_session().await?);
        let mut data = sample().await;
        data.message_mut(5).message.clear();
        data.message_mut(4).message.clear();
        let client = data.client.clone();
        with_history(data, async {
            run("ada", Some("plain.md"), 3).await?;
            let plain = std::fs::read_to_string("plain.md")?;
            assert_eq!(plain.lines().count(), 3); // Heading, separator, one message.
            assert!(plain.contains("Ada: !linear Release"));
            for path in [
                download_chat(&client, 11, 3).await?,
                download_user_chat(&client, "ada", 3).await?,
            ] {
                let markdown = std::fs::read_to_string(path)?;
                assert!(markdown.contains("Messages: 3"));
                assert_eq!(markdown.matches("** (").count(), 1);
                assert!(markdown.contains("!linear Release"));
            }
            Ok(())
        })
        .await
    }
}
