//! Helpers shared by unit tests across modules.

use grammers_client::message::{InputMessage, Message};
use grammers_session::types::{PeerAuth, PeerId, PeerRef};
use grammers_tl_types as tl;
use mysql_async::{OptsBuilder, Pool};

/// MySQL pool aimed at a local port nobody listens on.
///
/// Every query fails fast with a connection error, so tests can assert that a
/// code path reports database errors, or that it never touches the database.
/// The port is free when this returns; in theory another listener can take it
/// before the test connects.
pub(crate) fn unreachable_mysql_pool() -> Pool {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("bind ephemeral port")
        .port();
    Pool::new(
        OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(port)
            .prefer_socket(false),
    )
}

/// Telegram client backed by an in-memory session; it never connects.
pub(crate) fn offline_telegram_client() -> grammers_client::Client {
    let pool = grammers_mtsender::SenderPool::new(
        std::sync::Arc::new(grammers_session::storages::MemorySession::default()),
        1,
    );
    grammers_client::Client::new(pool.handle)
}

/// Broadcast channel with every optional flag off; tests flip what they need.
pub(crate) fn tl_channel(id: i64, title: &str) -> tl::types::Channel {
    tl::types::Channel {
        creator: false,
        left: false,
        broadcast: true,
        verified: false,
        megagroup: false,
        restricted: false,
        signatures: false,
        min: false,
        scam: false,
        has_link: false,
        has_geo: false,
        slowmode_enabled: false,
        call_active: false,
        call_not_empty: false,
        fake: false,
        gigagroup: false,
        noforwards: false,
        join_to_send: false,
        join_request: false,
        forum: false,
        stories_hidden: false,
        stories_hidden_min: false,
        stories_unavailable: false,
        signature_profiles: false,
        autotranslation: false,
        broadcast_messages_allowed: false,
        monoforum: false,
        forum_tabs: false,
        in_news: false,
        forum_sidebar: false,
        id,
        access_hash: Some(1),
        title: title.to_string(),
        username: None,
        photo: tl::enums::ChatPhoto::Empty,
        date: 0,
        restriction_reason: None,
        admin_rights: None,
        banned_rights: None,
        default_banned_rights: None,
        participants_count: None,
        usernames: None,
        stories_max_id: None,
        color: None,
        profile_color: None,
        emoji_status: None,
        level: None,
        subscription_until_date: None,
        bot_verification_icon: None,
        send_paid_messages_stars: None,
        linked_monoforum_id: None,
        linked_community_id: None,
        pinned_msg_id: None,
    }
}

/// Basic (small) group chat.
pub(crate) fn tl_chat(id: i64, title: &str) -> tl::types::Chat {
    tl::types::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: false,
        id,
        title: title.to_string(),
        photo: tl::enums::ChatPhoto::Empty,
        participants_count: 0,
        date: 0,
        version: 0,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    }
}

/// Regular (non-bot) user without names.
pub(crate) fn tl_user(id: i64) -> tl::types::User {
    tl::types::User {
        is_self: false,
        contact: false,
        mutual_contact: false,
        deleted: false,
        bot: false,
        bot_chat_history: false,
        bot_nochats: false,
        verified: false,
        restricted: false,
        min: false,
        bot_inline_geo: false,
        support: false,
        scam: false,
        apply_min_photo: false,
        fake: false,
        bot_attach_menu: false,
        premium: false,
        attach_menu_enabled: false,
        bot_can_edit: false,
        close_friend: false,
        stories_hidden: false,
        stories_unavailable: false,
        contact_require_premium: false,
        bot_business: false,
        bot_has_main_app: false,
        bot_forum_view: false,
        bot_forum_can_manage_topics: false,
        bot_can_manage_bots: false,
        bot_guestchat: false,
        bot_guard: false,
        bot_forum_sidebar: false,
        id,
        access_hash: Some(1),
        first_name: None,
        last_name: None,
        username: None,
        phone: None,
        photo: None,
        status: None,
        bot_info_version: None,
        restriction_reason: None,
        bot_inline_placeholder: None,
        lang_code: None,
        emoji_status: None,
        usernames: None,
        stories_max_id: None,
        color: None,
        profile_color: None,
        bot_active_users: None,
        linked_community_id: None,
        bot_verification_icon: None,
        send_paid_messages_stars: None,
    }
}

/// Plain outgoing text message to user 1, sent at `date` (Unix seconds).
pub(crate) fn tl_message(date: i32) -> tl::types::Message {
    tl::types::Message {
        out: true,
        mentioned: false,
        media_unread: false,
        silent: false,
        post: false,
        from_scheduled: false,
        legacy: false,
        edit_hide: false,
        pinned: false,
        noforwards: false,
        video_processing_pending: false,
        paid_suggested_post_stars: false,
        invert_media: false,
        id: 1,
        from_id: None,
        from_boosts_applied: None,
        from_rank: None,
        peer_id: tl::types::PeerUser { user_id: 1 }.into(),
        saved_peer_id: None,
        fwd_from: None,
        via_bot_id: None,
        reply_to: None,
        date,
        message: String::new(),
        media: None,
        reply_markup: None,
        entities: None,
        views: None,
        forwards: None,
        replies: None,
        edit_date: None,
        post_author: None,
        grouped_id: None,
        restriction_reason: None,
        ttl_period: None,
        reactions: None,
        quick_reply_shortcut_id: None,
        via_business_bot_id: None,
        guestchat_via_from: None,
        offline: false,
        effect: None,
        factcheck: None,
        report_delivery_until_date: None,
        paid_message_stars: None,
        paid_suggested_post_ton: false,
        suggested_post: None,
        schedule_repeat_period: None,
        summary_from_language: None,
        rich_message: None,
    }
}

/// Client-side message wrapping `raw`; it has no known sender peer.
pub(crate) fn message_from_raw(
    client: &grammers_client::Client,
    raw: impl Into<tl::enums::Message>,
) -> Message {
    let mut message = Message::from_raw_short_updates(
        client,
        tl::types::UpdateShortSentMessage {
            out: true,
            id: 1,
            pts: 0,
            pts_count: 0,
            date: 0,
            media: None,
            entities: None,
            ttl_period: None,
        },
        InputMessage::new(),
        PeerRef {
            id: PeerId::user_unchecked(1),
            auth: PeerAuth::default(),
        },
    );
    message.raw = raw.into();
    message
}

/// Plain text message sent at `date` (Unix seconds).
pub(crate) fn message_at(client: &grammers_client::Client, date: i32) -> Message {
    message_from_raw(client, tl_message(date))
}

/// Supergroup (megagroup) channel; grammers exposes it as `Peer::Group`.
pub(crate) fn tl_megagroup(id: i64, title: &str) -> tl::types::Channel {
    tl::types::Channel {
        broadcast: false,
        megagroup: true,
        ..tl_channel(id, title)
    }
}

/// Community chat with every optional flag off.
pub(crate) fn tl_community(id: i64, title: &str) -> tl::types::Community {
    tl::types::Community {
        creator: false,
        left: false,
        min: false,
        collapsed_in_dialogs: false,
        id,
        access_hash: Some(1),
        title: title.to_string(),
        photo: tl::enums::ChatPhoto::Empty,
        date: 0,
        admin_rights: None,
        default_banned_rights: None,
    }
}

/// Peer for a raw chat, classified the way grammers does (group, channel or community).
pub(crate) fn chat_peer(
    client: &grammers_client::Client,
    chat: impl Into<tl::enums::Chat>,
) -> grammers_client::peer::Peer {
    grammers_client::peer::Peer::from_raw(client, chat.into())
}

/// Peer for a raw user.
pub(crate) fn user_peer(
    client: &grammers_client::Client,
    user: impl Into<tl::enums::User>,
) -> grammers_client::peer::Peer {
    grammers_client::peer::Peer::User(grammers_client::peer::User::from_raw(client, user.into()))
}

fn tl_notify_settings() -> tl::enums::PeerNotifySettings {
    tl::types::PeerNotifySettings {
        show_previews: None,
        silent: None,
        mute_until: None,
        ios_sound: None,
        android_sound: None,
        other_sound: None,
        stories_muted: None,
        stories_hide_sender: None,
        stories_ios_sound: None,
        stories_android_sound: None,
        stories_other_sound: None,
    }
    .into()
}

/// Regular dialog with user 1 and `unread_count` unread messages.
pub(crate) fn tl_dialog(unread_count: i32) -> tl::enums::Dialog {
    tl::types::Dialog {
        pinned: false,
        unread_mark: false,
        view_forum_as_messages: false,
        peer: tl::types::PeerUser { user_id: 1 }.into(),
        top_message: 0,
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        notify_settings: tl_notify_settings(),
        pts: None,
        draft: None,
        folder_id: None,
        ttl_period: None,
    }
    .into()
}

/// Archive folder dialog with `muted` and `unmuted` unread messages.
pub(crate) fn tl_folder_dialog(muted: i32, unmuted: i32) -> tl::enums::Dialog {
    tl::types::DialogFolder {
        pinned: false,
        folder: tl::types::Folder {
            autofill_new_broadcasts: false,
            autofill_public_groups: false,
            autofill_new_correspondents: false,
            id: 1,
            title: "Archive".to_string(),
            photo: None,
        }
        .into(),
        peer: tl::types::PeerUser { user_id: 1 }.into(),
        top_message: 0,
        unread_muted_peers_count: 0,
        unread_unmuted_peers_count: 0,
        unread_muted_messages_count: muted,
        unread_unmuted_messages_count: unmuted,
    }
    .into()
}

/// Community dialog; it carries no unread counter.
pub(crate) fn tl_community_dialog(community_id: i64) -> tl::enums::Dialog {
    tl::types::DialogCommunity {
        pinned: false,
        community_id,
        notify_settings: tl_notify_settings(),
    }
    .into()
}

/// Run `future` on its own thread and runtime; `None` if it is still running after `limit`.
///
/// A loop that keeps retrying a request that fails at once never yields, so
/// `tokio::time::timeout` cannot interrupt it; this leaves it spinning on its
/// own thread instead of hanging the test.
pub(crate) fn run_with_deadline<T: Send + 'static>(
    limit: std::time::Duration,
    future: impl std::future::Future<Output = T> + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _ = sender.send(runtime.block_on(future));
    });
    receiver.recv_timeout(limit).ok()
}

/// Incoming text message `id` sent at `date` (Unix seconds).
pub(crate) fn incoming_text(
    client: &grammers_client::Client,
    id: i32,
    text: &str,
    date: i32,
) -> Message {
    message_from_raw(
        client,
        tl::types::Message {
            out: false,
            id,
            message: text.to_string(),
            ..tl_message(date)
        },
    )
}

/// Dice media, the simplest raw media grammers exposes as `Some(Media)`.
pub(crate) fn dice_media() -> Option<tl::enums::MessageMedia> {
    Some(
        tl::types::MessageMediaDice {
            value: 6,
            emoticon: "🎲".to_string(),
            game_outcome: None,
        }
        .into(),
    )
}

/// OpenAI chat-completion response body with one choice (or none for `None`).
pub(crate) fn openai_completion_body(content: Option<&str>) -> serde_json::Value {
    let choices = match content {
        Some(text) => serde_json::json!([{
            "index": 0,
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop"
        }]),
        None => serde_json::json!([]),
    };
    serde_json::json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "created": 0,
        "model": "gpt-4o-mini",
        "choices": choices
    })
}

/// async-openai client aimed at a mock server.
pub(crate) fn mock_openai_client(
    server: &httpmock::MockServer,
) -> async_openai::Client<async_openai::config::OpenAIConfig> {
    async_openai::Client::with_config(
        async_openai::config::OpenAIConfig::new()
            .with_api_key("test_key")
            .with_api_base(server.base_url()),
    )
}

static ENV_VAR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Sets (or removes) one environment variable while alive and restores it on drop.
///
/// Guards are serialized, so every test that reads or writes the variable must
/// hold one, even when it only needs the variable unset.
pub(crate) struct EnvVarGuard {
    key: &'static str,
    original: Option<String>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvVarGuard {
    pub(crate) fn set(key: &'static str, value: Option<&str>) -> Self {
        let lock = ENV_VAR_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let original = std::env::var(key).ok();
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
        Self {
            key,
            original,
            _lock: lock,
        }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.original.take() {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

/// Records `tracing` output of the current thread while alive.
pub(crate) struct LogCapture {
    buffer: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

#[derive(Clone)]
struct SharedBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogCapture {
    pub(crate) fn start() -> Self {
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = SharedBuffer(std::sync::Arc::clone(&buffer));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        Self {
            buffer,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    pub(crate) fn text(&self) -> String {
        let bytes = self.buffer.lock().expect("log buffer");
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

// Network and OpenAI key helpers.

/// Base URL of a local port nobody listens on, so requests fail with "connection refused".
pub(crate) fn unreachable_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    format!("http://127.0.0.1:{}", port)
}

/// Starts a local HTTP server that sends headers advertising 64 bytes and
/// closes immediately so body/bytes reads fail consistently offline.
pub(crate) async fn spawn_truncated_http_server() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind truncated server");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\nabc")
                .await;
            let _ = stream.shutdown().await;
        }
    });
    format!("http://{addr}")
}

static OPENAI_KEY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Removes `OPENAI_API_KEY` while alive (serialized across tests) and restores it on drop.
pub(crate) struct WithoutOpenAiKey {
    original: Option<String>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl WithoutOpenAiKey {
    pub(crate) fn new() -> Self {
        let lock = OPENAI_KEY_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let original = std::env::var("OPENAI_API_KEY").ok();
        std::env::remove_var("OPENAI_API_KEY");
        Self {
            original,
            _lock: lock,
        }
    }
}

impl Drop for WithoutOpenAiKey {
    fn drop(&mut self) {
        match self.original.take() {
            Some(value) => std::env::set_var("OPENAI_API_KEY", value),
            None => std::env::remove_var("OPENAI_API_KEY"),
        }
    }
}

use std::{env, process::Command, thread};
/// Re-run just this test in a scratch directory with its own environment.
/// The parent checks the child's result and returns false. Only the child
/// should run the part of the test that needs isolation.
pub(crate) fn isolated(vars: &[(&str, Option<&str>)]) -> bool {
    isolated_output(vars).is_none()
}

/// Return the isolated test's terminal output to the parent for assertions.
pub(crate) fn isolated_output(vars: &[(&str, Option<&str>)]) -> Option<std::process::Output> {
    const MARKER: &str = "TELEGRAM_READER_ISOLATED_TEST";
    let thread = thread::current();
    let name = thread.name().expect("run on the Rust test thread");
    if env::var(MARKER).as_deref() == Ok(name) {
        return None;
    }

    let dir = tempfile::tempdir().expect("test directory");
    let mut command = Command::new(env::current_exe().expect("test binary"));
    command
        .args(["--exact", name, "--nocapture"])
        .env(MARKER, name)
        .env_remove("TELEGRAM_LOCK_FILE")
        .env(
            "TELEGRAM_SESSION_FILE",
            dir.path().join("telegram_session.session"),
        )
        .current_dir(dir.path());
    for (key, value) in vars {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    let output = command.output().expect("launch isolated test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated {name} failed ({})\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn env_guards_and_log_capture_restore_state() {
        let key = "TELEGRAM_TEST_SUPPORT_GUARD_KEY";
        if isolated(&[
            (key, Some("before")),
            ("OPENAI_API_KEY", Some("initial-openai-key")),
        ]) {
            {
                let _inner = EnvVarGuard::set(key, Some("during"));
                assert_eq!(env::var(key).as_deref(), Ok("during"));
            }
            assert_eq!(env::var(key).as_deref(), Ok("before"));

            let guard = WithoutOpenAiKey::new();
            assert!(env::var("OPENAI_API_KEY").is_err());
            drop(guard);
            assert_eq!(
                env::var("OPENAI_API_KEY").as_deref(),
                Ok("initial-openai-key")
            );
        }

        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut shared = SharedBuffer(buf.clone());
        shared.write_all(b"hi").unwrap();
        shared.flush().unwrap();
        assert_eq!(&*buf.lock().unwrap(), b"hi");
    }
}
