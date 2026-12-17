//! Read chat command - main chat reader with deletion logic
//!
//! Equivalent to Python's read.py

use super::delivery::Delivery;
use crate::history::ChatHistory;
use std::collections::HashSet;

use crate::chat::resolve_chat;
use crate::config::ChatEntity;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::export::{ExportMode, ExportWriter};
use crate::session::{get_client, SessionLock};
use grammers_client::client::UpdatesConfiguration;
use grammers_client::message::Message;
use grammers_client::update::Update;
use grammers_client::Client;
use grammers_session::types::PeerId;
use grammers_session::updates::UpdatesLike;
use tokio::signal;
use tokio::sync::mpsc::UnboundedReceiver;
use tracing::info;

pub async fn run(
    chat_name: &str,
    limit: Option<usize>,
    delete_unengaged: bool,
    watch: bool,
) -> Result<()> {
    let config = Config::new();
    let my_user_id = config.my_user_id;
    let limit = limit.unwrap_or_else(|| config.get_limit());

    println!("LIMIT={}", limit);

    let (primary_entity, fallback_entity) = parse_chat_entity(chat_name, &config);

    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let mut client = get_client().await?;

    // Resolve chat
    let chat = match resolve_chat(&client, &primary_entity).await {
        Ok(chat) => chat,
        Err(err) => {
            if let Some(fallback) = &fallback_entity {
                resolve_chat(&client, fallback).await?
            } else {
                return Err(err);
            }
        }
    };
    let target_peer_id = chat.id();

    info!("Reading messages from: {}", chat_name);

    // Collect messages
    let mut messages: Vec<Message> = Vec::new();
    let mut iter = client.message_history(crate::chat::peer_ref(&chat).await?);

    while let Some(msg) = iter.next().await? {
        messages.push(msg);
        if messages.len() >= limit {
            break;
        }
    }

    // Build set of replied-to message IDs
    let mut replied_to: HashSet<i32> = HashSet::new();
    for msg in &messages {
        if let Some(reply_to) = msg.reply_to_message_id() {
            replied_to.insert(reply_to);
        }
    }

    // Reverse for chronological order
    messages.reverse();

    let mut last_seen_id = 0;

    // Create export writer
    let mut writer = ExportWriter::new(chat_name)?;
    writer.write_header("Что интересно людям в чате. Напиши отчёт с юмором и эмодзи. Вот чат:")?;

    let mut deleted_count = 0;

    for msg in &messages {
        let sender_id = extract_sender_id(msg);
        let sender_name = writer.get_sender_name(sender_id, msg);
        let text = msg.text().to_string();
        // The CLI does not currently load engagement data for exports.
        let (reactions, emojis) = (0i32, String::new());
        last_seen_id = last_seen_id.max(msg.id());

        // Check for Zoom links to delete
        if is_own_zoom_link(sender_id, my_user_id, &text) {
            let timestamp = msg.date().format("%d.%m.%Y %H:%M:%S").to_string();
            println!(
                "!!!DEL-ZOOM!!! {} {}: {} {}",
                timestamp, sender_name, text, reactions
            );
            if let Err(e) = Delivery::Delete(crate::chat::peer_ref(&chat).await?, msg.id())
                .send(&client)
                .await
            {
                eprintln!("Failed to delete message: {}", e);
            } else {
                deleted_count += 1;
            }
            continue;
        }

        // Delete unengaged messages if enabled
        if delete_unengaged
            && sender_id == my_user_id
            && reactions == 0
            && !replied_to.contains(&msg.id())
        {
            let timestamp = msg.date().format("%d.%m.%Y %H:%M:%S").to_string();
            println!(
                "! Неинтересное сообщение, удаляю: {} {}: {}",
                timestamp, sender_name, text
            );
            if let Err(e) = Delivery::Delete(crate::chat::peer_ref(&chat).await?, msg.id())
                .send(&client)
                .await
            {
                eprintln!("Failed to delete message: {}", e);
            } else {
                deleted_count += 1;
            }
            continue;
        }

        if msg.media().is_some() {
            writer.write_media(
                chat_name,
                &sender_name,
                msg,
                reactions,
                &emojis,
                ExportMode::Read,
            )
        } else {
            writer.write_message(&sender_name, &text, &emojis, None, None)
        }?;
    }

    if watch {
        let updates = client.take_updates();
        watch_chat(
            &client,
            updates,
            target_peer_id,
            chat_name,
            &mut writer,
            last_seen_id,
            signal::ctrl_c(),
        )
        .await?;
    }

    writer.finish()?;

    // Session auto-saves with SqliteSession
    info!("Session saved");

    if deleted_count > 0 {
        println!("Удалено сообщений: {}", deleted_count);
    }

    println!("Экспорт завершён: {}.md", chat_name);

    Ok(())
}

fn extract_sender_id(msg: &Message) -> i64 {
    msg.sender()
        .map(|s| match s {
            grammers_client::peer::Peer::User(u) => u.raw.id(),
            grammers_client::peer::Peer::Group(g) => g.raw.id(),
            grammers_client::peer::Peer::Channel(c) => c.raw.id,
        })
        .unwrap_or(0)
}

fn is_own_zoom_link(sender_id: i64, my_user_id: i64, text: &str) -> bool {
    let pattern = std::env::var("ZOOM_URL_PATTERN").unwrap_or_else(|_| "zoom.us".to_string());
    sender_id == my_user_id && text.contains(&pattern)
}

fn session_error(error: Box<dyn std::error::Error + Send + Sync>) -> Error {
    Error::TelegramError(error.to_string())
}

async fn watch_chat(
    client: &Client,
    updates_rx: Option<UnboundedReceiver<UpdatesLike>>,
    target_peer_id: PeerId,
    chat_name: &str,
    writer: &mut ExportWriter,
    mut last_seen_id: i32,
    shutdown: impl std::future::Future,
) -> Result<()> {
    tokio::pin!(shutdown);
    let updates_rx = match updates_rx {
        Some(rx) => rx,
        None => {
            println!("⚠️ Watch режим недоступен: не удалось получить канал обновлений. Попробуйте перезапустить команду.");
            return Ok(());
        }
    };

    let mut updates = client
        .stream_updates(
            updates_rx,
            UpdatesConfiguration {
                catch_up: true,
                ..Default::default()
            },
        )
        .await
        .map_err(session_error)?;

    println!(
        "👀 Watch режим включен для '{}'. Нажмите Ctrl+C для остановки.",
        chat_name
    );

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                println!("\nОстанавливаю watch режим...");
                break;
            }
            update = updates.next() => {
                match update {
                    Ok(Update::NewMessage(msg)) => {
                        if msg.peer_id() != target_peer_id {
                            continue;
                        }

                        let msg_id = msg.id();
                        if msg_id <= last_seen_id {
                            continue;
                        }
                        last_seen_id = msg_id;

                        let sender_id = extract_sender_id(&msg);
                        let sender_name = writer.get_sender_name(sender_id, &msg);
                        let mut text = msg.text().to_string();
                        if text.is_empty() && msg.media().is_some() {
                            text = "[Media]".to_string();
                        }

                        let timestamp = msg.date();
                        writer.write_message(&sender_name, &text, "", Some(timestamp), None)?;

                        println!(
                            "[{}] {}: {}",
                            timestamp.format("%H:%M:%S"),
                            sender_name,
                            text
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("⚠️ Ошибка при получении обновлений: {}", err);
                        break;
                    }
                }
            }
        }
    }

    updates.sync_update_state().await.map_err(session_error)
}

/// Resolve chat input into a ChatEntity and optional fallback.
/// - Config name wins
/// - Numeric strings are treated as channel IDs with group fallback
/// - Otherwise treated as username
fn parse_chat_entity(chat_input: &str, config: &Config) -> (ChatEntity, Option<ChatEntity>) {
    if let Some(entity) = config.get_chat(chat_input) {
        return (entity.clone(), None);
    }

    if let Ok(id) = chat_input.parse::<i64>() {
        return (ChatEntity::Channel(id), Some(ChatEntity::Chat(id)));
    }

    (ChatEntity::username(chat_input), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::isolated;

    #[test]
    fn own_zoom_link_uses_env_pattern() {
        if !isolated(&[("ZOOM_URL_PATTERN", Some("custom.zoom.example"))]) {
            return;
        }

        assert!(is_own_zoom_link(
            10,
            10,
            "https://custom.zoom.example/j/123"
        ));
        assert!(!is_own_zoom_link(
            10,
            11,
            "https://custom.zoom.example/j/123"
        ));
        assert!(!is_own_zoom_link(10, 10, "https://zoom.us/j/123"));
    }

    #[test]
    fn parse_chat_entity_prefers_config() {
        let mut config = Config::new();
        config.chats.clear();
        config
            .chats
            .insert("alpha".into(), ChatEntity::Username("alpha_user".into()));

        let (entity, fallback) = parse_chat_entity("alpha", &config);
        assert!(matches!(entity, ChatEntity::Username(ref s) if s == "alpha_user"));
        assert!(fallback.is_none());
    }

    #[test]
    fn parse_chat_entity_handles_numeric_with_fallback() {
        let mut config = Config::new();
        config.chats.clear();
        let (entity, fallback) = parse_chat_entity("12345", &config);

        assert!(matches!(entity, ChatEntity::Channel(12345)));
        assert!(matches!(fallback, Some(ChatEntity::Chat(12345))));
    }

    #[test]
    fn parse_chat_entity_uses_username_when_not_numeric() {
        let mut config = Config::new();
        config.chats.clear();
        let (entity, fallback) = parse_chat_entity("@user", &config);

        assert!(matches!(entity, ChatEntity::Username(ref s) if s == "user"));
        assert!(fallback.is_none());
    }
}

#[cfg(test)]
mod watch_tests {
    use super::*;
    use crate::history::fixture::sample;
    use grammers_tl_types as tl;
    use std::{fs, time::Duration};
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn test_watch_writes_only_new_messages_from_the_selected_peer() -> anyhow::Result<()> {
        let data = sample().await;
        let target = data.dialogs[1].peer.id();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("watch");
        let mut writer = ExportWriter::new(path.to_str().unwrap())?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // Another chat, an old message, a media message, a duplicate, and text.
        let mut updates: Vec<tl::enums::Update> = [0, 5, 4, 4, 3]
            .iter()
            .enumerate()
            .map(|(i, &index)| {
                tl::types::UpdateNewMessage {
                    message: data.messages[index].raw.clone(),
                    pts: i as i32 + 1,
                    pts_count: 1,
                }
                .into()
            })
            .collect();
        updates.push(
            tl::types::UpdateUserStatus {
                user_id: 11,
                status: tl::enums::UserStatus::Empty,
            }
            .into(),
        );
        tx.send(UpdatesLike::Updates(
            tl::types::Updates {
                updates,
                users: vec![],
                chats: vec![],
                date: chrono::Utc::now().timestamp() as i32,
                seq: 0,
            }
            .into(),
        ))
        .unwrap();
        drop(tx);
        // Keep shutdown pending so the closed updates channel ends the watch.
        let (_stop, shutdown) = oneshot::channel::<()>();
        tokio::time::timeout(
            Duration::from_secs(3),
            watch_chat(
                &data.client,
                Some(rx),
                target,
                "team",
                &mut writer,
                1,
                shutdown,
            ),
        )
        .await??;
        writer.finish()?;
        let output = fs::read_to_string(path.with_extension("md"))?;
        assert_eq!(output.lines().count(), 2, "{output}");
        assert_eq!(output.matches("[Media]").count(), 1);
        assert!(output.contains("Работа с Rust"));
        Ok(())
    }

    #[tokio::test]
    async fn watch_reports_session_errors_on_start_and_shutdown() -> anyhow::Result<()> {
        use grammers_mtsender::SenderPool;
        use grammers_session::storages::SqliteSession;
        use std::sync::Arc;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("watch.session");
        let session = SqliteSession::open(&path).await?;
        let client = Client::new(SenderPool::new(Arc::new(session), 1).handle);
        let db = libsql::Builder::new_local(&path).build().await?.connect()?;
        let target = crate::history::fixture::uncached_dialog(&client).peer;
        let mut writer = ExportWriter::new(dir.path().join("chat").to_str().expect("UTF-8 path"))?;

        // First allow catch-up but reject the checkpoint on shutdown. Then
        // simulate an incomplete session schema on the next startup.
        for (sql, cause) in [
            (
                "CREATE TRIGGER reject_checkpoint BEFORE INSERT ON update_state
              BEGIN SELECT RAISE(ABORT, 'checkpoint rejected'); END",
                "checkpoint rejected",
            ),
            ("DROP TABLE update_state", "no such table: update_state"),
        ] {
            db.execute(sql, ()).await?;
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (stop, shutdown) = oneshot::channel();
            stop.send(()).expect("watcher waiting for shutdown");
            let result = watch_chat(
                &client,
                Some(rx),
                target.id(),
                "chat",
                &mut writer,
                0,
                shutdown,
            )
            .await;
            assert!(
                matches!(&result, Err(Error::TelegramError(e)) if e.contains(cause)),
                "{result:?}"
            );
        }

        // An unavailable cache must be distinguishable from an unknown peer.
        db.execute("DROP TABLE peer_info", ()).await?;
        let result = crate::chat::peer_ref(&target).await;
        assert!(
            matches!(&result, Err(Error::TelegramError(e)) if e.contains("no such table: peer_info")),
            "{result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_watch_handles_missing_receiver_and_shutdown() -> anyhow::Result<()> {
        let data = sample().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("stop");
        let mut writer = ExportWriter::new(path.to_str().unwrap())?;
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for updates in [None, Some(rx)] {
            let (stop, shutdown) = oneshot::channel();
            stop.send(()).expect("watcher waiting for shutdown");
            watch_chat(
                &data.client,
                updates,
                data.dialogs[0].peer.id(),
                "ada",
                &mut writer,
                0,
                shutdown,
            )
            .await?;
        }
        writer.finish()?;
        assert!(fs::read(path.with_extension("md"))?.is_empty());
        Ok(())
    }
}
