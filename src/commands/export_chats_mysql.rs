//! Export all Telegram dialogs into MySQL (`telegram_chats_v2` table).
//!
//! Mirrors the behavior of the Python script `export_chats_to_mysql.py` but in Rust.

use chrono::NaiveDateTime;
use grammers_client::peer::{Dialog, Peer};
use grammers_tl_types as tl;
use mysql_async::{params, prelude::Queryable, OptsBuilder, Pool};
use tracing::info;

use super::peer_info::extract_unread_count;
#[cfg(test)]
use crate::chat::peer_raw_id;
use crate::error::{Error, Result};
use crate::session::get_client;

/// Chat metadata ready for database insertion.
#[derive(Debug)]
struct ChatRecord {
    id: i64,
    title: String,
    username: Option<String>,
    chat_type: String,
    members_count: Option<i32>,
    unread_count: i32,
    last_message: Option<NaiveDateTime>,
    is_verified: bool,
    is_restricted: bool,
    is_creator: bool,
    is_admin: bool,
}

/// Main entry point: export dialogs to MySQL.
pub async fn run(max_dialogs: usize) -> Result<()> {
    // Ensure environment is loaded for MySQL credentials.
    let _ = dotenvy::dotenv();

    run_with_pool(mysql_pool_from_env()?, max_dialogs).await
}

/// Shared implementation for both historical CLI entry points.
pub async fn run_with_pool(pool: Pool, max_dialogs: usize) -> Result<()> {
    let client = get_client().await?;
    let account_id = client.get_me().await?.raw.id();
    let mut conn = pool
        .get_conn()
        .await
        .map_err(|e| Error::ConnectionError(e.to_string()))?;

    crate::analysis::archive::init(&mut conn).await?;
    let mut dialogs = client.iter_dialogs();
    let mut processed = 0usize;
    let mut inserted = 0u64;
    let mut updated = 0u64;
    let mut skipped = 0usize;

    info!("Fetching dialogs from Telegram...");

    while let Some(dialog) = dialogs.next().await? {
        if max_dialogs > 0 && processed >= max_dialogs {
            break;
        }

        let record = match ChatRecord::from_dialog(&dialog) {
            Some(record) => record,
            None => {
                skipped += 1;
                continue;
            }
        };

        match insert_chat(&mut conn, account_id, &record).await {
            Ok(affected) => {
                processed += 1;

                match affected {
                    1 => inserted += 1,
                    2 => updated += 1,
                    _ => {}
                }

                println!(
                    "[{:<10}] {} (id: {})",
                    record.chat_type, record.title, record.id
                );
            }
            Err(err) => {
                return Err(Error::MySqlError(format!(
                    "chat {} failed after {processed} confirmed writes: {err}",
                    record.id
                )));
            }
        }
    }

    info!(
        "Export finished: {} processed ({} inserted, {} updated, {} skipped)",
        processed, inserted, updated, skipped
    );

    conn.disconnect().await?;
    Ok(())
}

async fn insert_chat(
    conn: &mut mysql_async::Conn,
    account_id: i64,
    chat: &ChatRecord,
) -> Result<u64> {
    const SQL: &str = r#"
        INSERT INTO telegram_chats_v2
        (account_id, id, title, username, chat_type, members_count, unread_count,
         last_message_date, is_verified, is_restricted, is_creator, is_admin)
        VALUES (:account_id, :id, :title, :username, :chat_type, :members_count, :unread_count,
                :last_message_date, :is_verified, :is_restricted, :is_creator, :is_admin)
        ON DUPLICATE KEY UPDATE
            title = VALUES(title),
            username = VALUES(username),
            members_count = COALESCE(VALUES(members_count), members_count),
            unread_count = VALUES(unread_count),
            last_message_date = COALESCE(VALUES(last_message_date), last_message_date),
            is_verified = VALUES(is_verified),
            is_restricted = VALUES(is_restricted),
            is_creator = VALUES(is_creator),
            is_admin = VALUES(is_admin),
            updated_at = CURRENT_TIMESTAMP
    "#;

    conn.exec_drop(
        SQL,
        params! {
            "account_id" => account_id,
            "id" => chat.id,
            "title" => &chat.title,
            "username" => &chat.username,
            "chat_type" => &chat.chat_type,
            "members_count" => chat.members_count,
            "unread_count" => chat.unread_count,
            "last_message_date" => chat.last_message,
            "is_verified" => chat.is_verified,
            "is_restricted" => chat.is_restricted,
            "is_creator" => chat.is_creator,
            "is_admin" => chat.is_admin,
        },
    )
    .await
    .map_err(|e| Error::ConnectionError(e.to_string()))?;

    Ok(conn.affected_rows())
}

impl ChatRecord {
    fn from_dialog(dialog: &Dialog) -> Option<Self> {
        let chat_type = chat_type(&dialog.peer)?;

        Some(Self {
            id: dialog.peer.id().bot_api_dialog_id()?,
            title: chat_title(&dialog.peer),
            username: username(&dialog.peer),
            chat_type: chat_type.to_string(),
            members_count: members_count(&dialog.peer),
            unread_count: extract_unread_count(dialog),
            last_message: dialog
                .last_message
                .as_ref()
                .map(|msg| crate::chat::message_date(msg).naive_utc()),
            is_verified: is_verified(&dialog.peer),
            is_restricted: is_restricted(&dialog.peer),
            is_creator: is_creator(&dialog.peer),
            is_admin: is_admin(&dialog.peer),
        })
    }
}

fn chat_type(peer: &Peer) -> Option<&'static str> {
    match peer {
        Peer::Channel(channel) => {
            if channel.raw.megagroup || channel.raw.gigagroup {
                Some("supergroup")
            } else {
                Some("channel")
            }
        }
        Peer::Group(group) => {
            if group.is_megagroup() {
                Some("supergroup")
            } else {
                Some("group")
            }
        }
        Peer::User(user) => {
            let is_bot = matches!(&user.raw, tl::enums::User::User(u) if u.bot);
            if is_bot {
                Some("bot")
            } else {
                Some("user")
            }
        }
        Peer::Community(_) => None,
    }
}

fn chat_title(peer: &Peer) -> String {
    match peer {
        Peer::Channel(c) => c.title().to_string(),
        Peer::Community(c) => c.title().to_string(),
        Peer::Group(g) => g.title().unwrap_or("Unknown").to_string(),
        Peer::User(u) => u.full_name(),
    }
}

fn username(peer: &Peer) -> Option<String> {
    match peer {
        Peer::Channel(c) => c.username().map(|u| u.to_string()),
        Peer::Group(g) => g.username().map(|u| u.to_string()),
        Peer::User(u) => u.username().map(|u| u.to_string()),
        Peer::Community(_) => None,
    }
}

fn members_count(peer: &Peer) -> Option<i32> {
    match peer {
        Peer::Channel(channel) => channel.raw.participants_count,
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Chat(chat) => Some(chat.participants_count),
            tl::enums::Chat::Channel(chat) => chat.participants_count,
            tl::enums::Chat::ChannelForbidden(_) => None,
            tl::enums::Chat::Forbidden(_) => None,
            tl::enums::Chat::Empty(_) => None,
            tl::enums::Chat::Community(_) | tl::enums::Chat::CommunityForbidden(_) => None,
        },
        Peer::User(_) | Peer::Community(_) => None,
    }
}

fn is_verified(peer: &Peer) -> bool {
    match peer {
        Peer::Channel(channel) => channel.raw.verified,
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Channel(chat) => chat.verified,
            _ => false,
        },
        Peer::User(user) => matches!(&user.raw, tl::enums::User::User(u) if u.verified),
        Peer::Community(_) => false,
    }
}

fn is_restricted(peer: &Peer) -> bool {
    match peer {
        Peer::Channel(channel) => channel.raw.restricted,
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Channel(chat) => chat.restricted,
            _ => false,
        },
        Peer::User(user) => matches!(&user.raw, tl::enums::User::User(u) if u.restricted),
        Peer::Community(_) => false,
    }
}

fn is_creator(peer: &Peer) -> bool {
    match peer {
        Peer::Channel(channel) => channel.raw.creator,
        Peer::Community(community) => community.raw.creator,
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Chat(chat) => chat.creator,
            tl::enums::Chat::Channel(chat) => chat.creator,
            _ => false,
        },
        Peer::User(_) => false,
    }
}

fn is_admin(peer: &Peer) -> bool {
    match peer {
        Peer::Channel(channel) => channel.raw.admin_rights.is_some() || channel.raw.creator,
        Peer::Community(community) => community.raw.admin_rights.is_some() || community.raw.creator,
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Chat(chat) => chat.admin_rights.is_some() || chat.creator,
            tl::enums::Chat::Channel(chat) => chat.admin_rights.is_some() || chat.creator,
            _ => false,
        },
        Peer::User(_) => false,
    }
}

fn mysql_pool_from_env() -> Result<Pool> {
    Ok(Pool::new(mysql_opts(|key| std::env::var(key).ok())?))
}

/// MySQL connection options read through `lookup` (environment-style keys), with defaults.
fn mysql_opts(lookup: impl Fn(&str) -> Option<String>) -> Result<OptsBuilder> {
    let host = lookup("MYSQL_HOST").unwrap_or_else(|| "localhost".to_string());
    let port: u16 = lookup("MYSQL_PORT")
        .unwrap_or_else(|| "3306".to_string())
        .parse()
        .map_err(|e| Error::ConnectionError(format!("Invalid MYSQL_PORT: {}", e)))?;
    let database = lookup("MYSQL_DATABASE").unwrap_or_else(|| "pythorust_tg".to_string());
    let user = lookup("MYSQL_USER").unwrap_or_else(|| "pythorust_tg".to_string());
    let password = lookup("MYSQL_PASSWORD").unwrap_or_default();

    Ok(OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(port)
        .db_name(Some(database))
        .user(Some(user))
        .pass(Some(password)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        message_at, offline_telegram_client, tl_channel, tl_chat, tl_community, tl_user,
    };
    use grammers_client::peer::User;
    use grammers_client::Client;
    use std::collections::HashMap;

    fn chat_peer(client: &Client, chat: impl Into<tl::enums::Chat>) -> Peer {
        Peer::from_raw(client, chat.into())
    }

    fn user_peer(client: &Client, user: impl Into<tl::enums::User>) -> Peer {
        Peer::User(User::from_raw(client, user.into()))
    }

    fn megagroup(id: i64, title: &str) -> tl::types::Channel {
        tl::types::Channel {
            broadcast: false,
            megagroup: true,
            ..tl_channel(id, title)
        }
    }

    fn admin_rights() -> Option<tl::enums::ChatAdminRights> {
        Some(
            tl::types::ChatAdminRights {
                change_info: true,
                post_messages: false,
                edit_messages: false,
                delete_messages: true,
                ban_users: true,
                invite_users: true,
                pin_messages: true,
                add_admins: false,
                anonymous: false,
                manage_call: false,
                other: false,
                manage_topics: false,
                post_stories: false,
                edit_stories: false,
                delete_stories: false,
                manage_direct_messages: false,
                manage_ranks: false,
                manage_linked_peers: false,
                manage_welcome_messages: false,
            }
            .into(),
        )
    }

    fn dialog_raw(unread_count: i32) -> tl::enums::Dialog {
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
            notify_settings: tl::types::PeerNotifySettings {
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
            .into(),
            pts: None,
            draft: None,
            folder_id: None,
            ttl_period: None,
        }
        .into()
    }

    fn folder_raw(muted: i32, unmuted: i32) -> tl::enums::Dialog {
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

    #[test]
    fn test_chat_type_skips_communities() {
        // grammers 0.10 never returned communities, so the export keeps skipping them.
        let client = offline_telegram_client();
        let community = chat_peer(&client, tl_community(8, "Hub"));

        assert_eq!(chat_type(&community), None);
    }

    #[test]
    fn test_chat_type_classifies_every_peer_kind() {
        let client = offline_telegram_client();
        let gigagroup = tl::types::Channel {
            gigagroup: true,
            ..tl_channel(2, "Broadcast group")
        };
        let bot = tl::types::User {
            bot: true,
            ..tl_user(6)
        };

        let cases = [
            (chat_peer(&client, tl_channel(1, "News")), "channel"),
            (chat_peer(&client, gigagroup), "supergroup"),
            (chat_peer(&client, megagroup(3, "Community")), "supergroup"),
            (chat_peer(&client, tl_chat(4, "Family")), "group"),
            (user_peer(&client, tl_user(5)), "user"),
            (user_peer(&client, bot), "bot"),
            (user_peer(&client, tl::types::UserEmpty { id: 7 }), "user"),
        ];

        for (peer, expected) in &cases {
            assert_eq!(
                chat_type(peer),
                Some(*expected),
                "peer {}",
                peer_raw_id(peer)
            );
        }
    }

    #[test]
    fn test_chat_title_falls_back_for_untitled_peers() {
        let client = offline_telegram_client();
        let named = tl::types::User {
            first_name: Some("Ann".to_string()),
            last_name: Some("Lee".to_string()),
            ..tl_user(1)
        };

        assert_eq!(
            chat_title(&chat_peer(&client, tl_channel(1, "News"))),
            "News"
        );
        assert_eq!(
            chat_title(&chat_peer(&client, tl_chat(2, "Family"))),
            "Family"
        );
        assert_eq!(
            chat_title(&chat_peer(&client, tl::types::ChatEmpty { id: 3 })),
            "Unknown"
        );
        assert_eq!(chat_title(&user_peer(&client, named)), "Ann Lee");
    }

    #[test]
    fn test_username_reads_each_peer_kind() {
        let client = offline_telegram_client();
        let channel = tl::types::Channel {
            username: Some("news".to_string()),
            ..tl_channel(1, "News")
        };
        let group = tl::types::Channel {
            username: Some("community".to_string()),
            ..megagroup(2, "Community")
        };
        let user = tl::types::User {
            username: Some("ann".to_string()),
            ..tl_user(3)
        };

        assert_eq!(
            username(&chat_peer(&client, channel)).as_deref(),
            Some("news")
        );
        assert_eq!(
            username(&chat_peer(&client, group)).as_deref(),
            Some("community")
        );
        assert_eq!(username(&chat_peer(&client, tl_chat(4, "Family"))), None);
        assert_eq!(username(&user_peer(&client, user)).as_deref(), Some("ann"));
    }

    #[test]
    fn test_members_count_by_peer_kind() {
        let client = offline_telegram_client();
        let channel = tl::types::Channel {
            participants_count: Some(120),
            ..tl_channel(1, "News")
        };
        let group = tl::types::Channel {
            participants_count: Some(300),
            ..megagroup(2, "Community")
        };
        let chat = tl::types::Chat {
            participants_count: 7,
            ..tl_chat(3, "Family")
        };
        let forbidden_channel = tl::types::ChannelForbidden {
            broadcast: false,
            megagroup: true,
            monoforum: false,
            id: 4,
            access_hash: 1,
            title: "Gone".to_string(),
            until_date: None,
        };
        let forbidden_chat = tl::types::ChatForbidden {
            id: 5,
            title: "Kicked".to_string(),
        };

        assert_eq!(members_count(&chat_peer(&client, channel)), Some(120));
        assert_eq!(members_count(&chat_peer(&client, group)), Some(300));
        assert_eq!(members_count(&chat_peer(&client, chat)), Some(7));
        assert_eq!(members_count(&chat_peer(&client, forbidden_channel)), None);
        assert_eq!(members_count(&chat_peer(&client, forbidden_chat)), None);
        assert_eq!(
            members_count(&chat_peer(&client, tl::types::ChatEmpty { id: 6 })),
            None
        );
        assert_eq!(members_count(&user_peer(&client, tl_user(7))), None);
    }

    fn flags(peer: &Peer) -> [bool; 4] {
        [
            is_verified(peer),
            is_restricted(peer),
            is_creator(peer),
            is_admin(peer),
        ]
    }

    #[test]
    fn test_flags_for_channels() {
        let client = offline_telegram_client();
        let owned = tl::types::Channel {
            verified: true,
            restricted: true,
            creator: true,
            ..tl_channel(1, "Mine")
        };
        let moderated = tl::types::Channel {
            admin_rights: admin_rights(),
            ..tl_channel(2, "Moderated")
        };

        assert_eq!(flags(&chat_peer(&client, owned)), [true, true, true, true]);
        assert_eq!(
            flags(&chat_peer(&client, moderated)),
            [false, false, false, true]
        );
        assert_eq!(
            flags(&chat_peer(&client, tl_channel(3, "Plain"))),
            [false; 4]
        );
    }

    #[test]
    fn test_flags_for_groups() {
        let client = offline_telegram_client();
        let created_chat = tl::types::Chat {
            creator: true,
            ..tl_chat(1, "Family")
        };
        let admin_chat = tl::types::Chat {
            admin_rights: admin_rights(),
            ..tl_chat(2, "Work")
        };
        let supergroup = tl::types::Channel {
            verified: true,
            restricted: true,
            admin_rights: admin_rights(),
            ..megagroup(3, "Community")
        };
        let owned_supergroup = tl::types::Channel {
            creator: true,
            ..megagroup(4, "Mine")
        };
        let forbidden = tl::types::ChatForbidden {
            id: 5,
            title: "Kicked".to_string(),
        };

        assert_eq!(
            flags(&chat_peer(&client, created_chat)),
            [false, false, true, true]
        );
        assert_eq!(
            flags(&chat_peer(&client, admin_chat)),
            [false, false, false, true]
        );
        assert_eq!(
            flags(&chat_peer(&client, supergroup)),
            [true, true, false, true]
        );
        assert_eq!(
            flags(&chat_peer(&client, owned_supergroup)),
            [false, false, true, true]
        );
        assert_eq!(flags(&chat_peer(&client, forbidden)), [false; 4]);
    }

    #[test]
    fn test_flags_for_users() {
        let client = offline_telegram_client();
        let verified = tl::types::User {
            verified: true,
            restricted: true,
            ..tl_user(1)
        };

        assert_eq!(
            flags(&user_peer(&client, verified)),
            [true, true, false, false]
        );
        assert_eq!(
            flags(&user_peer(&client, tl::types::UserEmpty { id: 2 })),
            [false; 4]
        );
    }

    #[test]
    fn test_peer_id_for_every_chat_variant() {
        let client = offline_telegram_client();
        let forbidden_channel = tl::types::ChannelForbidden {
            broadcast: false,
            megagroup: true,
            monoforum: false,
            id: 15,
            access_hash: 1,
            title: "Gone".to_string(),
            until_date: None,
        };
        let forbidden_chat = tl::types::ChatForbidden {
            id: 13,
            title: "Kicked".to_string(),
        };

        let ids = [
            peer_raw_id(&chat_peer(&client, tl_channel(10, "News"))),
            peer_raw_id(&chat_peer(&client, tl::types::ChatEmpty { id: 11 })),
            peer_raw_id(&chat_peer(&client, tl_chat(12, "Family"))),
            peer_raw_id(&chat_peer(&client, forbidden_chat)),
            peer_raw_id(&chat_peer(&client, megagroup(14, "Community"))),
            peer_raw_id(&chat_peer(&client, forbidden_channel)),
            peer_raw_id(&user_peer(&client, tl_user(16))),
        ];

        assert_eq!(ids, [10, 11, 12, 13, 14, 15, 16]);
    }

    #[test]
    fn test_extract_unread_count_sums_folder_counters() {
        let client = offline_telegram_client();
        let dialog = |raw| Dialog {
            raw,
            peer: user_peer(&client, tl_user(1)),
            last_message: None,
        };

        assert_eq!(extract_unread_count(&dialog(dialog_raw(5))), 5);
        assert_eq!(extract_unread_count(&dialog(folder_raw(2, 3))), 5);
    }

    #[test]
    fn test_chat_record_from_dialog_collects_metadata() {
        let client = offline_telegram_client();
        let group = tl::types::Channel {
            username: Some("community".to_string()),
            participants_count: Some(42),
            verified: true,
            creator: true,
            ..megagroup(77, "Community")
        };
        let dialog = Dialog {
            raw: dialog_raw(3),
            peer: chat_peer(&client, group),
            last_message: Some(message_at(&client, 1_700_000_000)),
        };

        let record = ChatRecord::from_dialog(&dialog).expect("record");

        assert_eq!(record.id, -1_000_000_000_077);
        assert_eq!(record.title, "Community");
        assert_eq!(record.username.as_deref(), Some("community"));
        assert_eq!(record.chat_type, "supergroup");
        assert_eq!(record.members_count, Some(42));
        assert_eq!(record.unread_count, 3);
        assert_eq!(
            record.last_message,
            chrono::DateTime::from_timestamp(1_700_000_000, 0).map(|dt| dt.naive_utc())
        );
        assert!(record.is_verified);
        assert!(!record.is_restricted);
        assert!(record.is_creator);
        assert!(record.is_admin);
    }

    #[test]
    fn test_chat_record_from_dialog_without_last_message() {
        let client = offline_telegram_client();
        let dialog = Dialog {
            raw: dialog_raw(0),
            peer: user_peer(&client, tl_user(5)),
            last_message: None,
        };

        let record = ChatRecord::from_dialog(&dialog).expect("record");

        assert_eq!(record.chat_type, "user");
        assert_eq!(record.last_message, None);
    }

    fn opts(vars: &[(&str, &str)]) -> Result<mysql_async::Opts> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        mysql_opts(|key| vars.get(key).cloned()).map(mysql_async::Opts::from)
    }

    #[test]
    fn test_mysql_opts_defaults_when_unset() {
        let opts = opts(&[]).expect("opts");

        assert_eq!(opts.ip_or_hostname(), "localhost");
        assert_eq!(opts.tcp_port(), 3306);
        assert_eq!(opts.db_name(), Some("pythorust_tg"));
        assert_eq!(opts.user(), Some("pythorust_tg"));
        assert_eq!(opts.pass(), Some(""));
    }

    #[test]
    fn test_mysql_opts_reads_every_setting() {
        let opts = opts(&[
            ("MYSQL_HOST", "db.internal"),
            ("MYSQL_PORT", "3307"),
            ("MYSQL_DATABASE", "chats"),
            ("MYSQL_USER", "exporter"),
            ("MYSQL_PASSWORD", "s3cret"),
        ])
        .expect("opts");

        assert_eq!(opts.ip_or_hostname(), "db.internal");
        assert_eq!(opts.tcp_port(), 3307);
        assert_eq!(opts.db_name(), Some("chats"));
        assert_eq!(opts.user(), Some("exporter"));
        assert_eq!(opts.pass(), Some("s3cret"));
    }

    #[test]
    fn test_mysql_pool_from_env_only_fails_on_invalid_port() {
        // Building the pool never connects; only an unparsable MYSQL_PORT is an error.
        let port_is_valid = std::env::var("MYSQL_PORT").map_or(true, |p| p.parse::<u16>().is_ok());

        assert_eq!(mysql_pool_from_env().is_ok(), port_is_valid);
    }

    #[test]
    fn test_mysql_opts_rejects_invalid_port() {
        let result = opts(&[("MYSQL_PORT", "not-a-port")]);

        assert!(matches!(
            result,
            Err(Error::ConnectionError(msg)) if msg.starts_with("Invalid MYSQL_PORT")
        ));
    }
}
