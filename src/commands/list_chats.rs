//! List chats command
//!
//! Equivalent to Python's list_chats.py

use std::fs::{self, File};
use std::io::ErrorKind;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures::stream::{self, StreamExt};
use grammers_client::peer::Dialog;
use grammers_client::peer::Peer;
use serde::{Deserialize, Serialize};

use super::peer_info::extract_unread_count;
use crate::chat::{peer_raw_id, peer_title};

const DEFAULT_CACHE_TTL_SECS: u64 = 300; // 5 minutes
const DEFAULT_PARALLEL_FETCH: usize = 8;
const DEFAULT_MAX_DIALOGS: usize = 200;
const DEFAULT_CACHE_PATH: &str = ".cache/list_chats_cache.json";
const YAML_PATH: &str = "chats.yml";

/// One listed chat; also the on-disk cache entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ChatInfo {
    pub(super) title: String,
    pub(super) id: i64,
    pub(super) last_message: DateTime<Utc>,
    pub(super) unread: i32,
    pub(super) chat_type: String,
}

/// Filter for chat types
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ChatFilter {
    All,
    Users,
    Groups,
    Channels,
}

impl ChatFilter {
    fn matches(&self, chat_type: &str) -> bool {
        match self {
            ChatFilter::All => true,
            ChatFilter::Users => chat_type == "user",
            ChatFilter::Groups => chat_type == "group",
            ChatFilter::Channels => chat_type == "channel",
        }
    }
}

#[derive(Debug)]
struct ListChatsSettings {
    cache_enabled: bool,
    cache_path: PathBuf,
    cache_ttl: Duration,
    parallel_fetch: usize,
    max_dialogs: usize,
}

impl ListChatsSettings {
    fn from_env() -> Self {
        Self {
            cache_enabled: !env_flag("LIST_CHATS_DISABLE_CACHE"),
            cache_path: std::env::var("LIST_CHATS_CACHE_PATH")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(DEFAULT_CACHE_PATH)),
            cache_ttl: parse_env_duration("LIST_CHATS_CACHE_TTL_SECS", DEFAULT_CACHE_TTL_SECS),
            parallel_fetch: parse_env_usize("LIST_CHATS_PARALLEL", DEFAULT_PARALLEL_FETCH, 1),
            max_dialogs: parse_env_usize("LIST_CHATS_MAX_DIALOGS", DEFAULT_MAX_DIALOGS, 1),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct DialogCacheFile {
    generated_at: DateTime<Utc>,
    chats: Vec<ChatInfo>,
}

#[derive(Debug)]
struct CachedDialogs {
    generated_at: DateTime<Utc>,
    chats: Vec<ChatInfo>,
}

#[derive(Debug, Clone)]
struct PendingChat {
    title: String,
    id: i64,
    unread: i32,
    chat_type: String,
    peer: Peer,
}

pub async fn run(limit: usize) -> Result<()> {
    run_with_filter(limit, ChatFilter::All).await
}

/// Run with specific chat type filter
pub async fn run_with_filter(limit: usize, filter: ChatFilter) -> Result<()> {
    let settings = ListChatsSettings::from_env();

    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    let chats = load_or_fetch_chats(&client, &settings).await?;
    let chat_activity = newest_first(filter_chats(chats, filter));

    print!("{}", render_top_chats(&chat_activity, limit));
    write_yaml(Path::new(YAML_PATH), &chat_activity)?;

    println!(
        "\nИнформация сохранена в {} ({} чатов)",
        YAML_PATH,
        chat_activity.len()
    );

    Ok(())
}

/// Dialogs from a fresh cache, or fetched from Telegram (and cached) otherwise.
async fn load_or_fetch_chats(
    client: &grammers_client::Client,
    settings: &ListChatsSettings,
) -> Result<Vec<ChatInfo>> {
    if let Some(cache) = fresh_cache(settings) {
        return Ok(cache.chats);
    }

    let fresh_dialogs =
        fetch_dialogs(client, settings.max_dialogs, settings.parallel_fetch).await?;
    if settings.cache_enabled {
        if let Err(err) = save_cache(&settings.cache_path, &fresh_dialogs) {
            eprintln!("Не удалось сохранить кэш диалогов: {}", err);
        }
    }
    Ok(fresh_dialogs)
}

/// Cached dialogs that are still fresh; a cache that cannot be read is reported and skipped.
fn fresh_cache(settings: &ListChatsSettings) -> Option<CachedDialogs> {
    if !settings.cache_enabled {
        return None;
    }

    match load_cache(&settings.cache_path, settings.cache_ttl) {
        Ok(Some(cache)) => {
            let age = Utc::now() - cache.generated_at;
            println!(
                "Использую кэш диалогов ({} сек назад, {} чатов)",
                age.num_seconds(),
                cache.chats.len()
            );
            Some(cache)
        }
        Ok(None) => None,
        Err(err) => {
            eprintln!("Не удалось прочитать кэш диалогов: {}", err);
            None
        }
    }
}

/// Sort by last message date, newest first.
pub(super) fn newest_first(mut chats: Vec<ChatInfo>) -> Vec<ChatInfo> {
    chats.sort_by_key(|c| std::cmp::Reverse(c.last_message));
    chats
}

/// Console listing of the first `limit` chats.
pub(super) fn render_top_chats(chats: &[ChatInfo], limit: usize) -> String {
    let mut out = String::from("Наиболее активные чаты:\n\n");

    for (i, chat) in chats.iter().take(limit).enumerate() {
        out.push_str(&format!("{}. {}\n", i + 1, chat.title));
        out.push_str(&format!(
            "   ID: {} | Тип: {} | Непрочитано: {}\n",
            chat.id, chat.chat_type, chat.unread
        ));
        out.push_str(&format!(
            "   Последнее сообщение: {}\n\n",
            chat.last_message.format("%d.%m.%Y %H:%M")
        ));
    }

    out
}

fn filter_chats(chats: Vec<ChatInfo>, filter: ChatFilter) -> Vec<ChatInfo> {
    chats
        .into_iter()
        .filter(|chat| filter.matches(&chat.chat_type))
        .collect()
}

fn load_cache(path: &Path, ttl: Duration) -> Result<Option<CachedDialogs>> {
    let data = match fs::read_to_string(path) {
        Ok(data) => data,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::IoError(err)),
    };

    let parsed: DialogCacheFile =
        serde_json::from_str(&data).map_err(|e| Error::SerializationError(e.to_string()))?;

    let ttl = ChronoDuration::from_std(ttl).unwrap_or_else(|_| ChronoDuration::seconds(0));
    if Utc::now() - parsed.generated_at > ttl {
        return Ok(None);
    }

    Ok(Some(CachedDialogs {
        generated_at: parsed.generated_at,
        chats: parsed.chats,
    }))
}

fn save_cache(path: &Path, chats: &[ChatInfo]) -> Result<()> {
    if chats.is_empty() {
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let payload = DialogCacheFile {
        generated_at: Utc::now(),
        chats: chats.to_vec(),
    };

    let serialized = serde_json::to_string_pretty(&payload)
        .map_err(|e| Error::SerializationError(e.to_string()))?;

    fs::write(path, serialized)?;
    Ok(())
}

fn parse_env_usize(key: &str, default: usize, min: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value >= min)
        .unwrap_or(default)
}

fn parse_env_duration(key: &str, default_secs: u64) -> Duration {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(default_secs))
}

fn env_flag(key: &str) -> bool {
    matches!(std::env::var(key), Ok(v) if v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Scan up to `max_dialogs` user, group and channel dialogs (bots and communities
/// are skipped), fetching missing last messages with `parallel_fetch` requests at a time.
pub(super) async fn fetch_dialogs(
    client: &grammers_client::Client,
    max_dialogs: usize,
    parallel_fetch: usize,
) -> Result<Vec<ChatInfo>> {
    let mut chat_activity: Vec<ChatInfo> = Vec::new();
    let mut pending: Vec<PendingChat> = Vec::new();
    let mut dialogs = client.iter_dialogs();

    let mut count = 0;
    while let Some(dialog) = dialogs.next().await? {
        let Some(entry) = dialog_entry(&dialog) else {
            continue;
        };

        match entry {
            DialogEntry::Ready(chat) => chat_activity.push(chat),
            DialogEntry::Pending(chat) => pending.push(*chat),
        }

        count += 1;
        if count >= max_dialogs {
            break;
        }
    }

    if !pending.is_empty() {
        let mut fetched = fetch_missing_last_messages(client, pending, parallel_fetch).await;
        chat_activity.append(&mut fetched);
    }

    Ok(chat_activity)
}

/// A dialog ready to list, or one whose last message still has to be fetched.
enum DialogEntry {
    Ready(ChatInfo),
    /// Boxed: a peer is much larger than a chat summary.
    Pending(Box<PendingChat>),
}

/// Entry for a dialog, or `None` for bots and communities.
fn dialog_entry(dialog: &Dialog) -> Option<DialogEntry> {
    let chat_type = classify_peer(&dialog.peer)?.to_string();
    let title = peer_title(&dialog.peer);
    let id = peer_raw_id(&dialog.peer);
    let unread = extract_unread_count(dialog);

    Some(match dialog.last_message.as_ref() {
        Some(last_message) => DialogEntry::Ready(ChatInfo {
            title,
            id,
            last_message: crate::chat::message_date(last_message),
            unread,
            chat_type,
        }),
        None => DialogEntry::Pending(Box::new(PendingChat {
            title,
            id,
            unread,
            chat_type,
            peer: dialog.peer.clone(),
        })),
    })
}

fn classify_peer(peer: &Peer) -> Option<&'static str> {
    match peer {
        Peer::Channel(_) => Some("channel"),
        Peer::Group(_) => Some("group"),
        Peer::Community(_) => None,
        Peer::User(user) => {
            let is_bot = match &user.raw {
                grammers_tl_types::enums::User::User(u) => u.bot,
                grammers_tl_types::enums::User::Empty(_) => false,
            };
            if is_bot {
                None
            } else {
                Some("user")
            }
        }
    }
}

async fn fetch_missing_last_messages(
    client: &grammers_client::Client,
    pending: Vec<PendingChat>,
    parallel_fetch: usize,
) -> Vec<ChatInfo> {
    let concurrency = parallel_fetch.max(1);

    stream::iter(pending.into_iter().map(|chat| {
        let client = client.clone();
        async move {
            let reference = match crate::chat::peer_ref(&chat.peer).await {
                Ok(reference) => reference,
                Err(err) => {
                    eprintln!(
                        "Не удалось загрузить последнее сообщение для {}: {}",
                        chat.title, err
                    );
                    return None;
                }
            };
            let mut messages = client.iter_messages(reference);
            match messages.next().await.transpose() {
                Some(Ok(msg)) => Some(ChatInfo {
                    title: chat.title,
                    id: chat.id,
                    last_message: crate::chat::message_date(&msg),
                    unread: chat.unread,
                    chat_type: chat.chat_type,
                }),
                Some(Err(err)) => {
                    eprintln!(
                        "Не удалось загрузить последнее сообщение для {}: {}",
                        chat.title, err
                    );
                    None
                }
                None => None,
            }
        }
    }))
    .buffer_unordered(concurrency)
    .filter_map(|res| async move { res })
    .collect()
    .await
}

/// Escape text for a double-quoted YAML scalar.
fn yaml_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn write_yaml(path: &Path, chats: &[ChatInfo]) -> Result<()> {
    let mut file = File::create(path)?;
    writeln!(file, "# Активные чаты Telegram")?;
    if let Some(first) = chats.first() {
        writeln!(
            file,
            "# Обновлено: {}\n",
            first.last_message.format("%d.%m.%Y %H:%M")
        )?;
    }
    writeln!(file, "chats:")?;

    for chat in chats {
        writeln!(file, "  - title: \"{}\"", yaml_escape(&chat.title))?;
        writeln!(file, "    id: {}", chat.id)?;
        writeln!(file, "    type: {}", chat.chat_type)?;
        writeln!(file, "    unread: {}", chat.unread)?;
        writeln!(
            file,
            "    last_message: \"{}\"",
            chat.last_message.format("%d.%m.%Y %H:%M:%S")
        )?;
        writeln!(file)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::{LazyLock, Mutex};

    static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn test_chat_filter_all() {
        let filter = ChatFilter::All;
        assert!(filter.matches("user"));
        assert!(filter.matches("group"));
        assert!(filter.matches("channel"));
        assert!(filter.matches("unknown"));
    }

    #[test]
    fn test_chat_filter_users() {
        let filter = ChatFilter::Users;
        assert!(filter.matches("user"));
        assert!(!filter.matches("group"));
        assert!(!filter.matches("channel"));
    }

    #[test]
    fn test_chat_filter_groups() {
        let filter = ChatFilter::Groups;
        assert!(!filter.matches("user"));
        assert!(filter.matches("group"));
        assert!(!filter.matches("channel"));
    }

    #[test]
    fn test_chat_filter_channels() {
        let filter = ChatFilter::Channels;
        assert!(!filter.matches("user"));
        assert!(!filter.matches("group"));
        assert!(filter.matches("channel"));
    }

    #[test]
    fn test_filter_chats() {
        let chats = vec![
            ChatInfo {
                title: "User1".to_string(),
                id: 1,
                last_message: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
                unread: 0,
                chat_type: "user".to_string(),
            },
            ChatInfo {
                title: "Group1".to_string(),
                id: 2,
                last_message: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
                unread: 5,
                chat_type: "group".to_string(),
            },
            ChatInfo {
                title: "Channel1".to_string(),
                id: 3,
                last_message: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
                unread: 10,
                chat_type: "channel".to_string(),
            },
        ];

        let users = filter_chats(chats.clone(), ChatFilter::Users);
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].chat_type, "user");

        let groups = filter_chats(chats.clone(), ChatFilter::Groups);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].chat_type, "group");

        let channels = filter_chats(chats.clone(), ChatFilter::Channels);
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].chat_type, "channel");

        let all = filter_chats(chats, ChatFilter::All);
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn test_parse_env_usize_default() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("TEST_USIZE_VAR");
        assert_eq!(parse_env_usize("TEST_USIZE_VAR", 42, 1), 42);
    }

    #[test]
    fn test_parse_env_usize_valid() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::set_var("TEST_USIZE_VAR", "100");
        assert_eq!(parse_env_usize("TEST_USIZE_VAR", 42, 1), 100);
        std::env::remove_var("TEST_USIZE_VAR");
    }

    #[test]
    fn test_parse_env_usize_below_min() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::set_var("TEST_USIZE_VAR", "0");
        assert_eq!(parse_env_usize("TEST_USIZE_VAR", 42, 1), 42);
        std::env::remove_var("TEST_USIZE_VAR");
    }

    #[test]
    fn test_parse_env_usize_invalid() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::set_var("TEST_USIZE_VAR", "invalid");
        assert_eq!(parse_env_usize("TEST_USIZE_VAR", 42, 1), 42);
        std::env::remove_var("TEST_USIZE_VAR");
    }

    #[test]
    fn test_parse_env_duration_default() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("TEST_DURATION_VAR");
        let duration = parse_env_duration("TEST_DURATION_VAR", 300);
        assert_eq!(duration, Duration::from_secs(300));
    }

    #[test]
    fn test_parse_env_duration_valid() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::set_var("TEST_DURATION_VAR", "600");
        let duration = parse_env_duration("TEST_DURATION_VAR", 300);
        assert_eq!(duration, Duration::from_secs(600));
        std::env::remove_var("TEST_DURATION_VAR");
    }

    #[test]
    fn test_env_flag_true() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::set_var("TEST_FLAG", "1");
        assert!(env_flag("TEST_FLAG"));
        std::env::remove_var("TEST_FLAG");

        std::env::set_var("TEST_FLAG", "true");
        assert!(env_flag("TEST_FLAG"));
        std::env::remove_var("TEST_FLAG");

        std::env::set_var("TEST_FLAG", "TRUE");
        assert!(env_flag("TEST_FLAG"));
        std::env::remove_var("TEST_FLAG");
    }

    #[test]
    fn test_env_flag_false() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("TEST_FLAG");
        assert!(!env_flag("TEST_FLAG"));

        std::env::set_var("TEST_FLAG", "0");
        assert!(!env_flag("TEST_FLAG"));
        std::env::remove_var("TEST_FLAG");

        std::env::set_var("TEST_FLAG", "false");
        assert!(!env_flag("TEST_FLAG"));
        std::env::remove_var("TEST_FLAG");
    }

    #[test]
    fn test_cache_serialization() {
        use tempfile::NamedTempFile;

        let chats = vec![ChatInfo {
            title: "Test Chat".to_string(),
            id: 123,
            last_message: Utc.with_ymd_and_hms(2024, 12, 15, 10, 30, 0).unwrap(),
            unread: 5,
            chat_type: "group".to_string(),
        }];

        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path();

        // Save cache
        save_cache(path, &chats).unwrap();

        // Load cache with long TTL
        let loaded = load_cache(path, Duration::from_secs(3600)).unwrap();
        assert!(loaded.is_some());

        let cached = loaded.unwrap();
        assert_eq!(cached.chats.len(), 1);
        assert_eq!(cached.chats[0].title, "Test Chat");
        assert_eq!(cached.chats[0].id, 123);
        assert_eq!(cached.chats[0].unread, 5);
        assert_eq!(cached.chats[0].chat_type, "group");
    }

    #[test]
    fn test_cache_expiration() {
        use tempfile::NamedTempFile;

        let chats = vec![ChatInfo {
            title: "Test".to_string(),
            id: 1,
            last_message: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            unread: 0,
            chat_type: "user".to_string(),
        }];

        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path();

        save_cache(path, &chats).unwrap();

        // Load with 0 TTL (expired)
        let loaded = load_cache(path, Duration::from_secs(0)).unwrap();
        assert!(loaded.is_none());
    }

    #[test]
    fn test_save_empty_cache() {
        use tempfile::NamedTempFile;

        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path();

        // Should succeed but not write anything
        assert!(save_cache(path, &[]).is_ok());

        // File should not exist or be empty
        let metadata = std::fs::metadata(path);
        assert!(metadata.is_err() || metadata.unwrap().len() == 0);
    }

    #[test]
    fn test_load_cache_missing_file_returns_none() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_path = temp_dir.path().join("missing_cache.json");

        let loaded = load_cache(&missing_path, Duration::from_secs(3600)).unwrap();
        assert!(loaded.is_none());
    }

    #[test]
    fn test_load_cache_invalid_json_returns_error() {
        use tempfile::NamedTempFile;

        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), "not-json").unwrap();

        let err = load_cache(temp_file.path(), Duration::from_secs(3600)).unwrap_err();
        assert!(matches!(err, Error::SerializationError(_)));
    }

    #[test]
    fn test_save_cache_creates_parent_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_path = temp_dir.path().join("nested").join("cache.json");

        let chats = vec![ChatInfo {
            title: "Test".to_string(),
            id: 1,
            last_message: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            unread: 0,
            chat_type: "group".to_string(),
        }];

        save_cache(&cache_path, &chats).unwrap();
        assert!(cache_path.exists());
    }

    // --- group C2 tests ---

    use crate::test_support::{
        chat_peer, message_at, offline_telegram_client, tl_channel, tl_chat, tl_community,
        tl_dialog, tl_megagroup, tl_user, user_peer,
    };
    use grammers_client::Client;
    use grammers_tl_types as tl;

    const LIST_CHATS_VARS: [&str; 5] = [
        "LIST_CHATS_DISABLE_CACHE",
        "LIST_CHATS_CACHE_PATH",
        "LIST_CHATS_CACHE_TTL_SECS",
        "LIST_CHATS_PARALLEL",
        "LIST_CHATS_MAX_DIALOGS",
    ];

    fn chat(title: &str, id: i64, chat_type: &str, hour: u32) -> ChatInfo {
        ChatInfo {
            title: title.to_string(),
            id,
            last_message: Utc.with_ymd_and_hms(2024, 5, 1, hour, 30, 0).unwrap(),
            unread: id as i32,
            chat_type: chat_type.to_string(),
        }
    }

    fn settings(cache_enabled: bool, cache_path: PathBuf, ttl_secs: u64) -> ListChatsSettings {
        ListChatsSettings {
            cache_enabled,
            cache_path,
            cache_ttl: Duration::from_secs(ttl_secs),
            parallel_fetch: 2,
            max_dialogs: 10,
        }
    }

    fn dialog(client: &Client, peer: Peer, last_message_date: Option<i32>) -> Dialog {
        Dialog {
            raw: tl_dialog(4),
            peer,
            last_message: last_message_date.map(|date| message_at(client, date)),
        }
    }

    #[test]
    fn test_list_chats_settings_from_env_uses_defaults_when_unset() {
        let _lock = ENV_LOCK.lock().unwrap();
        LIST_CHATS_VARS
            .iter()
            .for_each(|key| std::env::remove_var(key));

        let settings = ListChatsSettings::from_env();

        assert!(settings.cache_enabled);
        assert_eq!(settings.cache_path, PathBuf::from(DEFAULT_CACHE_PATH));
        assert_eq!(
            settings.cache_ttl,
            Duration::from_secs(DEFAULT_CACHE_TTL_SECS)
        );
        assert_eq!(settings.parallel_fetch, DEFAULT_PARALLEL_FETCH);
        assert_eq!(settings.max_dialogs, DEFAULT_MAX_DIALOGS);
    }

    #[test]
    fn test_list_chats_settings_from_env_reads_overrides() {
        let _lock = ENV_LOCK.lock().unwrap();
        let values = ["true", "/tmp/dialogs.json", "60", "3", "25"];
        for (key, value) in LIST_CHATS_VARS.iter().zip(values) {
            std::env::set_var(key, value);
        }

        let settings = ListChatsSettings::from_env();
        LIST_CHATS_VARS
            .iter()
            .for_each(|key| std::env::remove_var(key));

        assert!(!settings.cache_enabled);
        assert_eq!(settings.cache_path, PathBuf::from("/tmp/dialogs.json"));
        assert_eq!(settings.cache_ttl, Duration::from_secs(60));
        assert_eq!(settings.parallel_fetch, 3);
        assert_eq!(settings.max_dialogs, 25);
    }

    #[tokio::test]
    async fn test_load_or_fetch_chats_uses_fresh_cache_without_telegram() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("cache.json");
        save_cache(&cache_path, &[chat("Cached", 7, "group", 9)]).unwrap();

        let chats = load_or_fetch_chats(
            &offline_telegram_client(),
            &settings(true, cache_path, 3600),
        )
        .await
        .expect("cached chats");

        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].title, "Cached");
        assert_eq!(chats[0].id, 7);
    }

    #[tokio::test]
    async fn test_load_or_fetch_chats_fetches_when_cache_is_disabled_expired_or_broken() {
        let dir = tempfile::tempdir().unwrap();
        let cached = dir.path().join("cached.json");
        save_cache(&cached, &[chat("Cached", 7, "group", 9)]).unwrap();
        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, "not-json").unwrap();
        let client = offline_telegram_client();

        for settings in [
            settings(false, cached.clone(), 3600),
            settings(true, cached.clone(), 0),
            settings(true, broken.clone(), 3600),
        ] {
            let err = load_or_fetch_chats(&client, &settings)
                .await
                .expect_err("offline client cannot fetch dialogs");
            assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
        }
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "not-json");
    }

    #[test]
    fn test_newest_first_orders_by_last_message() {
        let chats = vec![
            chat("Morning", 1, "user", 8),
            chat("Evening", 2, "user", 20),
            chat("Noon", 3, "user", 12),
        ];

        let titles: Vec<String> = newest_first(chats).into_iter().map(|c| c.title).collect();

        assert_eq!(titles, ["Evening", "Noon", "Morning"]);
    }

    #[test]
    fn test_render_top_chats_lists_only_the_limit() {
        let chats = vec![chat("Alpha", 1, "group", 9), chat("Beta", 2, "user", 8)];

        let listing = render_top_chats(&chats, 1);

        assert_eq!(
            listing,
            "Наиболее активные чаты:\n\n\
             1. Alpha\n\
             \x20  ID: 1 | Тип: group | Непрочитано: 1\n\
             \x20  Последнее сообщение: 01.05.2024 09:30\n\n"
        );
    }

    #[test]
    fn test_classify_peer_skips_bots_and_communities() {
        let client = offline_telegram_client();
        let bot = tl::types::User {
            bot: true,
            ..tl_user(5)
        };

        let kinds = [
            classify_peer(&chat_peer(&client, tl_channel(1, "News"))),
            classify_peer(&chat_peer(&client, tl_chat(2, "Family"))),
            classify_peer(&chat_peer(&client, tl_megagroup(3, "Devs"))),
            classify_peer(&chat_peer(&client, tl_community(4, "Hub"))),
            classify_peer(&user_peer(&client, tl_user(5))),
            classify_peer(&user_peer(&client, bot)),
            classify_peer(&user_peer(&client, tl::types::UserEmpty { id: 6 })),
        ];

        assert_eq!(
            kinds,
            [
                Some("channel"),
                Some("group"),
                Some("group"),
                None,
                Some("user"),
                None,
                Some("user")
            ]
        );
    }

    #[test]
    fn test_dialog_entry_is_ready_when_last_message_is_loaded() {
        let client = offline_telegram_client();
        let peer = chat_peer(&client, tl_channel(10, "News"));

        let Some(DialogEntry::Ready(info)) =
            dialog_entry(&dialog(&client, peer, Some(1_700_000_000)))
        else {
            panic!("expected a ready entry");
        };

        assert_eq!(info.title, "News");
        assert_eq!(info.id, 10);
        assert_eq!(info.unread, 4);
        assert_eq!(info.chat_type, "channel");
        assert_eq!(info.last_message.timestamp(), 1_700_000_000);
    }

    #[test]
    fn test_dialog_entry_is_pending_without_last_message() {
        let client = offline_telegram_client();
        let peer = chat_peer(&client, tl_chat(11, "Family"));

        let Some(DialogEntry::Pending(pending)) = dialog_entry(&dialog(&client, peer, None)) else {
            panic!("expected a pending entry");
        };

        assert_eq!(pending.title, "Family");
        assert_eq!(pending.id, 11);
        assert_eq!(pending.unread, 4);
        assert_eq!(pending.chat_type, "group");
    }

    #[test]
    fn test_dialog_entry_skips_bots_and_communities() {
        let client = offline_telegram_client();
        let bot = user_peer(
            &client,
            tl::types::User {
                bot: true,
                ..tl_user(12)
            },
        );
        let community = chat_peer(&client, tl_community(13, "Hub"));

        assert!(dialog_entry(&dialog(&client, bot, Some(0))).is_none());
        assert!(dialog_entry(&dialog(&client, community, None)).is_none());
    }

    #[tokio::test]
    async fn test_fetch_dialogs_reports_telegram_errors() {
        let err = fetch_dialogs(&offline_telegram_client(), 5, 2)
            .await
            .expect_err("offline client cannot list dialogs");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_fetch_missing_last_messages_skips_chats_that_fail() {
        let client = offline_telegram_client();
        let no_access_hash = tl::types::User {
            access_hash: None,
            ..tl_user(21)
        };
        let pending = [
            chat_peer(&client, tl_channel(20, "News")),
            user_peer(&client, no_access_hash),
        ]
        .into_iter()
        .map(|peer| PendingChat {
            title: peer_title(&peer),
            id: peer_raw_id(&peer),
            unread: 0,
            chat_type: "channel".to_string(),
            peer,
        })
        .collect();

        let fetched = fetch_missing_last_messages(&client, pending, 0).await;

        assert!(fetched.is_empty());
    }

    #[test]
    fn test_write_yaml_lists_every_chat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chats.yml");

        write_yaml(&path, &[chat("Alpha", 1, "group", 9)]).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Активные чаты Telegram\n\
             # Обновлено: 01.05.2024 09:30\n\n\
             chats:\n\
             \x20 - title: \"Alpha\"\n\
             \x20   id: 1\n\
             \x20   type: group\n\
             \x20   unread: 1\n\
             \x20   last_message: \"01.05.2024 09:30:00\"\n\n"
        );
    }

    #[test]
    fn test_write_yaml_escapes_quotes_and_backslashes_in_titles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chats.yml");
        let title = r#"Клуб "Ромашка" \ C:\chats"#;

        write_yaml(&path, &[chat(title, 1, "group", 9)]).unwrap();

        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).expect("valid YAML");
        assert_eq!(parsed["chats"][0]["title"].as_str(), Some(title));
    }

    #[test]
    fn test_write_yaml_without_chats_has_no_update_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chats.yml");

        write_yaml(&path, &[]).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Активные чаты Telegram\nchats:\n"
        );
    }

    #[test]
    fn test_write_yaml_reports_unwritable_path() {
        let dir = tempfile::tempdir().unwrap();

        let err = write_yaml(dir.path(), &[]).expect_err("a directory is not a file");

        assert!(matches!(err, Error::IoError(_)), "{err:?}");
    }

    #[test]
    fn test_save_cache_reports_unwritable_path() {
        let err =
            save_cache(Path::new(""), &[chat("Alpha", 1, "group", 9)]).expect_err("empty path");

        assert!(matches!(err, Error::IoError(_)), "{err:?}");
    }

    #[test]
    fn test_load_cache_reports_unreadable_path() {
        let dir = tempfile::tempdir().unwrap();

        let err = load_cache(dir.path(), Duration::from_secs(60)).expect_err("directory");

        assert!(matches!(err, Error::IoError(_)), "{err:?}");
    }
}
