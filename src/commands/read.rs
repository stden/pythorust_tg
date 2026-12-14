//! Read chat command - main chat reader with deletion logic
//!
//! Equivalent to Python's read.py

use std::collections::HashSet;

use super::delete_zoom::contains_zoom_link;
use crate::chat::resolve_chat;
use crate::config::ChatEntity;
use crate::config::{Config, MEDIA_REACTION_THRESHOLD};
use crate::error::{Error, Result};
use crate::export::{create_media_dir, ExportWriter};
use crate::session::{get_client, SessionLock, TelegramClient};
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::update::Update;
use grammers_client::Client;
use grammers_mtsender::UpdatesConfiguration;
use grammers_session::types::PeerId;
use tokio::signal;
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
    let chat = resolve_with_fallback(&client, &primary_entity, fallback_entity.as_ref()).await?;
    let target_peer_id = chat.id();

    info!("Reading messages from: {}", chat_name);

    // Collect messages
    let mut messages = crate::chat::fetch_messages(&client, &chat, limit).await?;

    // Reverse for chronological order
    messages.reverse();

    // Create export writer
    let mut writer = ExportWriter::new(chat_name)?;
    writer.write_header("Что интересно людям в чате. Напиши отчёт с юмором и эмодзи. Вот чат:")?;

    let options = ReadOptions {
        chat_name,
        my_user_id,
        delete_unengaged,
        media_downloads: !Config::is_github_actions(),
    };
    let summary = export_messages(&client, &chat, &mut writer, &messages, &options).await?;

    if watch {
        watch_chat(
            &mut client,
            target_peer_id,
            chat_name,
            &mut writer,
            summary.last_seen_id,
        )
        .await?;
    }

    writer.finish()?;

    // Session auto-saves with SqliteSession
    info!("Session saved");

    if summary.deleted_count > 0 {
        println!("Удалено сообщений: {}", summary.deleted_count);
    }

    println!("Экспорт завершён: {}.md", chat_name);

    Ok(())
}

/// Resolve `primary`, trying `fallback` (when given) if that fails.
async fn resolve_with_fallback(
    client: &Client,
    primary: &ChatEntity,
    fallback: Option<&ChatEntity>,
) -> Result<Peer> {
    match (resolve_chat(client, primary).await, fallback) {
        (Ok(chat), _) => Ok(chat),
        (Err(_), Some(fallback)) => resolve_chat(client, fallback).await,
        (Err(err), None) => Err(err),
    }
}

/// Settings `read` applies to every exported message.
struct ReadOptions<'a> {
    chat_name: &'a str,
    my_user_id: i64,
    delete_unengaged: bool,
    /// False on GitHub Actions, where media is never downloaded.
    media_downloads: bool,
}

/// Outcome of [`export_messages`].
struct ExportSummary {
    last_seen_id: i32,
    deleted_count: usize,
}

/// What `read` does with one message.
#[derive(Debug, PartialEq, Eq)]
enum MessageAction {
    /// The user's own Zoom link: delete it.
    DeleteZoom,
    /// The user's own message nobody reacted or replied to: delete it.
    DeleteUnengaged,
    /// Media with enough reactions: export it with a media file path.
    ExportMedia,
    /// Other media: leave it out of the export.
    SkipMedia,
    /// Plain message: export its text.
    Export,
}

/// Export `messages` (oldest first), deleting the user's Zoom links and, when
/// enabled, the user's unengaged messages instead of exporting them.
async fn export_messages(
    client: &Client,
    chat: &Peer,
    writer: &mut ExportWriter,
    messages: &[Message],
    options: &ReadOptions<'_>,
) -> Result<ExportSummary> {
    let replied_to = replied_to_ids(messages);
    let mut summary = ExportSummary {
        last_seen_id: 0,
        deleted_count: 0,
    };

    for msg in messages {
        let sender_id = crate::chat::sender_raw_id(msg);
        let sender_name = writer.get_sender_name(sender_id, msg);
        let text = msg.text().to_string();
        let reactions = crate::reactions::count_reactions(msg);
        let emojis = String::new();
        summary.last_seen_id = summary.last_seen_id.max(msg.id());

        match message_action(msg, sender_id, reactions, options, &replied_to) {
            MessageAction::DeleteZoom => {
                println!(
                    "!!!DEL-ZOOM!!! {} {}: {} {}",
                    deletion_timestamp(msg),
                    sender_name,
                    text,
                    reactions
                );
                if crate::chat::delete_message(client, chat, msg.id()).await? {
                    summary.deleted_count += 1;
                }
            }
            MessageAction::DeleteUnengaged => {
                println!(
                    "! Неинтересное сообщение, удаляю: {} {}: {}",
                    deletion_timestamp(msg),
                    sender_name,
                    text
                );
                if crate::chat::delete_message(client, chat, msg.id()).await? {
                    summary.deleted_count += 1;
                }
            }
            MessageAction::ExportMedia => {
                create_media_dir(options.chat_name)?;
                // Note: actual download would need grammers download implementation
                let file_path = format!("{}/media_{}.bin", options.chat_name, msg.id());
                writer.write_message(
                    &sender_name,
                    &text,
                    &emojis,
                    Some(crate::chat::message_date(msg)),
                    Some(&file_path),
                )?;
            }
            MessageAction::SkipMedia => {}
            MessageAction::Export => {
                writer.write_message(&sender_name, &text, &emojis, None, None)?;
            }
        }
    }

    Ok(summary)
}

/// Ids of messages that some message in `messages` replies to.
fn replied_to_ids(messages: &[Message]) -> HashSet<i32> {
    messages
        .iter()
        .filter_map(|msg| msg.reply_to_message_id())
        .collect()
}

/// How `read` treats `msg`, given its sender id and reaction count.
fn message_action(
    msg: &Message,
    sender_id: i64,
    reactions: i32,
    options: &ReadOptions<'_>,
    replied_to: &HashSet<i32>,
) -> MessageAction {
    let own = sender_id == options.my_user_id;
    if own && contains_zoom_link(msg.text()) {
        return MessageAction::DeleteZoom;
    }
    if options.delete_unengaged && own && reactions == 0 && !replied_to.contains(&msg.id()) {
        return MessageAction::DeleteUnengaged;
    }
    if msg.media().is_none() {
        return MessageAction::Export;
    }
    if reactions >= MEDIA_REACTION_THRESHOLD && options.media_downloads {
        MessageAction::ExportMedia
    } else {
        MessageAction::SkipMedia
    }
}

fn deletion_timestamp(msg: &Message) -> String {
    crate::chat::message_date(msg)
        .format("%d.%m.%Y %H:%M:%S")
        .to_string()
}

async fn watch_chat(
    client: &mut TelegramClient,
    target_peer_id: PeerId,
    chat_name: &str,
    writer: &mut ExportWriter,
    mut last_seen_id: i32,
) -> Result<()> {
    let updates_rx = match client.take_updates() {
        Some(rx) => rx,
        None => {
            println!("⚠️ Watch режим недоступен: не удалось получить канал обновлений. Попробуйте перезапустить команду.");
            return Ok(());
        }
    };

    let mut updates = client
        .stream_updates(updates_rx, UpdatesConfiguration { catch_up: true })
        .await
        .map_err(|error| Error::TelegramError(error.to_string()))?;

    println!(
        "👀 Watch режим включен для '{}'. Нажмите Ctrl+C для остановки.",
        chat_name
    );

    loop {
        tokio::select! {
            _ = signal::ctrl_c() => {
                println!("\nОстанавливаю watch режим...");
                break;
            }
            update = updates.next() => {
                match update {
                    Ok(Update::NewMessage(msg)) => {
                        record_watched_message(writer, &msg, target_peer_id, &mut last_seen_id)?;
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

    updates
        .sync_update_state()
        .await
        .map_err(|error| Error::TelegramError(error.to_string()))?;
    Ok(())
}

/// Export and echo a new message of the watched chat; others and repeats are ignored.
fn record_watched_message(
    writer: &mut ExportWriter,
    msg: &Message,
    target_peer_id: PeerId,
    last_seen_id: &mut i32,
) -> Result<()> {
    if msg.peer_id() != target_peer_id || msg.id() <= *last_seen_id {
        return Ok(());
    }
    *last_seen_id = msg.id();

    let sender_id = crate::chat::sender_raw_id(msg);
    let sender_name = writer.get_sender_name(sender_id, msg);
    let mut text = msg.text().to_string();
    if text.is_empty() && msg.media().is_some() {
        text = "[Media]".to_string();
    }

    let timestamp = crate::chat::message_date(msg);
    writer.write_message(&sender_name, &text, "", Some(timestamp), None)?;

    println!(
        "[{}] {}: {}",
        timestamp.format("%H:%M:%S"),
        sender_name,
        text
    );
    Ok(())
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
    use crate::test_support::{
        chat_peer, dice_media, incoming_text, message_from_raw, offline_telegram_client,
        tl_channel, tl_message, EnvVarGuard,
    };
    use grammers_tl_types as tl;

    const UNKNOWN: &str = "Неизвестный отправитель";

    /// Options for a chat exported to `<dir>/chat.md`; sender ids of test messages are 0.
    fn options(chat_name: &str, my_user_id: i64, delete_unengaged: bool) -> ReadOptions<'_> {
        ReadOptions {
            chat_name,
            my_user_id,
            delete_unengaged,
            media_downloads: true,
        }
    }

    fn raw_message(id: i32, text: &str) -> tl::types::Message {
        tl::types::Message {
            out: false,
            id,
            message: text.to_string(),
            ..tl_message(0)
        }
    }

    fn reply_header(to: i32) -> Option<tl::enums::MessageReplyHeader> {
        Some(
            tl::types::MessageReplyHeader {
                reply_to_scheduled: false,
                forum_topic: false,
                quote: false,
                reply_to_ephemeral: false,
                reply_to_msg_id: Some(to),
                reply_to_peer_id: None,
                reply_from: None,
                reply_media: None,
                reply_to_top_id: None,
                quote_text: None,
                quote_entities: None,
                quote_offset: None,
                todo_item_id: None,
                poll_option: None,
                quote_rich: None,
            }
            .into(),
        )
    }

    fn media_message(client: &Client, id: i32) -> Message {
        message_from_raw(
            client,
            tl::types::Message {
                media: dice_media(),
                ..raw_message(id, "")
            },
        )
    }

    fn chat_name_in(dir: &tempfile::TempDir) -> String {
        dir.path().join("chat").to_string_lossy().into_owned()
    }

    fn exported_lines(chat_name: &str) -> Vec<String> {
        std::fs::read_to_string(format!("{chat_name}.md"))
            .expect("read export")
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn test_message_action_deletes_only_own_zoom_links() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", Some("custom.zoom.example"));
        let client = offline_telegram_client();
        let custom = incoming_text(&client, 1, "https://custom.zoom.example/j/123", 0);
        let default = incoming_text(&client, 2, "https://zoom.us/j/123", 0);
        let none = HashSet::new();

        assert_eq!(
            message_action(&custom, 10, 0, &options("c", 10, false), &none),
            MessageAction::DeleteZoom
        );
        assert_eq!(
            message_action(&custom, 11, 0, &options("c", 10, false), &none),
            MessageAction::Export
        );
        assert_eq!(
            message_action(&default, 10, 0, &options("c", 10, false), &none),
            MessageAction::Export
        );
    }

    #[test]
    fn test_message_action_deletes_own_unengaged_messages_when_enabled() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let msg = incoming_text(&client, 5, "hello", 0);
        let none = HashSet::new();
        let replied = HashSet::from([5]);
        let enabled = options("c", 10, true);

        assert_eq!(
            message_action(&msg, 10, 0, &enabled, &none),
            MessageAction::DeleteUnengaged
        );
        assert_eq!(
            message_action(&msg, 10, 0, &enabled, &replied),
            MessageAction::Export
        );
        assert_eq!(
            message_action(&msg, 10, 2, &enabled, &none),
            MessageAction::Export
        );
        assert_eq!(
            message_action(&msg, 11, 0, &enabled, &none),
            MessageAction::Export
        );
        assert_eq!(
            message_action(&msg, 10, 0, &options("c", 10, false), &none),
            MessageAction::Export
        );
    }

    #[test]
    fn test_message_action_exports_media_only_with_enough_reactions() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let media = media_message(&client, 3);
        let none = HashSet::new();
        let ci = ReadOptions {
            media_downloads: false,
            ..options("c", 10, false)
        };

        assert_eq!(
            message_action(
                &media,
                11,
                MEDIA_REACTION_THRESHOLD,
                &options("c", 10, false),
                &none
            ),
            MessageAction::ExportMedia
        );
        assert_eq!(
            message_action(&media, 11, MEDIA_REACTION_THRESHOLD, &ci, &none),
            MessageAction::SkipMedia
        );
        assert_eq!(
            message_action(
                &media,
                11,
                MEDIA_REACTION_THRESHOLD - 1,
                &options("c", 10, false),
                &none
            ),
            MessageAction::SkipMedia
        );
    }

    #[test]
    fn test_replied_to_ids_collects_reply_targets() {
        let client = offline_telegram_client();
        let messages = vec![
            message_from_raw(
                &client,
                tl::types::Message {
                    reply_to: reply_header(1),
                    ..raw_message(2, "re: one")
                },
            ),
            incoming_text(&client, 3, "plain", 0),
            message_from_raw(
                &client,
                tl::types::Message {
                    reply_to: reply_header(2),
                    ..raw_message(4, "re: two")
                },
            ),
        ];

        assert_eq!(replied_to_ids(&messages), HashSet::from([1, 2]));
    }

    #[tokio::test]
    async fn test_export_messages_writes_text_and_skips_low_engagement_media() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = chat_name_in(&dir);
        let mut writer = ExportWriter::new(&chat_name).expect("writer");
        let messages = vec![
            incoming_text(&client, 1, "first", 0),
            media_message(&client, 2),
            incoming_text(&client, 3, "someone else's https://zoom.us/j/1", 0),
        ];

        // Test messages have sender id 0, so user 99 owns none of them.
        let summary = export_messages(
            &client,
            &chat,
            &mut writer,
            &messages,
            &options(&chat_name, 99, true),
        )
        .await
        .expect("export");
        writer.finish().expect("finish");

        assert_eq!(summary.last_seen_id, 3);
        assert_eq!(summary.deleted_count, 0);
        assert_eq!(
            exported_lines(&chat_name),
            vec![
                format!("{UNKNOWN}: first"),
                format!("{UNKNOWN}: someone else's https://zoom.us/j/1"),
            ]
        );
    }

    #[tokio::test]
    async fn test_export_messages_leaves_out_messages_it_tries_to_delete() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = chat_name_in(&dir);
        let mut writer = ExportWriter::new(&chat_name).expect("writer");
        let messages = vec![
            incoming_text(&client, 1, "kept: somebody replied", 0),
            message_from_raw(
                &client,
                tl::types::Message {
                    reply_to: reply_header(1),
                    ..raw_message(2, "unengaged reply")
                },
            ),
            incoming_text(&client, 3, "join https://zoom.us/j/1", 0),
        ];

        // Sender id 0 is "me" here; the offline client refuses every deletion.
        let summary = export_messages(
            &client,
            &chat,
            &mut writer,
            &messages,
            &options(&chat_name, 0, true),
        )
        .await
        .expect("export");
        writer.finish().expect("finish");

        assert_eq!(summary.last_seen_id, 3);
        assert_eq!(summary.deleted_count, 0);
        assert_eq!(
            exported_lines(&chat_name),
            vec![format!("{UNKNOWN}: kept: somebody replied")]
        );
    }

    #[tokio::test]
    async fn test_export_messages_fails_without_chat_reference() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let uncached = chat_peer(
            &client,
            tl::types::Channel {
                access_hash: None,
                ..tl_channel(1, "News")
            },
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = chat_name_in(&dir);
        let mut writer = ExportWriter::new(&chat_name).expect("writer");
        let messages = vec![incoming_text(&client, 1, "https://zoom.us/j/1", 0)];

        let result = export_messages(
            &client,
            &uncached,
            &mut writer,
            &messages,
            &options(&chat_name, 0, false),
        )
        .await;

        assert!(matches!(result, Err(Error::TelegramError(_))));
    }

    fn with_reactions(id: i32, text: &str, count: i32) -> tl::types::Message {
        tl::types::Message {
            reactions: Some(
                tl::types::MessageReactions {
                    min: false,
                    can_see_list: false,
                    reactions_as_tags: false,
                    results: vec![tl::types::ReactionCount {
                        chosen_order: None,
                        reaction: tl::types::ReactionEmoji {
                            emoticon: "👍".into(),
                        }
                        .into(),
                        count,
                    }
                    .into()],
                    recent_reactions: None,
                    top_reactors: None,
                }
                .into(),
            ),
            ..raw_message(id, text)
        }
    }

    #[tokio::test]
    async fn test_export_messages_keeps_own_messages_that_have_reactions() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = chat_name_in(&dir);
        let mut writer = ExportWriter::new(&chat_name).expect("writer");
        let messages = vec![message_from_raw(
            &client,
            with_reactions(1, "liked by three", 3),
        )];

        // Sender id 0 is "me": a message with reactions is engaged, so it stays.
        let summary = export_messages(
            &client,
            &chat,
            &mut writer,
            &messages,
            &options(&chat_name, 0, true),
        )
        .await
        .expect("export");
        writer.finish().expect("finish");

        assert_eq!(summary.deleted_count, 0);
        assert_eq!(
            exported_lines(&chat_name),
            vec![format!("{UNKNOWN}: liked by three")]
        );
    }

    #[tokio::test]
    async fn test_export_messages_exports_highly_reacted_media_with_file_path() {
        let _pattern = EnvVarGuard::set("ZOOM_URL_PATTERN", None);
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = chat_name_in(&dir);
        let mut writer = ExportWriter::new(&chat_name).expect("writer");
        let raw = tl::types::Message {
            media: dice_media(),
            ..with_reactions(4, "", MEDIA_REACTION_THRESHOLD)
        };

        export_messages(
            &client,
            &chat,
            &mut writer,
            &[message_from_raw(&client, raw)],
            &options(&chat_name, 99, false),
        )
        .await
        .expect("export");
        writer.finish().expect("finish");

        let lines = exported_lines(&chat_name);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(&format!("01.01.1970 00:00:00 {UNKNOWN}:")));
        assert!(lines[0].ends_with(&format!("{chat_name}/media_4.bin")));
        assert!(std::path::Path::new(&chat_name).is_dir());
    }

    #[test]
    fn test_record_watched_message_writes_new_messages_of_target_chat() {
        let client = offline_telegram_client();
        let dir = tempfile::tempdir().expect("tempdir");
        let chat_name = chat_name_in(&dir);
        let mut writer = ExportWriter::new(&chat_name).expect("writer");
        // Test messages live in the private chat with user 1.
        let target = PeerId::user_unchecked(1);
        let mut last_seen = 5;

        for msg in [
            incoming_text(&client, 6, "new", 0),
            incoming_text(&client, 6, "repeat", 0),
            incoming_text(&client, 4, "old", 0),
            media_message(&client, 7),
        ] {
            record_watched_message(&mut writer, &msg, target, &mut last_seen).expect("record");
        }
        record_watched_message(
            &mut writer,
            &incoming_text(&client, 9, "other chat", 0),
            PeerId::user_unchecked(2),
            &mut last_seen,
        )
        .expect("record");
        writer.finish().expect("finish");

        assert_eq!(last_seen, 7);
        assert_eq!(
            exported_lines(&chat_name),
            vec![format!("{UNKNOWN}: new"), format!("{UNKNOWN}: [Media]")]
        );
    }

    #[tokio::test]
    async fn test_resolve_with_fallback_offline_reports_last_error() {
        let client = offline_telegram_client();
        let primary = ChatEntity::Channel(1);
        let fallback = ChatEntity::Chat(1);

        let without = resolve_with_fallback(&client, &primary, None).await;
        let with = resolve_with_fallback(&client, &primary, Some(&fallback)).await;

        assert!(matches!(without, Err(Error::TelegramError(_))));
        assert!(matches!(with, Err(Error::TelegramError(_))));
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
