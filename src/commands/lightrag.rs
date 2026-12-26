//! LightRAG command helpers (Rust port of `analyze_with_lightrag.py`).
//!
//! - Loads messages from MySQL (`telegram_messages_v2`, `telegram_chats_v2`)
//! - Builds documents with reactions and engagement
//! - Builds a lightweight RAG index with internal LightRAG

use crate::{domain::MessageKey, lightrag::retriever::Document};
use anyhow::{Context, Result};
use chrono::NaiveDateTime;
use mysql_async::{
    params,
    prelude::{FromValue, Queryable},
    OptsBuilder, Pool, Row,
};
use tracing::{info, warn};

use crate::lightrag::{LightRAGConfig, LightRAGRetriever, RetrievalMode};

/// Type alias for the message row tuple to reduce complexity
type MessageRowTuple = (
    i64,
    i64,
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    NaiveDateTime,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Default number of messages to index.
pub const DEFAULT_LIMIT: usize = 3000;
/// Default batch size for embedding calls.
pub const DEFAULT_BATCH_SIZE: usize = 48;

/// Message fetched from MySQL for RAG.
#[derive(Debug, Clone)]
pub struct RagMessage {
    pub account_id: i64,
    pub chat_id: i64,
    pub source_version: i64,
    pub message_id: i64,
    pub chat_title: String,
    pub sender_name: Option<String>,
    pub message_text: String,
    pub date: NaiveDateTime,
    pub reactions_count: Option<u32>,
    pub reactions_raw: Option<String>,
    pub views: Option<u32>,
    pub forwards: Option<u32>,
    pub reply_to_msg_id: Option<i64>,
}

/// Map CLI/ENV string to retrieval mode (keeps Python parity).
pub fn mode_from_str(value: &str) -> RetrievalMode {
    match value.to_lowercase().as_str() {
        "vector" | "naive" => RetrievalMode::VectorOnly,
        "graph" | "local" => RetrievalMode::GraphOnly,
        _ => RetrievalMode::Hybrid, // hybrid / global
    }
}

/// Load the original eligible messages and explicit edits that retire earlier chunks.
pub async fn load_messages(limit: usize) -> Result<Vec<RagMessage>> {
    let pool = mysql_pool_from_env()?;
    load_messages_from_pool(&pool, limit).await
}

async fn load_messages_from_pool(pool: &Pool, limit: usize) -> Result<Vec<RagMessage>> {
    let mut conn = pool
        .get_conn()
        .await
        .context("failed to connect to MySQL")?;

    let sql = r#"
        SELECT
            tm.account_id, tm.chat_id, tm.source_version, tm.id as message_id,
            COALESCE(tc.title,tm.chat_title) as chat_title,
            tm.sender_name,
            CASE WHEN LENGTH(tm.message_text)>20 AND tm.message_text NOT LIKE 'http%'
                 THEN tm.message_text ELSE '' END as message_text,
            tm.date,
            tm.reactions_count,
            tm.reactions_json,
            tm.views,
            tm.forwards,
            tm.reply_to_msg_id
        FROM telegram_messages_v2 tm
        LEFT JOIN telegram_chats_v2 tc ON tm.account_id=tc.account_id AND tm.chat_id = tc.id
        WHERE tm.message_text IS NOT NULL
          AND ((LENGTH(tm.message_text)>20 AND tm.message_text NOT LIKE 'http%')
               OR tm.source_version > TIMESTAMPDIFF(SECOND,'1970-01-01',tm.date))
        ORDER BY tm.reactions_count DESC, tm.date DESC, tm.account_id DESC, tm.chat_id DESC, tm.id DESC
        LIMIT :limit
    "#;

    let rows: Vec<Row> = conn
        .exec(sql, params! { "limit" => limit as u64 })
        .await
        .context("failed to fetch messages from MySQL")?;

    let messages = collect_messages(
        rows.into_iter()
            .map(row_to_message)
            .collect::<Result<Vec<_>>>()?,
    );

    drop(conn);
    info!("Loaded {} messages from MySQL", messages.len());
    Ok(messages)
}

/// A previously indexed message can become ineligible after an edit. Carry an
/// explicit blank replacement for that key. Omitted rows always stay untouched.
fn collect_messages(rows: impl IntoIterator<Item = Option<RagMessage>>) -> Vec<RagMessage> {
    let mut messages = Vec::new();
    for row in rows {
        match row {
            Some(mut msg) => {
                msg.message_text = msg.message_text.trim().to_string();
                if msg.message_text.is_empty()
                    && msg.source_version <= msg.date.and_utc().timestamp()
                {
                    continue;
                }
                messages.push(msg);
            }
            None => warn!("Skipping malformed row from database"),
        }
    }
    messages
}

/// Build LightRAG index from messages (batched to reduce API calls).
pub async fn build_retriever(
    messages: &[RagMessage],
    batch_size: usize,
) -> Result<LightRAGRetriever> {
    let mut rag = LightRAGRetriever::new(LightRAGConfig::default());

    index_messages(&mut rag, messages, batch_size).await?;
    Ok(rag)
}

/// Each batch is independently durable. On failure, a retry resumes from stored document versions.
pub async fn index_messages(
    rag: &mut LightRAGRetriever,
    messages: &[RagMessage],
    batch_size: usize,
) -> Result<usize> {
    let mut embedded = 0;
    let mut confirmed = 0;
    for batch in messages.chunks(batch_size.max(1)) {
        let documents: Vec<_> = batch
            .iter()
            .map(|m| {
                let id = MessageKey::new(m.account_id, m.chat_id, m.message_id);
                (
                    id.to_string(),
                    format_source(m),
                    if m.message_text.trim().is_empty() {
                        String::new()
                    } else {
                        format_document(m)
                    },
                    m.source_version,
                )
            })
            .collect();
        let docs: Vec<_> = documents
            .iter()
            .map(|(key, source, text, version)| Document {
                key,
                source,
                text,
                version: *version,
            })
            .collect();
        embedded += rag
            .ingest_versioned(&docs)
            .await
            .inspect_err(|_| {
                crate::analysis::metrics::ROWS
                    .with_label_values(&["lightrag_index", "failed"])
                    .inc()
            })
            .with_context(|| {
                format!("LightRAG batch failed after {confirmed} confirmed messages")
            })?;
        confirmed += batch.len();
    }
    Ok(embedded)
}

/// Format a message into a RAG-ready document.
pub fn format_document(msg: &RagMessage) -> String {
    let engagement = format_engagement(msg);
    let reactions = msg
        .reactions_raw
        .as_ref()
        .filter(|raw| !raw.trim().is_empty());

    let mut doc = format!(
        "Чат: {}\nОтправитель: {}\nДата: {}\nЭто ответ на другое сообщение: {}",
        msg.chat_title,
        msg.sender_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Аноним"),
        msg.date.format("%Y-%m-%d %H:%M:%S"),
        if msg.reply_to_msg_id.is_some() {
            "Да"
        } else {
            "Нет"
        }
    );

    if let Some(eng) = engagement {
        doc.push_str(&format!("\nВовлечённость: {}", eng));
    }

    doc.push_str(&format!("\nСообщение: {}", msg.message_text));

    if let Some(reactions) = reactions {
        doc.push_str(&format!("\nРеакции: {}", reactions.trim()));
    }

    doc.push_str("\n---");
    doc
}

/// Build a concise source label for the chunk metadata.
pub fn format_source(msg: &RagMessage) -> String {
    format!(
        "{} | {} | {} | msg_id={}",
        msg.chat_title,
        msg.sender_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Аноним"),
        msg.date.format("%Y-%m-%d %H:%M:%S"),
        msg.message_id
    )
}

fn row_to_message(mut row: Row) -> Result<Option<RagMessage>> {
    fn field<T: FromValue>(row: &mut Row, name: &str) -> Result<T> {
        row.take_opt(name)
            .with_context(|| format!("missing column {name}"))?
            .map_err(|_| anyhow::anyhow!("invalid archive column {name}"))
    }
    Ok(tuple_to_message((
        field(&mut row, "account_id")?,
        field(&mut row, "chat_id")?,
        field(&mut row, "source_version")?,
        field(&mut row, "message_id")?,
        field(&mut row, "chat_title")?,
        field(&mut row, "sender_name")?,
        field(&mut row, "message_text")?,
        field(&mut row, "date")?,
        field(&mut row, "reactions_count")?,
        field(&mut row, "reactions_json")?,
        field(&mut row, "views")?,
        field(&mut row, "forwards")?,
        field(&mut row, "reply_to_msg_id")?,
    )))
}

fn tuple_to_message(row: MessageRowTuple) -> Option<RagMessage> {
    let (
        account_id,
        chat_id,
        source_version,
        message_id,
        chat_title,
        sender_name,
        message_text,
        date,
        reactions_count,
        reactions_json,
        views,
        forwards,
        reply_to_msg_id,
    ) = row;

    let message_text = message_text?;

    Some(RagMessage {
        account_id,
        chat_id,
        source_version,
        message_id,
        chat_title,
        sender_name,
        message_text,
        date,
        reactions_count: to_u32(reactions_count),
        reactions_raw: reactions_json,
        views: to_u32(views),
        forwards: to_u32(forwards),
        reply_to_msg_id,
    })
}

fn to_u32(value: Option<i64>) -> Option<u32> {
    value.and_then(|v| u32::try_from(v).ok())
}

fn format_engagement(msg: &RagMessage) -> Option<String> {
    let mut parts = Vec::new();

    if let Some(count) = msg.reactions_count {
        if count > 0 {
            parts.push(format!("Реакций: {}", count));
        }
    }

    if let Some(views) = msg.views {
        if views > 0 {
            parts.push(format!("Просмотров: {}", views));
        }
    }

    if let Some(forwards) = msg.forwards {
        if forwards > 0 {
            parts.push(format!("Репостов: {}", forwards));
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn mysql_pool_from_env() -> Result<Pool> {
    if std::env::var_os("DATABASE_URL").is_some() {
        return crate::analysis::archive::pool();
    }
    Ok(Pool::new(mysql_opts_from_vars(|key| {
        std::env::var(key).ok()
    })?))
}

/// Build MySQL options from a variable lookup (the process environment in production).
fn mysql_opts_from_vars(var: impl Fn(&str) -> Option<String>) -> Result<OptsBuilder> {
    let host = var("MYSQL_HOST").unwrap_or_else(|| "localhost".to_string());
    let port: u16 = var("MYSQL_PORT")
        .unwrap_or_else(|| "3306".to_string())
        .parse()
        .context("MYSQL_PORT must be a number")?;
    let database = var("MYSQL_DATABASE").unwrap_or_else(|| "pythorust_tg".to_string());
    let user = var("MYSQL_USER").context("MYSQL_USER not set")?;
    let password = var("MYSQL_PASSWORD").context("MYSQL_PASSWORD not set")?;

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
    use crate::test_support::WithoutOpenAiKey;
    use mysql_async::Opts;
    use std::collections::HashMap;

    fn naive_timestamp(secs: i64) -> NaiveDateTime {
        chrono::DateTime::from_timestamp(secs, 0)
            .expect("invalid timestamp")
            .naive_utc()
    }

    #[test]
    fn formats_document_with_engagement_and_reactions() {
        let msg = RagMessage {
            account_id: 7,
            chat_id: -5,
            source_version: 1,
            message_id: 1,
            chat_title: "Test Chat".into(),
            sender_name: Some("EntityA".into()),
            message_text: "Hello world!".into(),
            date: naive_timestamp(1_700_000_000),
            reactions_count: Some(5),
            reactions_raw: Some(r#"[{"emoji": "🔥", "count": 3}]"#.into()),
            views: Some(10),
            forwards: Some(2),
            reply_to_msg_id: None,
        };

        let doc = format_document(&msg);
        assert!(doc.contains("Чат: Test Chat"));
        assert!(doc.contains("Отправитель: EntityA"));
        assert!(doc.contains("Вовлечённость: Реакций: 5 Просмотров: 10 Репостов: 2"));
        assert!(doc.contains("Реакции: [{\"emoji\": \"🔥\", \"count\": 3}]"));
        assert!(doc.ends_with("---"));
    }

    #[test]
    fn formats_document_without_optional_fields() {
        let msg = RagMessage {
            account_id: 7,
            chat_id: -5,
            source_version: 1,
            message_id: 99,
            chat_title: "No Extras".into(),
            sender_name: None,
            message_text: "Content only".into(),
            date: naive_timestamp(1_700_000_000),
            reactions_count: Some(0),
            reactions_raw: Some("   ".into()),
            views: None,
            forwards: None,
            reply_to_msg_id: Some(10),
        };

        let doc = format_document(&msg);
        assert!(doc.contains("Отправитель: Аноним"));
        assert!(doc.contains("Это ответ на другое сообщение: Да"));
        assert!(!doc.contains("Вовлечённость"));
        assert!(!doc.contains("Реакции:"));
    }

    #[test]
    fn parses_retrieval_mode_aliases() {
        assert_eq!(mode_from_str("vector"), RetrievalMode::VectorOnly);
        assert_eq!(mode_from_str("NAIVE"), RetrievalMode::VectorOnly);
        assert_eq!(mode_from_str("graph"), RetrievalMode::GraphOnly);
        assert_eq!(mode_from_str("local"), RetrievalMode::GraphOnly);
        assert_eq!(mode_from_str("hybrid"), RetrievalMode::Hybrid);
        assert_eq!(mode_from_str(""), RetrievalMode::Hybrid);
    }

    #[test]
    fn formats_source_with_fallback_sender() {
        let msg = RagMessage {
            account_id: 7,
            chat_id: -5,
            source_version: 1,
            message_id: 7,
            chat_title: "Test".into(),
            sender_name: Some("".into()),
            message_text: "hi".into(),
            date: naive_timestamp(1_700_000_100),
            reactions_count: None,
            reactions_raw: None,
            views: None,
            forwards: None,
            reply_to_msg_id: None,
        };

        let source = format_source(&msg);
        assert!(source.contains("Test | Аноним"));
        assert!(source.contains("msg_id=7"));
    }

    #[test]
    fn engagement_string_skips_zero_values() {
        let base = RagMessage {
            account_id: 7,
            chat_id: -5,
            source_version: 1,
            message_id: 0,
            chat_title: "".into(),
            sender_name: None,
            message_text: "".into(),
            date: naive_timestamp(0),
            reactions_count: Some(0),
            reactions_raw: None,
            views: Some(0),
            forwards: Some(0),
            reply_to_msg_id: None,
        };

        assert!(format_engagement(&base).is_none());

        let mut with_values = base.clone();
        with_values.reactions_count = Some(3);
        with_values.views = Some(2);
        with_values.forwards = Some(1);

        let engagement = format_engagement(&with_values).expect("engagement");
        assert!(engagement.contains("Реакций: 3"));
        assert!(engagement.contains("Просмотров: 2"));
        assert!(engagement.contains("Репостов: 1"));
    }

    #[test]
    fn converts_optional_i64_to_u32() {
        assert_eq!(to_u32(Some(5)), Some(5));
        assert_eq!(to_u32(Some(-1)), None);
        assert_eq!(to_u32(None), None);
    }

    #[test]
    fn converts_overflowing_i64_to_none() {
        let overflow = i64::from(u32::MAX) + 1;
        assert_eq!(to_u32(Some(overflow)), None);
    }

    fn sample_message(id: i64, sender: &str, text: &str) -> RagMessage {
        RagMessage {
            account_id: 7,
            chat_id: -5,
            source_version: 1,
            message_id: id,
            chat_title: "Sample Chat".into(),
            sender_name: Some(sender.into()),
            message_text: text.into(),
            date: naive_timestamp(1_700_000_000 + id),
            reactions_count: None,
            reactions_raw: None,
            views: None,
            forwards: None,
            reply_to_msg_id: None,
        }
    }

    #[tokio::test]
    async fn build_retriever_indexes_messages_and_allows_retrieval() {
        let _no_key = WithoutOpenAiKey::new();

        let messages = vec![
            sample_message(
                1,
                "EntityA",
                "EntityA builds Rust bots for Telegram and open source projects.",
            ),
            sample_message(
                2,
                "EntityB",
                "EntityB enjoys gardening on weekends and writes Go code.",
            ),
        ];

        let retriever = build_retriever(&messages, 1).await.unwrap();
        assert!(retriever.len() >= 2);

        let results = retriever
            .retrieve("Rust bots", 2, RetrievalMode::VectorOnly)
            .await
            .unwrap();

        assert!(!results.is_empty());
        assert!(results.iter().any(|r| r.chunk.source.contains("msg_id=1")));
    }

    #[tokio::test]
    async fn build_retriever_returns_empty_for_no_messages() {
        let _no_key = WithoutOpenAiKey::new();

        let retriever = build_retriever(&[], 4).await.unwrap();
        assert_eq!(retriever.len(), 0);

        let results = retriever
            .retrieve("any query", 3, RetrievalMode::Hybrid)
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn row_tuple(text: Option<&str>) -> MessageRowTuple {
        (
            7,
            -5,
            1,
            42,
            "Chat".to_string(),
            Some("Sender".to_string()),
            text.map(str::to_string),
            naive_timestamp(1_700_000_000),
            Some(7),
            Some("[]".to_string()),
            Some(-5),
            Some(i64::from(u32::MAX) + 1),
            Some(41),
        )
    }

    #[test]
    fn test_mysql_opts_from_vars_uses_defaults() {
        let opts = Opts::from(
            mysql_opts_from_vars(vars(&[("MYSQL_USER", "reader"), ("MYSQL_PASSWORD", "pw")]))
                .expect("opts"),
        );

        assert_eq!(opts.ip_or_hostname(), "localhost");
        assert_eq!(opts.tcp_port(), 3306);
        assert_eq!(opts.db_name(), Some("pythorust_tg"));
        assert_eq!(opts.user(), Some("reader"));
        assert_eq!(opts.pass(), Some("pw"));
    }

    #[test]
    fn test_mysql_opts_from_vars_uses_explicit_values() {
        let opts = Opts::from(
            mysql_opts_from_vars(vars(&[
                ("MYSQL_HOST", "db.internal"),
                ("MYSQL_PORT", "3307"),
                ("MYSQL_DATABASE", "archive"),
                ("MYSQL_USER", "u"),
                ("MYSQL_PASSWORD", "p"),
            ]))
            .expect("opts"),
        );

        assert_eq!(opts.ip_or_hostname(), "db.internal");
        assert_eq!(opts.tcp_port(), 3307);
        assert_eq!(opts.db_name(), Some("archive"));
    }

    #[test]
    fn test_mysql_opts_from_vars_rejects_bad_or_missing_settings() {
        let bad_port = mysql_opts_from_vars(vars(&[
            ("MYSQL_PORT", "mysql"),
            ("MYSQL_USER", "u"),
            ("MYSQL_PASSWORD", "p"),
        ]))
        .unwrap_err();
        assert!(bad_port.to_string().contains("MYSQL_PORT must be a number"));

        let no_user = mysql_opts_from_vars(vars(&[("MYSQL_PASSWORD", "p")])).unwrap_err();
        assert!(no_user.to_string().contains("MYSQL_USER not set"));

        let no_password = mysql_opts_from_vars(vars(&[("MYSQL_USER", "u")])).unwrap_err();
        assert!(no_password.to_string().contains("MYSQL_PASSWORD not set"));
    }

    #[tokio::test]
    async fn test_canonical_identity_survives_label_and_eligibility_changes() -> Result<()> {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());
        let mut one = sample_message(10, "Alice", "Rust event in Berlin tomorrow");
        let mut two = one.clone();
        two.chat_id = -8;
        assert_eq!(index_messages(&mut rag, &[one.clone(), two], 1).await?, 2);
        one.chat_title = "Renamed".to_owned();
        assert_eq!(
            index_messages(&mut rag, std::slice::from_ref(&one), 1).await?,
            1
        );
        assert_eq!(rag.len(), 2);
        one.message_text.clear();
        one.source_version = one.date.and_utc().timestamp() + 1;
        let edited = collect_messages([Some(one)]);
        assert_eq!(index_messages(&mut rag, &edited, 1).await?, 0);
        assert_eq!(rag.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_load_messages_from_pool_reports_connection_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let pool = Pool::new(
            OptsBuilder::default()
                .ip_or_hostname("127.0.0.1")
                .tcp_port(port)
                .user(Some("u"))
                .pass(Some("p")),
        );

        let err = load_messages_from_pool(&pool, 10).await.unwrap_err();

        assert!(err.to_string().contains("failed to connect to MySQL"));
    }

    #[test]
    fn test_tuple_to_message_maps_columns_and_clamps_counts() {
        let msg = tuple_to_message(row_tuple(Some("  hello  "))).expect("message");

        assert_eq!(msg.message_id, 42);
        assert_eq!(msg.chat_title, "Chat");
        assert_eq!(msg.sender_name.as_deref(), Some("Sender"));
        assert_eq!(msg.message_text, "  hello  ");
        assert_eq!(msg.reactions_count, Some(7));
        assert_eq!(msg.reactions_raw.as_deref(), Some("[]"));
        assert_eq!(msg.views, None, "negative views are dropped");
        assert_eq!(msg.forwards, None, "overflowing forwards are dropped");
        assert_eq!(msg.reply_to_msg_id, Some(41));
    }

    #[test]
    fn test_tuple_to_message_requires_text() {
        assert!(tuple_to_message(row_tuple(None)).is_none());
    }

    #[test]
    fn test_collect_messages_trims_and_skips_empty_or_malformed() {
        let messages = collect_messages(vec![
            tuple_to_message(row_tuple(Some("  keep me  "))),
            None,
            tuple_to_message(row_tuple(Some("   "))),
        ]);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_text, "keep me");
    }

    #[tokio::test]
    async fn test_index_messages_duplicate_key_records_batch_error_context() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());
        let msg = sample_message(11, "Alice", "Duplicate batch trigger message");

        let err = index_messages(&mut rag, &[msg.clone(), msg], 2)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("LightRAG batch failed after 0 confirmed messages"));
    }

    #[test]
    fn test_mysql_pool_from_env_uses_database_url_or_mysql_vars() {
        if crate::test_support::isolated(&[("DATABASE_URL", Some("mysql://u:p@127.0.0.1:3306/db"))])
        {
            assert!(mysql_pool_from_env().is_ok());
        }
    }

    #[test]
    fn test_mysql_pool_from_env_falls_back_to_mysql_vars() {
        if crate::test_support::isolated(&[
            ("DATABASE_URL", None),
            ("MYSQL_HOST", Some("127.0.0.1")),
            ("MYSQL_PORT", Some("3306")),
            ("MYSQL_DATABASE", Some("db")),
            ("MYSQL_USER", Some("reader")),
            ("MYSQL_PASSWORD", Some("pw")),
        ]) {
            assert!(mysql_pool_from_env().is_ok());
        }
    }
}
