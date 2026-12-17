//! LightRAG command helpers (Rust port of `analyze_with_lightrag.py`).
//!
//! - Loads messages from MySQL (`telegram_messages`, `telegram_chats`)
//! - Builds documents with reactions and engagement
//! - Builds a lightweight RAG index with internal LightRAG

use anyhow::{Context, Result};
use chrono::NaiveDateTime;
use mysql_async::{from_row_opt, params, prelude::Queryable, OptsBuilder, Pool, Row};
use tracing::{debug, info, warn};

use crate::lightrag::{LightRAGConfig, LightRAGRetriever, RetrievalMode};

/// Type alias for the message row tuple to reduce complexity
type MessageRowTuple = (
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

/// Load messages from MySQL with the same filters as the Python script.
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
            tm.id as message_id,
            tc.title as chat_title,
            tm.sender_name,
            tm.message_text,
            tm.date,
            tm.reactions_count,
            tm.reactions_json,
            tm.views,
            tm.forwards,
            tm.reply_to_msg_id
        FROM telegram_messages tm
        JOIN telegram_chats tc ON tm.chat_id = tc.id
        WHERE tm.message_text IS NOT NULL
          AND LENGTH(tm.message_text) > 20
          AND tm.message_text NOT LIKE 'http%%'
        ORDER BY tm.reactions_count DESC, tm.date DESC
        LIMIT :limit
    "#;

    let rows: Vec<Row> = conn
        .exec(sql, params! { "limit" => limit as u64 })
        .await
        .context("failed to fetch messages from MySQL")?;

    let mut messages = Vec::new();
    for row in rows {
        match row_to_message(row) {
            Some(mut msg) => {
                msg.message_text = msg.message_text.trim().to_string();
                if msg.message_text.is_empty() {
                    continue;
                }
                messages.push(msg);
            }
            None => warn!("Skipping malformed row from database"),
        }
    }

    conn.disconnect().await.ok();
    info!("Loaded {} messages from MySQL", messages.len());
    Ok(messages)
}

/// Build LightRAG index from messages (batched to reduce API calls).
pub async fn build_retriever(
    messages: &[RagMessage],
    batch_size: usize,
) -> Result<LightRAGRetriever> {
    let mut rag = LightRAGRetriever::new(LightRAGConfig::default());

    if messages.is_empty() {
        return Ok(rag);
    }

    let documents: Vec<(String, String)> = messages
        .iter()
        .map(|m| (format_source(m), format_document(m)))
        .collect();

    let batch_size = batch_size.max(1);
    for (idx, chunk) in documents.chunks(batch_size).enumerate() {
        let before = rag.len();
        let _ = rag.ingest_documents(chunk).await?;
        debug!(
            "Indexed batch {} ({} docs), total chunks: {}",
            idx + 1,
            chunk.len(),
            rag.len()
        );

        if rag.len() == before {
            debug!(
                "Batch {} added no new chunks (possibly empty texts)",
                idx + 1
            );
        }
    }

    info!(
        "LightRAG index ready: {} messages -> {} chunks",
        messages.len(),
        rag.len()
    );

    Ok(rag)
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

fn row_to_message(row: Row) -> Option<RagMessage> {
    let (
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
    ): MessageRowTuple = from_row_opt(row).ok()?;

    let message_text = message_text?;

    Some(RagMessage {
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
    let host = std::env::var("MYSQL_HOST").unwrap_or_else(|_| "localhost".to_string());
    let port: u16 = std::env::var("MYSQL_PORT")
        .unwrap_or_else(|_| "3306".to_string())
        .parse()
        .context("MYSQL_PORT must be a number")?;
    let database = std::env::var("MYSQL_DATABASE").unwrap_or_else(|_| "pythorust_tg".to_string());
    let user = std::env::var("MYSQL_USER").context("MYSQL_USER not set")?;
    let password = std::env::var("MYSQL_PASSWORD").context("MYSQL_PASSWORD not set")?;

    let builder = OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(port)
        .db_name(Some(database))
        .user(Some(user))
        .pass(Some(password));

    Ok(Pool::new(builder))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::isolated;

    fn naive_timestamp(secs: i64) -> NaiveDateTime {
        chrono::DateTime::from_timestamp(secs, 0)
            .expect("invalid timestamp")
            .naive_utc()
    }

    #[test]
    fn formats_document_with_engagement_and_reactions() {
        let msg = RagMessage {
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
        if !isolated(&[("OPENAI_API_KEY", None)]) {
            return;
        }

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

        let logs = crate::test_support::capture_logs();
        let retriever = build_retriever(&messages, 1).await.unwrap();
        assert!(retriever.len() >= 2);
        assert!(logs.text().contains("Indexed batch 2 (1 docs)"));

        let results = retriever
            .retrieve("Rust bots", 2, RetrievalMode::VectorOnly)
            .await
            .unwrap();

        assert!(!results.is_empty());
        assert!(results.iter().any(|r| r.chunk.source.contains("msg_id=1")));
    }

    #[tokio::test]
    async fn build_retriever_continues_after_provider_returns_no_embeddings() -> Result<()> {
        use httpmock::prelude::*;
        use serde_json::json;

        if !isolated(&[("OPENAI_API_KEY", Some("test"))]) {
            return Ok(());
        }
        let server = MockServer::start_async().await;
        std::env::set_var("OPENAI_BASE_URL", server.url("/v1"));
        let mock_batch = |input: &str, data: serde_json::Value| {
            server.mock(|when, then| {
                when.method(POST)
                    .path("/v1/embeddings")
                    .body_includes(input);
                then.status(200).json_body(json!({
                    "model": "text-embedding-3-small", "object": "list", "data": data,
                    "usage": {"prompt_tokens": 1, "total_tokens": 1}
                }));
            })
        };
        let empty = mock_batch("First document", json!([]));
        let valid = mock_batch(
            "Second document",
            json!([{"object": "embedding", "index": 0, "embedding": [0.1, 0.9]}]),
        );
        let messages = [
            sample_message(1, "Alice", "First document"),
            sample_message(2, "Bob", "Second document"),
        ];
        let logs = crate::test_support::capture_logs();
        let retriever = build_retriever(&messages, 1).await?;
        empty.assert_calls(1);
        valid.assert_calls(1);
        assert_eq!(retriever.len(), 1);
        assert!(logs.text().contains("Batch 1 added no new chunks"));
        Ok(())
    }

    #[tokio::test]
    async fn build_retriever_returns_empty_for_no_messages() {
        if !isolated(&[("OPENAI_API_KEY", None)]) {
            return;
        }

        let retriever = build_retriever(&[], 4).await.unwrap();
        assert_eq!(retriever.len(), 0);

        let results = retriever
            .retrieve("any query", 3, RetrievalMode::Hybrid)
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn test_load_messages_requires_mysql_credentials_before_connecting() {
        if !isolated(&[
            ("MYSQL_PORT", None),
            ("MYSQL_USER", None),
            ("MYSQL_PASSWORD", None),
        ]) {
            return;
        }
        let err = load_messages(1).await.unwrap_err();
        assert_eq!(err.to_string(), "MYSQL_USER not set");
    }

    #[tokio::test]
    async fn test_mysql_pool_accepts_credentials_with_default_host_and_port() -> Result<()> {
        if isolated(&[
            ("MYSQL_HOST", None),
            ("MYSQL_PORT", None),
            ("MYSQL_DATABASE", None),
            ("MYSQL_USER", Some("reader")),
            ("MYSQL_PASSWORD", Some("fake")),
        ]) {
            mysql_pool_from_env()?.disconnect().await?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_load_messages_orders_filters_and_decodes_mariadb_rows() -> Result<()> {
        use crate::analytics::database_tests::Database;

        if !Database::available() {
            return Ok(());
        }
        let (_db, pool) = Database::start().await?;
        let err = load_messages_from_pool(&pool, 1).await.unwrap_err();
        assert_eq!(err.to_string(), "failed to fetch messages from MySQL");

        let mut conn = pool.get_conn().await?;
        conn.query_drop(
            r#"CREATE TABLE telegram_chats (id BIGINT PRIMARY KEY, title VARCHAR(255));
            CREATE TABLE telegram_messages (
                id BIGINT, chat_id BIGINT, sender_name VARCHAR(255), message_text TEXT,
                date DATETIME, reactions_count INT, reactions_json TEXT,
                views INT, forwards INT, reply_to_msg_id BIGINT
            );
            INSERT INTO telegram_chats VALUES (11, 'Rust group');
            INSERT INTO telegram_messages VALUES
              (1, 11, 'Ada', '  A question about Telegram  ', '2025-01-02', 8, '[1]', 9, 3, 5),
              (2, 11, NULL, 'An older post with equal reactions', '2025-01-01', 8, NULL, -1, NULL, NULL),
              (3, 11, 'Bo', 'A recent post with fewer reactions', '2025-01-03', 4, NULL, 3, 0, NULL);
            INSERT INTO telegram_messages (id, chat_id, message_text, date, reactions_count) VALUES
              (4, 11, '12345678901234567890', '2025-01-01', 100),
              (5, 11, 'https://example.com/long-url', '2025-01-01', 100),
              (6, 11, NULL, '2025-01-01', 100),
              (7, 99, 'This chat does not exist', '2025-01-01', 100),
              (8, 11, REPEAT(' ', 25), '2025-01-01', 1),
              (9, 11, 'Malformed row with no timestamp', NULL, 1)"#
        ).await?;
        drop(conn);

        let top = load_messages_from_pool(&pool, 1).await?;
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].message_id, 1);
        let messages = load_messages_from_pool(&pool, 20).await?;
        assert_eq!(
            messages.iter().map(|m| m.message_id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        let first = &messages[0];
        assert_eq!(first.chat_title, "Rust group");
        assert_eq!(first.sender_name.as_deref(), Some("Ada"));
        assert_eq!(first.message_text, "A question about Telegram");
        assert_eq!(first.reactions_raw.as_deref(), Some("[1]"));
        assert_eq!(first.reply_to_msg_id, Some(5));
        assert_eq!(
            (first.reactions_count, first.views, first.forwards),
            (Some(8), Some(9), Some(3))
        );
        assert_eq!(messages[1].views, None);
        assert!(format_source(&messages[1]).contains("Аноним"));
        pool.disconnect().await?;
        Ok(())
    }
}
