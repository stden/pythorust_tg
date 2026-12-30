//! Shared MySQL archive schema and Telegram observation mapping.
use super::metrics::{Pending, LATENCY, ROWS};
use anyhow::{Context, Result};
use grammers_client::{media::Media, message::Message};
use grammers_session::types::PeerId;
use grammers_tl_types as tl;
use mysql_async::{params, prelude::Queryable, Conn, Opts, OptsBuilder, Pool};
use std::env;

const MIGRATION: &str = include_str!("../../migrations/005_telegram_archive.sql");

pub fn pool() -> Result<Pool> {
    if let Ok(url) = env::var("DATABASE_URL") {
        return Ok(Pool::new(Opts::from_url(&url)?));
    }
    let opts = OptsBuilder::default()
        .ip_or_hostname(env::var("MYSQL_HOST").unwrap_or_else(|_| "localhost".to_owned()))
        .tcp_port(
            env::var("MYSQL_PORT")
                .unwrap_or_else(|_| "3306".into())
                .parse()
                .context("invalid MYSQL_PORT")?,
        )
        .db_name(Some(
            env::var("MYSQL_DATABASE").unwrap_or_else(|_| "pythorust_tg".to_owned()),
        ))
        .user(Some(
            env::var("MYSQL_USER").unwrap_or_else(|_| "pythorust_tg".to_owned()),
        ))
        .pass(Some(
            env::var("MYSQL_PASSWORD").context("MYSQL_PASSWORD is required")?,
        ));
    Ok(Pool::new(opts))
}

pub async fn init(conn: &mut Conn) -> mysql_async::Result<()> {
    for statement in MIGRATION
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        conn.query_drop(statement).await?;
    }
    Ok(())
}

pub(crate) fn reactions(message: &Message) -> Option<Vec<(String, i32)>> {
    let tl::enums::Message::Message(raw) = &message.raw else {
        return None;
    };
    let tl::enums::MessageReactions::Reactions(reactions) = raw.reactions.as_ref()?;
    Some(
        reactions
            .results
            .iter()
            .map(|count| {
                let tl::enums::ReactionCount::Count(count) = count;
                let name = match &count.reaction {
                    tl::enums::Reaction::Emoji(emoji) => emoji.emoticon.clone(),
                    tl::enums::Reaction::CustomEmoji(custom) => {
                        format!("custom:{}", custom.document_id)
                    }
                    tl::enums::Reaction::Paid => "paid".to_owned(),
                    tl::enums::Reaction::Empty => "empty".to_owned(),
                };
                (name, count.count)
            })
            .collect(),
    )
}

/// One autocommit acknowledgement per source message. NULL counters mean unobserved.
/// Telegram's edit timestamp guards content, observation time guards volatile counts.
pub async fn save_message(
    conn: &mut Conn,
    account_id: i64,
    chat_id: i64,
    title: &str,
    message: &Message,
    observed_at: i64,
) -> Result<()> {
    let forward = message.forward_header().and_then(|header| {
        let tl::enums::MessageFwdHeader::Header(header) = header;
        header
            .from_id
            .and_then(|id| PeerId::from(id).bot_api_dialog_id())
    });
    let media = message.media().map(|media| match media {
        Media::Photo(_) => "photo",
        Media::Document(_) => "document",
        _ => "other",
    });
    let version = message
        .edit_date()
        .unwrap_or_else(|| message.date())
        .as_second();
    let breakdown = reactions(message)
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let _timer = LATENCY.with_label_values(&["mysql"]).start_timer();
    let mut pending = Pending::new("mysql", 1);
    conn.exec_drop(
        r#"INSERT INTO telegram_messages_v2
        (account_id,chat_id,id,chat_title,sender_id,sender_name,message_text,date,reply_to_msg_id,
        forward_from_id,views,forwards,reactions_count,reactions_json,media_type,source_version,observed_at)
        VALUES (:account,:chat,:id,:title,:sender,:name,:text,:date,:reply,
        :forward,:views,:forwards,:count,:reactions,:media,:version,:observed)
        ON DUPLICATE KEY UPDATE
        message_text = IF(:version > source_version OR (:version = source_version AND :observed >= observed_at), :text, message_text),
        media_type = IF(:version > source_version OR (:version = source_version AND :observed >= observed_at), :media, media_type),
        chat_title = IF(:observed >= observed_at, :title, chat_title),
        sender_id = IF(:observed >= observed_at, COALESCE(:sender, sender_id), sender_id),
        sender_name = IF(:observed >= observed_at, COALESCE(:name, sender_name), sender_name),
        forward_from_id = IF(:observed >= observed_at, COALESCE(:forward, forward_from_id), forward_from_id),
        views = IF(:observed >= observed_at, COALESCE(:views, views), views),
        forwards = IF(:observed >= observed_at, COALESCE(:forwards, forwards), forwards),
        reactions_count = IF(:observed >= observed_at, COALESCE(:count, reactions_count), reactions_count),
        reactions_json = IF(:observed >= observed_at, COALESCE(:reactions, reactions_json), reactions_json),
        source_version = GREATEST(source_version,:version),
        observed_at = GREATEST(observed_at,:observed)"#,
        params! {
            "account" => account_id, "chat" => chat_id, "id" => message.id(), "title" => title,
            "sender" => message.sender_id().and_then(PeerId::bot_api_dialog_id),
            "name" => message.sender().map(crate::chat::peer_name),
            "text" => message.text(), "date" => crate::chat::message_date(message).naive_utc(),
            "reply" => message.reply_to_message_id(), "forward" => forward,
            "views" => message.view_count(), "forwards" => message.forward_count(),
            "count" => message.reaction_count(), "reactions" => breakdown, "media" => media,
            "version" => version, "observed" => observed_at,
        },
    )
    .await
    .inspect_err(|_| ROWS.with_label_values(&["mysql","failed"]).inc())?;
    pending.done(1);
    ROWS.with_label_values(&["mysql", "confirmed"]).inc();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{message_from_raw, offline_telegram_client, tl_message};

    fn observed(count: i32) -> tl::types::Message {
        tl::types::Message {
            id: 33,
            message: "Production index contract test".into(),
            forwards: Some(count),
            views: Some(count),
            reactions: Some(
                tl::types::MessageReactions {
                    min: false,
                    can_see_list: false,
                    reactions_as_tags: false,
                    results: if count == 0 {
                        vec![]
                    } else {
                        vec![tl::types::ReactionCount {
                            chosen_order: None,
                            count,
                            reaction: tl::enums::Reaction::Paid,
                        }
                        .into()]
                    },
                    recent_reactions: None,
                    top_reactors: None,
                }
                .into(),
            ),
            ..tl_message(1_700_000_000)
        }
    }

    #[tokio::test]
    async fn test_absent_reactions_differ_from_observed_zero() {
        let client = offline_telegram_client();
        assert_eq!(reactions(&message_from_raw(&client, tl_message(0))), None);
        assert_eq!(
            reactions(&message_from_raw(&client, observed(0))),
            Some(vec![])
        );
        assert_eq!(
            reactions(&message_from_raw(&client, observed(7))),
            Some(vec![("paid".into(), 7)])
        );

        let mut mixed = observed(1);
        if let Some(tl::enums::MessageReactions::Reactions(ref mut mr)) = mixed.reactions {
            mr.results = vec![
                tl::types::ReactionCount {
                    chosen_order: None,
                    count: 2,
                    reaction: tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
                        emoticon: "🔥".into(),
                    }),
                }
                .into(),
                tl::types::ReactionCount {
                    chosen_order: None,
                    count: 3,
                    reaction: tl::enums::Reaction::CustomEmoji(tl::types::ReactionCustomEmoji {
                        document_id: 999,
                    }),
                }
                .into(),
                tl::types::ReactionCount {
                    chosen_order: None,
                    count: 1,
                    reaction: tl::enums::Reaction::Empty,
                }
                .into(),
            ];
        }
        assert_eq!(
            reactions(&message_from_raw(&client, mixed)),
            Some(vec![
                ("🔥".into(), 2),
                ("custom:999".into(), 3),
                ("empty".into(), 1),
            ])
        );

        let service = message_from_raw(
            &client,
            tl::types::MessageService {
                out: false,
                mentioned: false,
                media_unread: false,
                reactions_are_possible: false,
                silent: false,
                post: false,
                legacy: false,
                id: 5,
                from_id: None,
                peer_id: tl::types::PeerUser { user_id: 1 }.into(),
                saved_peer_id: None,
                reply_to: None,
                date: 0,
                action: tl::enums::MessageAction::Empty,
                reactions: None,
                ttl_period: None,
            },
        );
        assert_eq!(reactions(&service), None);
    }

    #[test]
    fn test_pool_builds_from_database_url() {
        if crate::test_support::isolated(&[("DATABASE_URL", Some("mysql://u:p@127.0.0.1:3306/db"))])
        {
            assert!(pool().is_ok());
        }
    }

    #[test]
    fn test_pool_builds_from_mysql_env() {
        if crate::test_support::isolated(&[
            ("DATABASE_URL", None),
            ("MYSQL_HOST", Some("127.0.0.1")),
            ("MYSQL_PORT", Some("3307")),
            ("MYSQL_DATABASE", Some("db")),
            ("MYSQL_USER", Some("user")),
            ("MYSQL_PASSWORD", Some("pass")),
        ]) {
            assert!(pool().is_ok());
        }
    }

    #[test]
    fn test_pool_rejects_invalid_mysql_port() {
        if crate::test_support::isolated(&[
            ("DATABASE_URL", None),
            ("MYSQL_PORT", Some("bad-port")),
            ("MYSQL_PASSWORD", Some("pass")),
        ]) {
            assert!(pool().is_err());
        }
    }

    #[test]
    fn test_pool_requires_mysql_password() {
        if crate::test_support::isolated(&[("DATABASE_URL", None), ("MYSQL_PASSWORD", None)]) {
            assert!(pool().is_err());
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable TEST_INDEX_MYSQL_URL"]
    async fn test_mysql_archive_repeated_migration_and_observations() -> Result<()> {
        let pool = Pool::new(Opts::from_url(&env::var("TEST_INDEX_MYSQL_URL")?)?);
        let mut conn = pool.get_conn().await?;
        conn.query_drop("CREATE TEMPORARY TABLE telegram_messages (id BIGINT, chat_id BIGINT, PRIMARY KEY (id,chat_id))").await?;
        conn.query_drop("INSERT INTO telegram_messages VALUES (99,1)")
            .await?;
        init(&mut conn).await?;
        init(&mut conn).await?;
        assert_eq!(
            conn.query_first::<i64, _>("SELECT id FROM telegram_messages")
                .await?,
            Some(99)
        );
        conn.query_drop("START TRANSACTION").await?;
        let client = offline_telegram_client();
        let initial = message_from_raw(&client, observed(9));
        let unknown = message_from_raw(
            &client,
            tl::types::Message {
                id: 33,
                message: "Edited".into(),
                edit_date: Some(1_700_000_001),
                ..tl_message(1_700_000_000)
            },
        );
        let zero = message_from_raw(&client, observed(0));
        for (msg, seen) in [(&initial, 1), (&initial, 1), (&unknown, 2)] {
            save_message(&mut conn, 1, -7, "Test", msg, seen).await?;
        }
        let query="SELECT message_text, views, forwards, reactions_count, reactions_json FROM telegram_messages_v2 WHERE account_id=1";
        type Counts = (String, i32, i32, i32, String);
        assert_eq!(
            conn.query::<Counts, _>(query).await?,
            vec![("Edited".into(), 9, 9, 9, r#"[["paid",9]]"#.into())]
        );
        save_message(&mut conn, 1, -7, "Test", &zero, 3).await?;
        save_message(&mut conn, 1, -7, "Test", &initial, 1).await?;
        save_message(&mut conn, 2, -7, "Test", &initial, 4).await?;
        assert_eq!(
            conn.query::<Counts, _>(query).await?,
            vec![("Edited".into(), 0, 0, 0, "[]".into())]
        );
        let count="SELECT COUNT(*) FROM telegram_messages_v2 WHERE account_id IN (1,2) AND chat_id=-7 AND id=33";
        assert_eq!(conn.query_first::<u64, _>(count).await?, Some(2));
        conn.query_drop("ROLLBACK").await?;
        Ok(())
    }
}
