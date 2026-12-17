//! Get active chats command
//!
//! Equivalent to Python's get_active_chats.py

use crate::error::Result;
use crate::history::ChatHistory;
use crate::session::{get_client, SessionLock};
use chrono::{DateTime, Utc};
use grammers_client::peer::Peer;

#[derive(Debug)]
struct ChatInfo {
    title: String,
    id: i64,
    last_message: DateTime<Utc>,
    unread: i32,
    chat_type: String,
}

async fn fetch_activity(client: &grammers_client::Client) -> Result<Vec<ChatInfo>> {
    let mut chat_activity: Vec<ChatInfo> = Vec::new();
    let mut dialogs = client.dialog_history();

    let mut count = 0;
    while let Some(dialog) = dialogs.next().await.transpose() {
        let dialog = dialog?;

        let chat = &dialog.peer;
        let details = match chat {
            Peer::Channel(c) => Some((c.title(), c.raw.id, "channel")),
            Peer::Group(g) => Some((g.title().unwrap_or("Group"), g.raw.id(), "group")),
            Peer::User(_) => None,
        };
        if let Some((title, id, chat_type)) = details {
            let mut messages = client.message_history(crate::chat::peer_ref(chat).await?);
            if let Some(msg) = messages.next().await? {
                chat_activity.push(ChatInfo {
                    title: title.to_string(),
                    id,
                    last_message: msg.date(),
                    unread: 0,
                    chat_type: chat_type.to_string(),
                });
            }
        }

        count += 1;
        if count >= 50 {
            break;
        }
    }

    // Sort by last message date (newest first)
    chat_activity.sort_by_key(|c| std::cmp::Reverse(c.last_message));
    Ok(chat_activity)
}

pub async fn run(limit: usize) -> Result<()> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;
    let chat_activity = fetch_activity(&client).await?;
    println!("Наиболее активные чаты:\n");

    for (i, chat) in chat_activity.iter().take(limit).enumerate() {
        println!("{}. {}", i + 1, chat.title);
        println!(
            "   ID: {} | Тип: {} | Непрочитано: {}",
            chat.id, chat.chat_type, chat.unread
        );
        println!(
            "   Последнее сообщение: {}",
            chat.last_message.format("%d.%m.%Y %H:%M")
        );
        println!();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::fixture::{sample, uncached_dialog, with_history};

    #[tokio::test]
    async fn test_activity_excludes_empty_chats_and_stops_after_fifty_dialogs() -> Result<()> {
        let mut history = sample().await;
        let client = history.client.clone();
        let mut empty = history.dialogs[1].clone();
        empty.peer = Peer::from_raw(
            &client,
            grammers_tl_types::types::ChatForbidden {
                id: 44,
                title: "Empty".into(),
            }
            .into(),
        );
        // The group is dialog 50. The newer channel at position 51 must be ignored.
        history.dialogs.splice(
            ..1,
            std::iter::once(empty).chain(std::iter::repeat_n(uncached_dialog(&client), 48)),
        );
        let active = with_history(history, fetch_activity(&client)).await?;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, 22);
        assert_eq!(active[0].title, "Team");
        Ok(())
    }
}
