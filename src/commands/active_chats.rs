//! Get active chats command
//!
//! Equivalent to Python's get_active_chats.py

use crate::error::Result;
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

pub async fn run(limit: usize) -> Result<()> {
    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    let mut chat_activity: Vec<ChatInfo> = Vec::new();
    let mut dialogs = client.iter_dialogs();

    let mut count = 0;
    while let Some(dialog) = dialogs.next().await.transpose() {
        let dialog = dialog.map_err(|e| crate::error::Error::TelegramError(e.to_string()))?;

        // dialog.peer is the chat in grammers 0.8
        let chat = &dialog.peer;
        if let Some(chat_type) = listed_chat_type(chat) {
            // Get latest message date
            let mut messages = client.iter_messages(crate::chat::peer_ref(chat).await?);
            if let Some(msg) = messages.next().await.transpose() {
                let msg = msg.map_err(|e| crate::error::Error::TelegramError(e.to_string()))?;

                chat_activity.push(ChatInfo {
                    title: crate::chat::peer_title(chat),
                    id: crate::chat::peer_raw_id(chat),
                    last_message: crate::chat::message_date(&msg),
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

    print!("{}", activity_report(chat_activity, limit));

    Ok(())
}

/// "channel" or "group" for chats worth listing; `None` for users and communities.
fn listed_chat_type(chat: &Peer) -> Option<&'static str> {
    match chat {
        Peer::Channel(_) => Some("channel"),
        Peer::Group(_) => Some("group"),
        Peer::User(_) | Peer::Community(_) => None,
    }
}

/// The `limit` most recently active chats, newest first, as printed by [`run`].
fn activity_report(mut chats: Vec<ChatInfo>, limit: usize) -> String {
    // Sort by last message date (newest first)
    chats.sort_by_key(|c| std::cmp::Reverse(c.last_message));

    let mut report = String::from("Наиболее активные чаты:\n\n");
    for (i, chat) in chats.iter().take(limit).enumerate() {
        report.push_str(&format!("{}. {}\n", i + 1, chat.title));
        report.push_str(&format!(
            "   ID: {} | Тип: {} | Непрочитано: {}\n",
            chat.id, chat.chat_type, chat.unread
        ));
        report.push_str(&format!(
            "   Последнее сообщение: {}\n",
            chat.last_message.format("%d.%m.%Y %H:%M")
        ));
        report.push('\n');
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        chat_peer, offline_telegram_client, tl_channel, tl_chat, tl_user, user_peer,
    };
    use chrono::TimeZone;

    fn chat(title: &str, id: i64, day: u32) -> ChatInfo {
        ChatInfo {
            title: title.to_string(),
            id,
            last_message: Utc
                .with_ymd_and_hms(2024, 3, day, 12, 0, 0)
                .single()
                .expect("valid date"),
            unread: 0,
            chat_type: "group".to_string(),
        }
    }

    #[test]
    fn test_listed_chat_type_keeps_channels_and_groups() {
        let client = offline_telegram_client();
        let community = chat_peer(
            &client,
            grammers_tl_types::types::CommunityForbidden {
                id: 4,
                access_hash: Some(1),
                title: "Club".to_string(),
            },
        );

        assert_eq!(
            listed_chat_type(&chat_peer(&client, tl_channel(1, "News"))),
            Some("channel")
        );
        assert_eq!(
            listed_chat_type(&chat_peer(&client, tl_chat(2, "Family"))),
            Some("group")
        );
        assert_eq!(listed_chat_type(&user_peer(&client, tl_user(3))), None);
        assert_eq!(listed_chat_type(&community), None);
    }

    #[test]
    fn test_activity_report_lists_newest_chats_up_to_limit() {
        let chats = vec![
            chat("Old", 1, 1),
            chat("Newest", 3, 9),
            chat("Middle", 2, 5),
        ];

        let report = activity_report(chats, 2);

        assert_eq!(
            report,
            "Наиболее активные чаты:\n\n\
             1. Newest\n\
             \x20  ID: 3 | Тип: group | Непрочитано: 0\n\
             \x20  Последнее сообщение: 09.03.2024 12:00\n\
             \n\
             2. Middle\n\
             \x20  ID: 2 | Тип: group | Непрочитано: 0\n\
             \x20  Последнее сообщение: 05.03.2024 12:00\n\
             \n"
        );
    }

    #[test]
    fn test_activity_report_without_chats_prints_only_header() {
        assert_eq!(
            activity_report(Vec::new(), 10),
            "Наиболее активные чаты:\n\n"
        );
    }
}
