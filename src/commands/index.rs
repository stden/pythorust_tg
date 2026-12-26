//! Index messages to vector and graph databases

use std::collections::HashMap;

use anyhow::{ensure, Context, Result};
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::Client;
use tracing::{debug, info};

use crate::analysis::{
    embeddings::EmbeddingService,
    graph_db::GraphStore,
    metrics::{Pending, LATENCY, ROWS},
    models::AnalyzedMessage,
    vector_db::VectorStore,
};
use crate::chat::resolve_chat;
use crate::config::{ChatEntity, Config};
use crate::{get_client, KNOWN_SENDERS};

/// Index configuration
pub struct IndexConfig {
    /// Qdrant URL
    pub qdrant_url: String,
    /// Whether to index to vector DB
    pub use_vector_db: bool,
    /// Whether to index to graph DB
    pub use_graph_db: bool,
    /// Message limit per chat
    pub limit: usize,
    /// Generate embeddings
    pub generate_embeddings: bool,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            qdrant_url: std::env::var("QDRANT_URL")
                .unwrap_or_else(|_| "http://localhost:6334".to_string()),
            use_vector_db: true,
            use_graph_db: true,
            limit: 1000,
            generate_embeddings: true,
        }
    }
}

/// Initialize each selected pool and schema once, independently of other stores.
struct Targets {
    vector: Option<Result<VectorStore>>,
    graph: Option<Result<GraphStore>>,
    embeddings: Option<Result<EmbeddingService>>,
}

async fn connect_vector(url: &str) -> Result<VectorStore> {
    let store = VectorStore::new(url).await?;
    store.init_collection().await?;
    Ok(store)
}

impl Targets {
    async fn connect(config: &IndexConfig) -> Self {
        let vector = if config.use_vector_db {
            Some(connect_vector(&config.qdrant_url).await)
        } else {
            None
        };
        let graph = if config.use_graph_db {
            Some(
                async {
                    let store = GraphStore::from_env().await?;
                    store.init_schema().await?;
                    Ok(store)
                }
                .await,
            )
        } else {
            None
        };
        let embeddings =
            (config.generate_embeddings && config.use_vector_db).then(EmbeddingService::new);
        Self {
            vector,
            graph,
            embeddings,
        }
    }
}

pub async fn index_chat(
    client: &Client,
    entity: &ChatEntity,
    name: &str,
    config: &IndexConfig,
) -> Result<IndexResult> {
    let peer = resolve_chat(client, entity).await?;
    let account = client.get_me().await?.raw.id();
    let messages = collect_chat(client, &peer, name, account, config.limit).await?;
    let targets = Targets::connect(config).await;
    let result = index_collected(messages, name, &targets).await;
    if !result.failures.is_empty() {
        return Err(IndexFailure(vec![result]).into());
    }
    Ok(result)
}

async fn collect_chat(
    client: &Client,
    peer: &Peer,
    name: &str,
    account: i64,
    limit: usize,
) -> Result<Vec<AnalyzedMessage>> {
    let chat_id = peer
        .id()
        .bot_api_dialog_id()
        .context("missing Telegram dialog id")?;
    let mut iter = client.iter_messages(crate::chat::peer_ref(peer).await?);
    let mut messages = Vec::new();
    while messages.len() < limit {
        let Some(message) = iter.next().await? else {
            break;
        };
        if let Some(analyzed) = analyze_message(&message, name, chat_id).await {
            messages.push(analyzed.for_account(account));
        }
    }
    Ok(messages)
}

async fn index_collected(
    messages: Vec<AnalyzedMessage>,
    name: &str,
    targets: &Targets,
) -> IndexResult {
    let mut result = IndexResult::new(name, &messages);
    if let Some(vector) = &targets.vector {
        match vector {
            Ok(store) => {
                index_vectors(&messages, store, targets.embeddings.as_ref(), &mut result).await
            }
            Err(e) => result.failed("qdrant", e),
        }
    }
    if let Some(graph) = &targets.graph {
        match graph {
            Ok(store) => index_graph(&messages, store, &mut result).await,
            Err(e) => result.failed("neo4j", e),
        }
    }
    result
}

/// Per-sender message and reaction totals; the name comes from the sender's first message.
fn user_stats_for(messages: &[AnalyzedMessage]) -> HashMap<i64, UserStats> {
    let mut user_stats: HashMap<i64, UserStats> = HashMap::new();
    for analyzed in messages {
        let stats = user_stats
            .entry(analyzed.sender_id)
            .or_insert_with(|| UserStats {
                name: analyzed.sender_name.clone(),
                message_count: 0,
                reactions_received: 0,
            });
        stats.message_count += 1;
        stats.reactions_received += analyzed.reaction_count;
    }
    user_stats
}

/// Analyze a single message
async fn analyze_message(
    message: &Message,
    chat_name: &str,
    chat_id: i64,
) -> Option<AnalyzedMessage> {
    if message.text().trim().is_empty() {
        return None; // Skip media-only messages for now
    }

    let sender = message.sender()?;
    Some(analyzed_from(message, sender, chat_name, chat_id))
}

/// Analysis of a text message sent by `sender` (`message.sender()`).
fn analyzed_from(
    message: &Message,
    sender: &Peer,
    chat_name: &str,
    chat_id: i64,
) -> AnalyzedMessage {
    let text = message.text();
    let sender_id = sender.id().bot_api_dialog_id_unchecked();
    let sender_name: String = match KNOWN_SENDERS.get(&sender_id) {
        Some(name) => name.to_string(),
        None => sender.name().unwrap_or("Unknown").to_string(),
    };

    let mut analyzed = AnalyzedMessage::new(
        message.id(),
        chat_id,
        chat_name.to_string(),
        sender_id,
        sender_name,
        text.to_string(),
        crate::chat::message_date(message),
    );

    analyzed.is_outgoing = message.outgoing();
    analyzed.source_version = message
        .edit_date()
        .unwrap_or_else(|| message.date())
        .as_second();
    if let Some(reactions) = crate::analysis::archive::reactions(message) {
        analyzed.reactions_observed = true;
        analyzed.reaction_count = reactions.iter().map(|(_, n)| (*n).max(0) as u32).sum();
        analyzed.reactions = reactions.into_iter().map(|(name, _)| name).collect();
    }
    if let Some(grammers_tl_types::enums::MessageReplyHeader::Header(header)) =
        message.reply_header()
    {
        analyzed.reply_chat_id = header
            .reply_to_peer_id
            .and_then(|id| grammers_session::types::PeerId::from(id).bot_api_dialog_id());
    }

    // Extract reply info
    if let Some(reply) = message.reply_to_message_id() {
        analyzed.reply_to_id = Some(reply);
    }

    // Simple topic extraction (keywords)
    analyzed.topics = extract_topics(text);

    // Simple sentiment (positive/negative keywords)
    analyzed.sentiment = Some(estimate_sentiment(text));

    analyzed
}

/// Extract topics from text (simple keyword extraction)
fn extract_topics(text: &str) -> Vec<String> {
    let mut topics = Vec::new();
    let text_lower = text.to_lowercase();

    let topic_keywords = [
        ("работа", "work"),
        ("деньги", "money"),
        ("здоровье", "health"),
        ("семья", "family"),
        ("путешеств", "travel"),
        ("еда", "food"),
        ("погода", "weather"),
        ("политик", "politics"),
        ("технолог", "tech"),
        ("ai", "ai"),
        ("программ", "programming"),
        ("встреч", "meetup"),
        ("тусовк", "party"),
    ];

    for (ru, en) in topic_keywords {
        if text_lower.contains(ru) {
            topics.push(en.to_string());
        }
    }

    topics
}

/// Simple sentiment estimation
fn estimate_sentiment(text: &str) -> f32 {
    let text_lower = text.to_lowercase();

    let positive = [
        "хорошо",
        "отлично",
        "супер",
        "круто",
        "спасибо",
        "люблю",
        "рад",
        "счаст",
        "❤️",
        "👍",
        "🔥",
        "😊",
        "😍",
    ];
    let negative = [
        "плохо",
        "ужас",
        "грустно",
        "жаль",
        "злой",
        "ненавиж",
        "проблем",
        "😢",
        "😭",
        "👎",
        "😠",
    ];

    let mut score = 0.0f32;

    for word in positive {
        if text_lower.contains(word) {
            score += 0.2;
        }
    }

    for word in negative {
        if text_lower.contains(word) {
            score -= 0.2;
        }
    }

    score.clamp(-1.0, 1.0)
}

trait VectorIndex {
    async fn changes(&self, batch: &[AnalyzedMessage]) -> Result<Vec<AnalyzedMessage>>;
    async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize>;
}

impl VectorIndex for VectorStore {
    async fn changes(&self, batch: &[AnalyzedMessage]) -> Result<Vec<AnalyzedMessage>> {
        self.changes(batch).await
    }
    async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize> {
        self.upsert_messages(batch).await
    }
}

trait GraphIndex {
    async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize>;
}

impl GraphIndex for GraphStore {
    async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize> {
        self.upsert_messages(batch).await
    }
}

async fn embed_messages(
    service: &EmbeddingService,
    messages: &mut [AnalyzedMessage],
) -> Result<usize> {
    let missing: Vec<_> = messages
        .iter_mut()
        .filter(|m| m.embedding.is_none() && !m.text.trim().is_empty())
        .collect();
    let texts: Vec<_> = missing.iter().map(|m| m.text.clone()).collect();
    let vectors = service.embed_batch(&texts).await?;
    ensure!(
        vectors.len() == missing.len(),
        "incomplete embedding response"
    );
    for (msg, vector) in missing.into_iter().zip(vectors) {
        msg.embedding = Some(vector);
    }
    Ok(texts.len())
}

async fn index_vectors(
    messages: &[AnalyzedMessage],
    store: &impl VectorIndex,
    service: Option<&Result<EmbeddingService>>,
    result: &mut IndexResult,
) {
    let _timer = LATENCY.with_label_values(&["qdrant"]).start_timer();
    let mut pending = Pending::new("qdrant", messages.len());
    for batch in messages.chunks(100) {
        let mut changed = match store.changes(batch).await {
            Ok(rows) => rows,
            Err(e) => {
                result.failed("qdrant", &e);
                break;
            }
        };
        let current = batch.len() - changed.len();
        let misses = changed.iter().filter(|m| m.embedding.is_none()).count();
        let hits = batch.len() - misses;
        result.vector_db_reused += current;
        result.embedding_cache_hits += hits;
        pending.done(current);
        ROWS.with_label_values(&["embedding_cache", "hit"])
            .inc_by(hits as u64);
        ROWS.with_label_values(&["embedding_cache", "miss"])
            .inc_by(misses as u64);
        if changed.is_empty() {
            continue;
        }
        if misses > 0 {
            let embedder = match service {
                Some(Ok(s)) => s,
                Some(Err(e)) => {
                    result.failed("embedding", e);
                    break;
                }
                None => {
                    result.failed("embedding",&anyhow::anyhow!("uncached vectors require embeddings, remove --no-embeddings or use --no-vector"));
                    break;
                }
            };
            match embed_messages(embedder, &mut changed).await {
                Ok(count) => result.embeddings_generated += count,
                Err(e) => {
                    result.failed("embedding", &e);
                    break;
                }
            }
        }
        match store.write(&changed).await {
            Ok(n) => {
                result.vector_db_indexed += n;
                pending.done(n);
                ROWS.with_label_values(&["qdrant", "confirmed"])
                    .inc_by(n as u64);
                if n != changed.len() {
                    result.failed(
                        "qdrant",
                        &anyhow::anyhow!("incomplete batch acknowledgement"),
                    );
                    break;
                }
            }
            Err(e) => {
                result.failed("qdrant", &e);
                break;
            }
        }
    }
}

async fn index_graph(
    messages: &[AnalyzedMessage],
    store: &impl GraphIndex,
    result: &mut IndexResult,
) {
    let _timer = LATENCY.with_label_values(&["neo4j"]).start_timer();
    let mut pending = Pending::new("neo4j", messages.len());
    for batch in messages.chunks(100) {
        match store.write(batch).await {
            Ok(n) => {
                result.graph_db_indexed += n;
                pending.done(n);
                ROWS.with_label_values(&["neo4j", "confirmed"])
                    .inc_by(n as u64);
                if n != batch.len() {
                    result.failed(
                        "neo4j",
                        &anyhow::anyhow!("incomplete batch acknowledgement"),
                    );
                    break;
                }
            }
            Err(e) => {
                result.failed("neo4j", &e);
                break;
            }
        }
    }
}

struct UserStats {
    name: String,
    message_count: u32,
    reactions_received: u32,
}

#[derive(Debug)]
pub struct StageFailure {
    pub stage: &'static str,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct IndexResult {
    pub chat_name: String,
    pub messages_processed: usize,
    pub embeddings_generated: usize,
    pub embedding_cache_hits: usize,
    pub vector_db_indexed: usize,
    pub vector_db_reused: usize,
    pub graph_db_indexed: usize,
    pub failures: Vec<StageFailure>,
}

impl IndexResult {
    fn new(name: &str, messages: &[AnalyzedMessage]) -> Self {
        let stats = user_stats_for(messages);
        debug!(
            senders = stats.len(),
            unnamed = stats.values().filter(|s| s.name.is_empty()).count(),
            "indexing collected messages"
        );
        Self {
            chat_name: name.to_owned(),
            messages_processed: messages.len(),
            ..Default::default()
        }
    }

    fn failed(&mut self, stage: &'static str, error: &anyhow::Error) {
        ROWS.with_label_values(&[stage, "failed"]).inc();
        self.failures.push(StageFailure {
            stage,
            message: format!("{error:#}"),
        });
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Required indexing stage failed. Confirmed progress: {0:?}")]
pub struct IndexFailure(pub Vec<IndexResult>);

fn checked(results: Vec<IndexResult>) -> Result<Vec<IndexResult>> {
    if results.iter().any(|r| !r.failures.is_empty()) {
        return Err(IndexFailure(results).into());
    }
    Ok(results)
}

/// Finish independent destinations and chats, then fail with the full progress report.
pub async fn index_all_chats(config: &IndexConfig) -> Result<Vec<IndexResult>> {
    let app_config = Config::new();
    let client = get_client().await?;
    let account = client.get_me().await?.raw.id();
    let targets = Targets::connect(config).await;
    let mut results = Vec::new();
    for (name, entity) in &app_config.chats {
        let collected = async {
            let peer = resolve_chat(&client, entity).await?;
            collect_chat(&client, &peer, name, account, config.limit).await
        }
        .await;
        let result = match collected {
            Ok(messages) => index_collected(messages, name, &targets).await,
            Err(e) => {
                let mut failed = IndexResult::new(name, &[]);
                failed.failed("telegram", &e);
                failed
            }
        };
        info!(?result, "index progress");
        results.push(result);
    }
    checked(results)
}

/// Search similar messages using vector DB
pub async fn search_similar(query: &str, limit: u64) -> Result<Vec<AnalyzedMessage>> {
    let embedding_service = EmbeddingService::new()?;
    let query_embedding = embedding_service.embed(query).await?;

    let qdrant_url =
        std::env::var("QDRANT_URL").unwrap_or_else(|_| "http://localhost:6334".to_string());

    let store = VectorStore::new(&qdrant_url).await?;
    let results = store.search(query_embedding, limit, None).await?;

    Ok(results.into_iter().map(|r| r.message).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_index_config_default() {
        let config = IndexConfig::default();
        assert!(config.use_vector_db);
        assert!(config.use_graph_db);
        assert_eq!(config.limit, 1000);
        assert!(config.generate_embeddings);
    }

    #[test]
    fn test_extract_topics_work() {
        let topics = extract_topics("Сегодня работа была сложной");
        assert!(topics.contains(&"work".to_string()));
    }

    #[test]
    fn test_extract_topics_tech() {
        let topics = extract_topics("Изучаю новые технологии и AI");
        assert!(topics.contains(&"tech".to_string()));
        assert!(topics.contains(&"ai".to_string()));
    }

    #[test]
    fn test_extract_topics_programming() {
        let topics = extract_topics("Написал программу на Rust");
        assert!(topics.contains(&"programming".to_string()));
    }

    #[test]
    fn test_extract_topics_empty() {
        let topics = extract_topics("Просто текст без тем");
        assert!(topics.is_empty());
    }

    #[test]
    fn test_estimate_sentiment_positive() {
        let sentiment = estimate_sentiment("Отлично! Супер круто! 👍");
        assert!(sentiment > 0.0);
    }

    #[test]
    fn test_estimate_sentiment_negative() {
        let sentiment = estimate_sentiment("Ужас, всё плохо 😢");
        assert!(sentiment < 0.0);
    }

    #[test]
    fn test_estimate_sentiment_neutral() {
        let sentiment = estimate_sentiment("Обычный нейтральный текст");
        assert!((sentiment - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_estimate_sentiment_clamped() {
        // Many positive words should be clamped to 1.0
        let sentiment = estimate_sentiment(
            "хорошо отлично супер круто спасибо люблю рад счастье ❤️ 👍 🔥 😊 😍",
        );
        assert!(sentiment <= 1.0);
        assert!(sentiment >= -1.0);
    }

    #[test]
    fn test_index_result_debug() {
        let result = IndexResult {
            chat_name: "Test".to_string(),
            messages_processed: 100,
            embeddings_generated: 50,
            vector_db_indexed: 100,
            graph_db_indexed: 100,
            ..Default::default()
        };
        let debug = format!("{:?}", result);
        assert!(debug.contains("Test"));
        assert!(debug.contains("100"));
    }

    // --- group C2 tests ---

    use crate::test_support::{
        chat_peer, incoming_text, message_from_raw, offline_telegram_client, tl_message, tl_user,
        user_peer,
    };
    use crate::test_support::{unreachable_url, WithoutOpenAiKey};
    use async_openai::config::OpenAIConfig;
    use chrono::Utc;
    use grammers_tl_types as tl;
    use httpmock::prelude::*;

    fn analyzed(sender_id: i64, sender_name: &str, text: &str) -> AnalyzedMessage {
        AnalyzedMessage::new(
            1,
            -1001,
            "Chat".to_string(),
            sender_id,
            sender_name.to_string(),
            text.to_string(),
            Utc::now(),
        )
    }

    fn offline_config() -> IndexConfig {
        IndexConfig {
            qdrant_url: unreachable_url(),
            use_vector_db: false,
            use_graph_db: false,
            limit: 10,
            generate_embeddings: false,
        }
    }

    #[test]
    fn test_user_stats_for_counts_messages_and_reactions_per_sender() {
        let mut first = analyzed(1, "Ann", "a");
        first.reaction_count = 2;
        let mut second = analyzed(1, "Ann renamed", "b");
        second.reaction_count = 3;
        let messages = [first, second, analyzed(2, "Bob", "c")];

        let stats = user_stats_for(&messages);

        assert_eq!(stats.len(), 2);
        assert_eq!(stats[&1].name, "Ann");
        assert_eq!(stats[&1].message_count, 2);
        assert_eq!(stats[&1].reactions_received, 5);
        assert_eq!(stats[&2].message_count, 1);
    }

    #[tokio::test]
    async fn test_analyze_message_skips_media_only_and_senderless_messages() {
        let client = offline_telegram_client();

        assert!(
            analyze_message(&incoming_text(&client, 1, "", 0), "Chat", 1)
                .await
                .is_none()
        );
        assert!(
            analyze_message(&incoming_text(&client, 2, "Привет", 0), "Chat", 1)
                .await
                .is_none()
        );
    }

    #[test]
    fn test_analyzed_from_collects_sender_reply_topics_and_sentiment() {
        let client = offline_telegram_client();
        let sender = user_peer(
            &client,
            tl::types::User {
                first_name: Some("Ann".to_string()),
                ..tl_user(7)
            },
        );
        let reply_to = tl::types::MessageReplyHeader {
            reply_to_scheduled: false,
            forum_topic: false,
            quote: false,
            reply_to_ephemeral: false,
            reply_to_msg_id: Some(41),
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
        };
        let message = message_from_raw(
            &client,
            tl::types::Message {
                id: 42,
                message: "Отлично, работа идёт".to_string(),
                reply_to: Some(reply_to.into()),
                ..tl_message(1_700_000_000)
            },
        );

        let result = analyzed_from(&message, &sender, "Chat", -1001);

        assert_eq!(result.telegram_id, 42);
        assert_eq!(result.chat_id, -1001);
        assert_eq!(result.sender_id, 7);
        assert_eq!(result.sender_name, "Ann");
        assert_eq!(result.timestamp.timestamp(), 1_700_000_000);
        assert!(result.is_outgoing);
        assert_eq!(result.reply_to_id, Some(41));
        assert_eq!(result.topics, ["work"]);
        assert!(result.sentiment.is_some_and(|s| s > 0.0));
    }

    #[test]
    fn test_analyzed_from_names_untitled_senders_unknown() {
        let client = offline_telegram_client();
        let sender = chat_peer(&client, tl::types::ChatEmpty { id: 9 });

        let result = analyzed_from(&incoming_text(&client, 1, "hi", 0), &sender, "Chat", 1);

        assert_eq!(result.sender_name, "Unknown");
        assert!(!result.is_outgoing);
        assert_eq!(result.reply_to_id, None);
    }

    #[tokio::test]
    async fn test_index_chat_reports_telegram_errors() {
        let client = offline_telegram_client();

        let err = index_chat(&client, &ChatEntity::Channel(1), "Chat", &offline_config())
            .await
            .expect_err("offline client cannot list dialogs");

        assert!(err.to_string().contains("Telegram"), "{err}");
    }

    #[tokio::test]
    async fn test_index_collected_counts_messages_when_storage_is_off() {
        let result = index_collected(
            vec![analyzed(1, "Ann", "a"), analyzed(2, "Bob", "b")],
            "Chat",
            &Targets::connect(&offline_config()).await,
        )
        .await;

        assert_eq!(result.chat_name, "Chat");
        assert_eq!(result.messages_processed, 2);
        assert_eq!(result.embeddings_generated, 0);
        assert_eq!(result.vector_db_indexed, 0);
        assert_eq!(result.graph_db_indexed, 0);
    }

    #[tokio::test]
    async fn test_index_collected_reports_required_qdrant_failure() {
        let _no_key = WithoutOpenAiKey::new();
        let config = IndexConfig {
            use_vector_db: true,
            generate_embeddings: true,
            ..offline_config()
        };

        let result = index_collected(
            vec![analyzed(1, "Ann", "a")],
            "Chat",
            &Targets::connect(&config).await,
        )
        .await;
        assert_eq!(result.failures[0].stage, "qdrant");

        assert_eq!(result.messages_processed, 1);
        assert_eq!(result.embeddings_generated, 0);
        assert_eq!(result.vector_db_indexed, 0);
    }

    #[tokio::test]
    async fn test_embed_messages_attaches_non_empty_embeddings() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.status(200).json_body(serde_json::json!({
                "object": "list",
                "data": [{ "object": "embedding", "index": 0, "embedding": [0.5, 0.25] }],
                "model": "text-embedding-3-small",
                "usage": { "prompt_tokens": 1, "total_tokens": 1 }
            }));
        });
        let service = EmbeddingService::with_config(
            OpenAIConfig::new()
                .with_api_key("test_key")
                .with_api_base(server.base_url()),
            "text-embedding-3-small",
        );
        let mut messages = vec![analyzed(1, "Ann", "first"), analyzed(2, "Bob", "   ")];

        let count = embed_messages(&service, &mut messages)
            .await
            .expect("embeddings");

        assert_eq!(count, 1);
        assert_eq!(messages[0].embedding, Some(vec![0.5, 0.25]));
        assert_eq!(messages[1].embedding, None);
        mock.assert();
    }

    #[tokio::test]
    async fn test_search_similar_requires_openai_key() {
        let _no_key = WithoutOpenAiKey::new();

        let err = search_similar("rust", 5).await.expect_err("no key");

        assert!(err.to_string().contains("OPENAI_API_KEY"), "{err}");
    }

    #[tokio::test]
    async fn test_index_to_vector_db_reports_unreachable_qdrant() {
        assert!(connect_vector(&unreachable_url()).await.is_err());
    }

    struct FaultyStore;

    impl VectorIndex for FaultyStore {
        async fn changes(&self, batch: &[AnalyzedMessage]) -> Result<Vec<AnalyzedMessage>> {
            Ok(batch
                .iter()
                .filter(|m| m.telegram_id != 0)
                .cloned()
                .collect())
        }
        async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize> {
            if batch[0].telegram_id >= 100 {
                anyhow::bail!("second batch offline");
            }
            Ok(batch.len())
        }
    }

    impl GraphIndex for FaultyStore {
        async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize> {
            Ok(batch.len())
        }
    }

    #[tokio::test]
    async fn test_partial_failure_keeps_confirmed_batches_and_independent_destination() {
        let messages: Vec<_> = (0..201)
            .map(|id| {
                let mut msg = analyzed(1, "Ann", "text");
                msg.telegram_id = id;
                msg.embedding = Some(vec![0.1]);
                msg.for_account(9)
            })
            .collect();
        let mut result = IndexResult::new("source", &messages);
        index_vectors(&messages, &FaultyStore, None, &mut result).await;
        index_graph(&messages, &FaultyStore, &mut result).await;
        let err = checked(vec![result])
            .unwrap_err()
            .downcast::<IndexFailure>()
            .unwrap();
        let report = &err.0[0];
        assert_eq!(report.failures[0].stage, "qdrant");
        assert!(report.failures[0].message.contains("offline"));
        assert_eq!(report.vector_db_indexed, 99);
        assert_eq!(report.vector_db_reused, 1);
        assert_eq!(report.graph_db_indexed, 201);
        assert_eq!(report.embeddings_generated, 0);
    }

    #[tokio::test]
    async fn test_uncached_embedding_required_but_disabled() {
        let messages = [analyzed(8, "Ann", "note")];
        let mut result = IndexResult::new("source", &messages);
        index_vectors(&messages, &FaultyStore, None, &mut result).await;
        assert_eq!(result.failures[0].stage, "embedding");
        assert_eq!(result.vector_db_indexed, 0);
        assert!(checked(vec![result]).is_err());
    }

    struct ErrChangesStore;
    impl VectorIndex for ErrChangesStore {
        async fn changes(&self, _batch: &[AnalyzedMessage]) -> Result<Vec<AnalyzedMessage>> {
            anyhow::bail!("changes boom")
        }
        async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize> {
            Ok(batch.len())
        }
    }

    struct ShortAckStore;
    impl VectorIndex for ShortAckStore {
        async fn changes(&self, batch: &[AnalyzedMessage]) -> Result<Vec<AnalyzedMessage>> {
            Ok(batch.to_vec())
        }
        async fn write(&self, batch: &[AnalyzedMessage]) -> Result<usize> {
            Ok(batch.len().saturating_sub(1))
        }
    }

    struct ErrGraphStore;
    impl GraphIndex for ErrGraphStore {
        async fn write(&self, _batch: &[AnalyzedMessage]) -> Result<usize> {
            anyhow::bail!("graph boom")
        }
    }

    #[tokio::test]
    async fn test_index_error_branches_and_short_ack() {
        let mut cached = analyzed(1, "Ann", "cached");
        cached.embedding = Some(vec![0.5]);
        let uncached = analyzed(2, "Bob", "needs embed");

        // changes() failure
        let mut r1 = IndexResult::new("s1", std::slice::from_ref(&cached));
        index_vectors(
            std::slice::from_ref(&cached),
            &ErrChangesStore,
            None,
            &mut r1,
        )
        .await;
        assert_eq!(r1.failures[0].stage, "qdrant");
        assert!(r1.failures[0].message.contains("changes boom"));

        // Some(Err(e)) embedding service error
        let emb_err: Result<EmbeddingService> = Err(anyhow::anyhow!("no key"));
        let mut r2 = IndexResult::new("s2", std::slice::from_ref(&uncached));
        index_vectors(
            std::slice::from_ref(&uncached),
            &ShortAckStore,
            Some(&emb_err),
            &mut r2,
        )
        .await;
        assert_eq!(r2.failures[0].stage, "embedding");
        assert!(r2.failures[0].message.contains("no key"));

        // incomplete batch acknowledgement
        let mut r3 = IndexResult::new("s3", std::slice::from_ref(&cached));
        index_vectors(std::slice::from_ref(&cached), &ShortAckStore, None, &mut r3).await;
        assert_eq!(r3.failures[0].stage, "qdrant");
        assert!(r3.failures[0].message.contains("incomplete batch"));

        // graph write failure
        let mut r4 = IndexResult::new("s4", std::slice::from_ref(&cached));
        index_graph(std::slice::from_ref(&cached), &ErrGraphStore, &mut r4).await;
        assert_eq!(r4.failures[0].stage, "neo4j");
        assert!(r4.failures[0].message.contains("graph boom"));
    }
}
