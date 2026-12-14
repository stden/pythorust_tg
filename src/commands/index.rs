//! Index messages to vector and graph databases

use std::collections::HashMap;

use anyhow::Result;
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::Client;
use tracing::{debug, error, info, warn};

use crate::analysis::{
    embeddings::EmbeddingService,
    graph_db::GraphStore,
    models::{AnalyzedMessage, ChatNode, UserNode},
    vector_db::VectorStore,
};
use crate::chat::resolve_chat;
use crate::config::{ChatEntity, Config};
use crate::session::SessionLock;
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
                .unwrap_or_else(|_| "http://localhost:6333".to_string()),
            use_vector_db: true,
            use_graph_db: true,
            limit: 1000,
            generate_embeddings: true,
        }
    }
}

/// Index messages from a chat to databases
pub async fn index_chat(
    client: &Client,
    chat_entity: &ChatEntity,
    chat_name: &str,
    config: &IndexConfig,
) -> Result<IndexResult> {
    info!("Indexing chat: {}", chat_name);

    let peer = resolve_chat(client, chat_entity).await?;
    let chat_id: i64 = peer.id().to_string().parse().unwrap_or(0);
    let mut messages_iter = client.iter_messages(crate::chat::peer_ref(&peer).await?);

    // Collect messages
    let mut analyzed_messages = Vec::new();

    while let Some(message) = messages_iter.next().await? {
        if analyzed_messages.len() >= config.limit {
            break;
        }

        if let Some(analyzed) = analyze_message(&message, chat_name, chat_id).await {
            analyzed_messages.push(analyzed);
        }
    }

    info!(
        "Collected {} messages from {}",
        analyzed_messages.len(),
        chat_name
    );

    Ok(index_collected(analyzed_messages, chat_name, config).await)
}

/// Embed and store collected messages as `config` asks; failures are logged, not returned.
async fn index_collected(
    mut analyzed_messages: Vec<AnalyzedMessage>,
    chat_name: &str,
    config: &IndexConfig,
) -> IndexResult {
    let user_stats = user_stats_for(&analyzed_messages);

    let mut result = IndexResult {
        chat_name: chat_name.to_string(),
        messages_processed: analyzed_messages.len(),
        embeddings_generated: 0,
        vector_db_indexed: 0,
        graph_db_indexed: 0,
    };

    // Generate embeddings if enabled
    if config.generate_embeddings && !analyzed_messages.is_empty() {
        match generate_embeddings(&mut analyzed_messages).await {
            Ok(count) => {
                result.embeddings_generated = count;
                info!("Generated {} embeddings", count);
            }
            Err(e) => {
                warn!("Failed to generate embeddings: {}", e);
            }
        }
    }

    // Index to vector database
    if config.use_vector_db {
        match index_to_vector_db(&config.qdrant_url, &analyzed_messages).await {
            Ok(count) => {
                result.vector_db_indexed = count;
                info!("Indexed {} messages to Qdrant", count);
            }
            Err(e) => {
                error!("Failed to index to vector DB: {}", e);
            }
        }
    }

    // Index to graph database
    if config.use_graph_db {
        match index_to_graph_db(&analyzed_messages, &user_stats, chat_name).await {
            Ok(count) => {
                result.graph_db_indexed = count;
                info!("Indexed {} messages to Neo4j", count);
            }
            Err(e) => {
                error!("Failed to index to graph DB: {}", e);
            }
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
    if message.text().is_empty() {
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
    let sender_id: i64 = sender.id().to_string().parse().unwrap_or(0);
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

/// Generate embeddings for messages
async fn generate_embeddings(messages: &mut [AnalyzedMessage]) -> Result<usize> {
    let embedding_service = EmbeddingService::new()?;
    embed_messages(&embedding_service, messages).await
}

/// Attach embeddings from `embedding_service` to `messages`; returns how many got one.
async fn embed_messages(
    embedding_service: &EmbeddingService,
    messages: &mut [AnalyzedMessage],
) -> Result<usize> {
    // Batch texts for embedding
    let texts: Vec<String> = messages.iter().map(|m| m.text.clone()).collect();

    // Process in batches of 100
    let mut count = 0;
    for (chunk_idx, chunk) in texts.chunks(100).enumerate() {
        debug!("Processing embedding batch {}", chunk_idx + 1);

        let embeddings = embedding_service.embed_batch(chunk).await?;

        for (i, embedding) in embeddings.into_iter().enumerate() {
            let msg_idx = chunk_idx * 100 + i;
            if msg_idx < messages.len() && !embedding.is_empty() {
                messages[msg_idx].embedding = Some(embedding);
                count += 1;
            }
        }
    }

    Ok(count)
}

/// Index messages to Qdrant
async fn index_to_vector_db(url: &str, messages: &[AnalyzedMessage]) -> Result<usize> {
    let store = VectorStore::new(url).await?;
    store.init_collection().await?;
    store.upsert_messages(messages).await
}

/// Index messages to Neo4j
async fn index_to_graph_db(
    messages: &[AnalyzedMessage],
    user_stats: &HashMap<i64, UserStats>,
    chat_name: &str,
) -> Result<usize> {
    let store = GraphStore::from_env().await?;
    store.init_schema().await?;

    // Upsert chat
    let chat = ChatNode {
        chat_id: messages.first().map(|m| m.chat_id).unwrap_or(0),
        name: chat_name.to_string(),
        chat_type: "group".to_string(),
        message_count: messages.len() as u32,
        participant_count: user_stats.len() as u32,
    };
    store.upsert_chat(&chat).await?;

    // Upsert users
    for (user_id, stats) in user_stats {
        let user = UserNode {
            user_id: *user_id,
            name: stats.name.clone(),
            username: None,
            message_count: stats.message_count,
            reactions_received: stats.reactions_received,
            avg_sentiment: None,
            active_chats: vec![chat.chat_id],
        };
        store.upsert_user(&user).await?;
    }

    // Upsert messages
    store.upsert_messages(messages).await
}

struct UserStats {
    name: String,
    message_count: u32,
    reactions_received: u32,
}

/// Result of indexing operation
#[derive(Debug)]
pub struct IndexResult {
    pub chat_name: String,
    pub messages_processed: usize,
    pub embeddings_generated: usize,
    pub vector_db_indexed: usize,
    pub graph_db_indexed: usize,
}

/// Index all configured chats
pub async fn index_all_chats(config: &IndexConfig) -> Result<Vec<IndexResult>> {
    let app_config = Config::new();
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    let mut results = Vec::new();

    for (name, entity) in &app_config.chats {
        match index_chat(&client, entity, name, config).await {
            Ok(result) => {
                info!("Successfully indexed {}: {:?}", name, result);
                results.push(result);
            }
            Err(e) => {
                error!("Failed to index {}: {}", name, e);
            }
        }
    }

    Ok(results)
}

/// Search similar messages using vector DB
pub async fn search_similar(query: &str, limit: u64) -> Result<Vec<AnalyzedMessage>> {
    let embedding_service = EmbeddingService::new()?;
    let query_embedding = embedding_service.embed(query).await?;

    let qdrant_url =
        std::env::var("QDRANT_URL").unwrap_or_else(|_| "http://localhost:6333".to_string());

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
            &offline_config(),
        )
        .await;

        assert_eq!(result.chat_name, "Chat");
        assert_eq!(result.messages_processed, 2);
        assert_eq!(result.embeddings_generated, 0);
        assert_eq!(result.vector_db_indexed, 0);
        assert_eq!(result.graph_db_indexed, 0);
    }

    #[tokio::test]
    async fn test_index_collected_logs_embedding_and_qdrant_failures() {
        let _no_key = WithoutOpenAiKey::new();
        let config = IndexConfig {
            use_vector_db: true,
            generate_embeddings: true,
            ..offline_config()
        };

        let result = index_collected(vec![analyzed(1, "Ann", "a")], "Chat", &config).await;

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
        let messages = [analyzed(1, "Ann", "a")];

        assert!(index_to_vector_db(&unreachable_url(), &messages)
            .await
            .is_err());
    }
}
