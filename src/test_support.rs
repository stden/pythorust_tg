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
