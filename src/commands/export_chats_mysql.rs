//! Export all Telegram dialogs into MySQL (`telegram_chats` table).
//!
//! Mirrors the behavior of the Python script `export_chats_to_mysql.py` but in Rust.

use crate::history::ChatHistory;
use chrono::NaiveDateTime;
use grammers_client::peer::{Dialog, Peer};
use grammers_tl_types as tl;
use mysql_async::{params, prelude::Queryable, OptsBuilder, Pool};
use tracing::{info, warn};

use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};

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

    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    let pool = mysql_pool_from_env()?;
    export_dialogs(&client, &pool, max_dialogs).await
}

async fn export_dialogs(
    client: &grammers_client::Client,
    pool: &Pool,
    max_dialogs: usize,
) -> Result<()> {
    let mut conn = pool
        .get_conn()
        .await
        .map_err(|e| Error::ConnectionError(e.to_string()))?;

    let mut dialogs = client.dialog_history();
    let mut processed = 0usize;
    let mut inserted = 0u64;
    let mut updated = 0u64;
    let mut skipped = 0usize;

    info!("Fetching dialogs from Telegram...");

    while let Some(dialog) = dialogs.next().await? {
        if max_dialogs > 0 && processed >= max_dialogs {
            break;
        }

        let record = ChatRecord::from_dialog(&dialog);
        match insert_chat(&mut conn, &record).await {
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
                skipped += 1;
                warn!(
                    "Failed to upsert chat {} (id {}): {}",
                    record.title, record.id, err
                );
            }
        }
    }

    info!(
        "Export finished: {} processed ({} inserted, {} updated, {} skipped)",
        processed, inserted, updated, skipped
    );

    conn.disconnect().await.ok();
    Ok(())
}

async fn insert_chat(conn: &mut mysql_async::Conn, chat: &ChatRecord) -> Result<u64> {
    const SQL: &str = r#"
        INSERT INTO telegram_chats
        (id, title, username, chat_type, members_count, unread_count,
         last_message_date, is_verified, is_restricted, is_creator, is_admin)
        VALUES (:id, :title, :username, :chat_type, :members_count, :unread_count,
                :last_message_date, :is_verified, :is_restricted, :is_creator, :is_admin)
        ON DUPLICATE KEY UPDATE
            title = VALUES(title),
            username = VALUES(username),
            members_count = VALUES(members_count),
            unread_count = VALUES(unread_count),
            last_message_date = VALUES(last_message_date),
            is_verified = VALUES(is_verified),
            is_restricted = VALUES(is_restricted),
            is_creator = VALUES(is_creator),
            is_admin = VALUES(is_admin),
            updated_at = CURRENT_TIMESTAMP
    "#;

    conn.exec_drop(
        SQL,
        params! {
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
    fn from_dialog(dialog: &Dialog) -> Self {
        Self {
            id: peer_id(&dialog.peer),
            title: chat_title(&dialog.peer),
            username: username(&dialog.peer),
            chat_type: chat_type(&dialog.peer).to_string(),
            members_count: members_count(&dialog.peer),
            unread_count: extract_unread_count(dialog),
            last_message: dialog
                .last_message
                .as_ref()
                .map(|msg| msg.date().naive_utc()),
            is_verified: is_verified(&dialog.peer),
            is_restricted: is_restricted(&dialog.peer),
            is_creator: is_creator(&dialog.peer),
            is_admin: is_admin(&dialog.peer),
        }
    }
}

fn chat_type(peer: &Peer) -> &'static str {
    match peer {
        Peer::Channel(channel) => {
            if channel.raw.megagroup || channel.raw.gigagroup {
                "supergroup"
            } else {
                "channel"
            }
        }
        Peer::Group(group) => {
            if group.is_megagroup() {
                "supergroup"
            } else {
                "group"
            }
        }
        Peer::User(user) => {
            let is_bot = matches!(&user.raw, tl::enums::User::User(u) if u.bot);
            if is_bot {
                "bot"
            } else {
                "user"
            }
        }
    }
}

fn chat_title(peer: &Peer) -> String {
    match peer {
        Peer::Channel(c) => c.title().to_string(),
        Peer::Group(g) => g.title().unwrap_or("Unknown").to_string(),
        Peer::User(u) => u.full_name(),
    }
}

fn username(peer: &Peer) -> Option<String> {
    match peer {
        Peer::Channel(c) => c.username().map(|u| u.to_string()),
        Peer::Group(g) => g.username().map(|u| u.to_string()),
        Peer::User(u) => u.username().map(|u| u.to_string()),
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
        },
        Peer::User(_) => None,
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
    }
}

fn is_creator(peer: &Peer) -> bool {
    match peer {
        Peer::Channel(channel) => channel.raw.creator,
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
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Chat(chat) => chat.admin_rights.is_some() || chat.creator,
            tl::enums::Chat::Channel(chat) => chat.admin_rights.is_some() || chat.creator,
            _ => false,
        },
        Peer::User(_) => false,
    }
}

fn peer_id(peer: &Peer) -> i64 {
    match peer {
        Peer::Channel(c) => c.raw.id,
        Peer::Group(g) => match &g.raw {
            tl::enums::Chat::Empty(c) => c.id,
            tl::enums::Chat::Chat(c) => c.id,
            tl::enums::Chat::Forbidden(c) => c.id,
            tl::enums::Chat::Channel(c) => c.id,
            tl::enums::Chat::ChannelForbidden(c) => c.id,
        },
        Peer::User(u) => u.raw.id(),
    }
}

fn extract_unread_count(dialog: &Dialog) -> i32 {
    match &dialog.raw {
        tl::enums::Dialog::Dialog(d) => d.unread_count,
        tl::enums::Dialog::Folder(folder) => {
            folder.unread_muted_messages_count + folder.unread_unmuted_messages_count
        }
    }
}

fn mysql_pool_from_env() -> Result<Pool> {
    let host = std::env::var("MYSQL_HOST").unwrap_or_else(|_| "localhost".to_string());
    let port: u16 = std::env::var("MYSQL_PORT")
        .unwrap_or_else(|_| "3306".to_string())
        .parse()
        .map_err(|e| Error::ConnectionError(format!("Invalid MYSQL_PORT: {}", e)))?;
    let database = std::env::var("MYSQL_DATABASE").unwrap_or_else(|_| "pythorust_tg".to_string());
    let user = std::env::var("MYSQL_USER").unwrap_or_else(|_| "pythorust_tg".to_string());
    let password = std::env::var("MYSQL_PASSWORD").unwrap_or_default();

    let opts = OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(port)
        .db_name(Some(database))
        .user(Some(user))
        .pass(Some(password));

    Ok(Pool::new(opts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::fixture;
    use crate::test_support::isolated;
    use grammers_client::peer::Group;

    #[tokio::test]
    async fn test_export_without_session_stops_before_database_access() -> anyhow::Result<()> {
        if isolated(&[
            ("TELEGRAM_LOCK_FILE", None),
            ("MYSQL_HOST", None),
            ("MYSQL_PORT", None),
            ("MYSQL_DATABASE", None),
            ("MYSQL_USER", None),
            ("MYSQL_PASSWORD", None),
        ]) {
            assert!(matches!(run(1).await, Err(Error::SessionNotFound(_))));
            // The default pool is lazy and does not require a running database.
            mysql_pool_from_env()?.disconnect().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_export_rejects_out_of_range_mysql_port() -> Result<()> {
        if isolated(&[("MYSQL_PORT", Some("65536"))]) {
            drop(crate::session::create_session().await?);
            let result = fixture::with_history(fixture::sample().await, run(1)).await;
            assert!(matches!(
                result,
                Err(Error::ConnectionError(message)) if message.contains("Invalid MYSQL_PORT")
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_export_reports_connection_error_for_closed_pool() -> anyhow::Result<()> {
        let pool = Pool::new(OptsBuilder::default());
        pool.clone().disconnect().await?;
        let client = fixture::disconnected_client();
        let err = export_dialogs(&client, &pool, 0).await.unwrap_err();
        assert!(matches!(err, Error::ConnectionError(_)));
        Ok(())
    }

    #[tokio::test]
    async fn test_unavailable_groups_preserve_identity_without_inventing_members() {
        let history = fixture::sample().await;
        let mut dialog = history.dialogs[1].clone();
        for (raw, id, title, kind) in [
            (
                tl::types::ChatEmpty { id: 41 }.into(),
                41,
                "Unknown",
                "group",
            ),
            (
                tl::types::ChatForbidden {
                    id: 42,
                    title: "Closed".into(),
                }
                .into(),
                42,
                "Closed",
                "group",
            ),
            (
                tl::types::ChannelForbidden {
                    broadcast: false,
                    megagroup: true,
                    monoforum: false,
                    id: 43,
                    access_hash: 0,
                    title: "Private".into(),
                    until_date: None,
                }
                .into(),
                43,
                "Private",
                "supergroup",
            ),
        ] {
            dialog.peer = Peer::Group(Group::from_raw(&history.client, raw));
            let chat = ChatRecord::from_dialog(&dialog);
            assert_eq!(chat.id, id);
            assert_eq!(chat.title, title);
            assert_eq!(chat.chat_type, kind);
            assert_eq!(chat.members_count, None);
            assert!(!chat.is_admin && !chat.is_creator && !chat.is_verified && !chat.is_restricted);
        }
    }

    #[tokio::test]
    async fn test_folder_combines_unread_messages_and_preserves_group_metadata() {
        let history = fixture::sample().await;
        let group = fixture::basic_group();
        let folder = tl::types::DialogFolder {
            pinned: false,
            folder: tl::types::Folder {
                id: 1,
                title: "Work".into(),
                photo: None,
                autofill_new_broadcasts: false,
                autofill_public_groups: false,
                autofill_new_correspondents: false,
            }
            .into(),
            peer: tl::types::PeerChat { chat_id: group.id }.into(),
            top_message: 3,
            unread_muted_peers_count: 1,
            unread_unmuted_peers_count: 1,
            unread_muted_messages_count: 3,
            unread_unmuted_messages_count: 6,
        };
        let chat = ChatRecord::from_dialog(&Dialog {
            raw: folder.into(),
            peer: Peer::Group(Group::from_raw(&history.client, group.into())),
            last_message: None,
        });
        assert_eq!(
            (chat.id, chat.members_count, chat.unread_count),
            (22, Some(7), 9)
        );
        assert_eq!(chat.chat_type, "group");
        assert!(chat.is_creator && chat.is_admin);
        assert_eq!(chat.last_message, None);
    }

    #[tokio::test]
    async fn test_dialog_metadata_distinguishes_bots_and_supergroups() {
        let mut history = fixture::sample_with_user(Some("ada"), true).await;
        history
            .dialogs
            .push(fixture::uncached_dialog(&history.client));
        for dialog in &mut history.dialogs {
            if let Peer::User(user) = &mut dialog.peer {
                if let tl::enums::User::User(raw) = &mut user.raw {
                    raw.verified = true;
                }
            }
        }
        let bot = ChatRecord::from_dialog(&history.dialogs[0]);
        assert_eq!(bot.chat_type, "bot");
        assert!(bot.is_verified);
        assert_eq!(bot.members_count, None);
        let uncached = ChatRecord::from_dialog(history.dialogs.last().unwrap());
        assert_eq!(uncached.chat_type, "user");
        assert!(!uncached.is_verified);

        let mut dialog = history.dialogs[2].clone();
        let mut channel = history
            .dialogs
            .into_iter()
            .find_map(|dialog| match dialog.peer {
                Peer::Channel(channel) => Some(channel),
                _ => None,
            })
            .expect("fixture channel");
        channel.raw.megagroup = true;
        channel.raw.creator = true;
        channel.raw.restricted = true;
        channel.raw.verified = true;
        channel.raw.username = Some("news".into());
        channel.raw.participants_count = Some(51);
        let mut group = channel.raw.clone();
        group.broadcast = false;
        dialog.peer = Peer::Channel(channel);
        let public = ChatRecord::from_dialog(&dialog);
        dialog.peer = Peer::Group(Group::from_raw(&history.client, group.into()));
        let private = ChatRecord::from_dialog(&dialog);
        for chat in [public, private] {
            assert_eq!(chat.chat_type, "supergroup");
            assert_eq!(chat.id, 33);
            assert_eq!(chat.username.as_deref(), Some("news"));
            assert_eq!(chat.members_count, Some(51));
            assert!(chat.is_creator && chat.is_admin && chat.is_verified && chat.is_restricted);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_export_limits_upserts_and_continues_after_row_errors() -> anyhow::Result<()> {
        use crate::analytics::database_tests::Database;

        if !Database::available() {
            return Ok(());
        }
        let (_db, pool) = Database::start().await?;
        let mut conn = pool.get_conn().await?;
        // Reject the middle dialog to verify that the export continues with the next one.
        conn.query_drop(
            "CREATE TABLE telegram_chats (
                id BIGINT PRIMARY KEY CHECK (id <> 22), title VARCHAR(255),
                username VARCHAR(255), chat_type VARCHAR(50), members_count INT,
                unread_count INT, last_message_date DATETIME, is_verified BOOLEAN,
                is_restricted BOOLEAN, is_creator BOOLEAN, is_admin BOOLEAN,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .await?;
        // Freeze updated_at so an identical re-export is a no-op even across a clock tick.
        conn.query_drop(
            "CREATE TRIGGER freeze_timestamp BEFORE UPDATE ON telegram_chats
             FOR EACH ROW SET NEW.updated_at = OLD.updated_at",
        )
        .await?;
        let history = fixture::sample().await;
        let client = history.client.clone();
        let logs = crate::test_support::capture_logs();
        fixture::with_history(history, async {
            export_dialogs(&client, &pool, 1).await?;
            let ids: Vec<i64> = conn.query("SELECT id FROM telegram_chats").await?;
            assert_eq!(ids, [11]);
            export_dialogs(&client, &pool, 1).await?;
            assert!(logs
                .text()
                .contains("1 processed (0 inserted, 0 updated, 0 skipped)"));
            conn.query_drop("UPDATE telegram_chats SET title='stale', username=NULL, is_admin=1")
                .await?;
            export_dialogs(&client, &pool, 0).await?;
            type ExportedRow = (i64, String, Option<String>, String, bool);
            let rows: Vec<ExportedRow> = conn.query(
                "SELECT id, title, username, chat_type, is_admin FROM telegram_chats ORDER BY id"
            ).await?;
            assert_eq!(rows.len(), 2);
            assert_eq!(
                rows[0],
                (11, "Ada".into(), Some("ada".into()), "user".into(), false)
            );
            assert_eq!(rows[1].0, 33);
            assert_eq!(rows[1].1, "News");
            assert_eq!(rows[1].3, "channel");
            anyhow::Ok(())
        })
        .await?;
        let output = logs.text();
        assert!(output.contains("Failed to upsert chat Team (id 22)"));
        assert!(output.contains("2 processed (1 inserted, 1 updated, 1 skipped)"));
        drop(conn);
        pool.disconnect().await?;
        Ok(())
    }
}
