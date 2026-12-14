//! Semantic search in indexed messages

use anyhow::Result;
use tracing::info;

use crate::analysis::{
    embeddings::EmbeddingService,
    graph_db::{GraphStats, GraphStore},
    models::AnalyzedMessage,
    vector_db::{CollectionStats, SearchFilter, VectorStore},
};

/// Search configuration
pub struct SearchConfig {
    /// Qdrant URL
    pub qdrant_url: String,
    /// Number of results to return
    pub limit: u64,
    /// Filter by chat ID
    pub chat_id: Option<i64>,
    /// Filter by sender ID
    pub sender_id: Option<i64>,
    /// Filter to only outgoing messages
    pub outgoing_only: bool,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            qdrant_url: std::env::var("QDRANT_URL")
                .unwrap_or_else(|_| "http://localhost:6333".to_string()),
            limit: 10,
            chat_id: None,
            sender_id: None,
            outgoing_only: false,
        }
    }
}

/// Semantic search for similar messages
pub async fn search_messages(query: &str, config: &SearchConfig) -> Result<Vec<SearchResult>> {
    info!("Searching for: '{}'", query);

    // Generate embedding for query
    let embedding_service = EmbeddingService::new()?;
    let query_embedding = embedding_service.embed(query).await?;

    let filter_option = search_filter(config);

    // Search vector DB
    let store = VectorStore::new(&config.qdrant_url).await?;
    let results = store
        .search(query_embedding, config.limit, filter_option)
        .await?;

    info!("Found {} results", results.len());

    Ok(results
        .into_iter()
        .map(|r| SearchResult {
            message: r.message,
            score: r.score,
        })
        .collect())
}

/// Qdrant filter for the configured chat/sender/outgoing restrictions, if any.
fn search_filter(config: &SearchConfig) -> Option<SearchFilter> {
    if config.chat_id.is_none() && config.sender_id.is_none() && !config.outgoing_only {
        return None;
    }

    let mut filter = SearchFilter::new();
    if let Some(chat_id) = config.chat_id {
        filter = filter.chat(chat_id);
    }
    if let Some(sender_id) = config.sender_id {
        filter = filter.sender(sender_id);
    }
    if config.outgoing_only {
        filter = filter.outgoing(true);
    }
    Some(filter)
}

/// Find conversation context for a message
pub async fn find_conversation(message_uuid: &str, depth: usize) -> Result<Vec<AnalyzedMessage>> {
    info!("Finding conversation for message: {}", message_uuid);

    let graph = GraphStore::from_env().await?;
    let messages = graph.find_conversation_thread(message_uuid, depth).await?;

    info!("Found {} messages in conversation", messages.len());

    Ok(messages)
}

/// Find users who interact most with a given user
pub async fn find_contacts(user_id: i64, limit: usize) -> Result<Vec<ContactResult>> {
    info!("Finding contacts for user: {}", user_id);

    let graph = GraphStore::from_env().await?;
    let users = graph.find_interacting_users(user_id, limit).await?;

    Ok(users
        .into_iter()
        .map(|u| ContactResult {
            user_id: u.user_id,
            name: u.name,
            message_count: u.message_count,
        })
        .collect())
}

/// Search result with score
#[derive(Debug)]
pub struct SearchResult {
    pub message: AnalyzedMessage,
    pub score: f32,
}

/// Contact result
#[derive(Debug)]
pub struct ContactResult {
    pub user_id: i64,
    pub name: String,
    pub message_count: u32,
}

/// Get database statistics
pub async fn get_stats() -> Result<Stats> {
    let qdrant_url =
        std::env::var("QDRANT_URL").unwrap_or_else(|_| "http://localhost:6333".to_string());

    let vector_store = VectorStore::new(&qdrant_url).await?;
    let vector_stats = vector_store.stats().await?;

    let graph_stats = match GraphStore::from_env().await {
        Ok(graph) => Some(graph.stats().await?),
        Err(_) => None,
    };

    Ok(combine_stats(vector_stats, graph_stats))
}

/// Merge vector-store stats with optional graph stats (absent when Neo4j is unavailable).
fn combine_stats(vector_stats: CollectionStats, graph_stats: Option<GraphStats>) -> Stats {
    Stats {
        vector_points: vector_stats.points_count,
        vector_dimension: vector_stats.dimension,
        graph_users: graph_stats.as_ref().map(|s| s.user_count),
        graph_chats: graph_stats.as_ref().map(|s| s.chat_count),
        graph_messages: graph_stats.as_ref().map(|s| s.message_count),
        graph_relations: graph_stats.as_ref().map(|s| s.relation_count),
    }
}

/// Combined statistics
#[derive(Debug)]
pub struct Stats {
    pub vector_points: u64,
    pub vector_dimension: usize,
    pub graph_users: Option<u64>,
    pub graph_chats: Option<u64>,
    pub graph_messages: Option<u64>,
    pub graph_relations: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_config_default() {
        let config = SearchConfig::default();
        assert_eq!(config.limit, 10);
        assert!(config.chat_id.is_none());
        assert!(config.sender_id.is_none());
        assert!(!config.outgoing_only);
    }

    #[test]
    fn test_search_config_custom() {
        let config = SearchConfig {
            qdrant_url: "http://custom:6333".to_string(),
            limit: 50,
            chat_id: Some(123),
            sender_id: Some(456),
            outgoing_only: true,
        };
        assert_eq!(config.qdrant_url, "http://custom:6333");
        assert_eq!(config.limit, 50);
        assert_eq!(config.chat_id, Some(123));
        assert_eq!(config.sender_id, Some(456));
        assert!(config.outgoing_only);
    }

    #[test]
    fn test_search_result_debug() {
        let msg = AnalyzedMessage::default();
        let result = SearchResult {
            message: msg,
            score: 0.95,
        };
        assert!(format!("{:?}", result).contains("0.95"));
    }

    #[test]
    fn test_contact_result_debug() {
        let contact = ContactResult {
            user_id: 123,
            name: "Test User".to_string(),
            message_count: 42,
        };
        assert!(format!("{:?}", contact).contains("123"));
        assert!(format!("{:?}", contact).contains("Test User"));
        assert!(format!("{:?}", contact).contains("42"));
    }

    #[test]
    fn test_stats_debug() {
        let stats = Stats {
            vector_points: 1000,
            vector_dimension: 1536,
            graph_users: Some(100),
            graph_chats: Some(50),
            graph_messages: Some(5000),
            graph_relations: Some(10000),
        };
        assert!(format!("{:?}", stats).contains("1000"));
        assert!(format!("{:?}", stats).contains("1536"));
    }

    #[test]
    fn test_stats_with_none_values() {
        let stats = Stats {
            vector_points: 500,
            vector_dimension: 768,
            graph_users: None,
            graph_chats: None,
            graph_messages: None,
            graph_relations: None,
        };
        assert!(format!("{:?}", stats).contains("None"));
    }

    fn config(chat_id: Option<i64>, sender_id: Option<i64>, outgoing_only: bool) -> SearchConfig {
        SearchConfig {
            qdrant_url: "http://qdrant.test:6333".to_string(),
            limit: 5,
            chat_id,
            sender_id,
            outgoing_only,
        }
    }

    #[test]
    fn test_search_filter_absent_without_restrictions() {
        assert!(search_filter(&config(None, None, false)).is_none());
    }

    #[test]
    fn test_search_filter_includes_each_restriction() {
        let chat_only = search_filter(&config(Some(-100), None, false)).expect("filter");
        assert_eq!(chat_only.chat_id, Some(-100));
        assert_eq!(chat_only.sender_id, None);
        assert_eq!(chat_only.is_outgoing, None);

        let outgoing_only = search_filter(&config(None, None, true)).expect("filter");
        assert_eq!(outgoing_only.chat_id, None);
        assert_eq!(outgoing_only.is_outgoing, Some(true));

        let all = search_filter(&config(Some(1), Some(2), true)).expect("filter");
        assert_eq!(
            (all.chat_id, all.sender_id, all.is_outgoing),
            (Some(1), Some(2), Some(true))
        );
    }

    #[test]
    fn test_combine_stats_with_graph() {
        let graph = GraphStats {
            user_count: 10,
            chat_count: 3,
            message_count: 500,
            relation_count: 42,
        };

        let stats = combine_stats(
            CollectionStats {
                points_count: 500,
                dimension: 1536,
            },
            Some(graph),
        );

        assert_eq!(stats.vector_points, 500);
        assert_eq!(stats.vector_dimension, 1536);
        assert_eq!(stats.graph_users, Some(10));
        assert_eq!(stats.graph_chats, Some(3));
        assert_eq!(stats.graph_messages, Some(500));
        assert_eq!(stats.graph_relations, Some(42));
    }

    #[test]
    fn test_combine_stats_without_graph() {
        let stats = combine_stats(
            CollectionStats {
                points_count: 7,
                dimension: 768,
            },
            None,
        );

        assert_eq!((stats.vector_points, stats.vector_dimension), (7, 768));
        assert_eq!(stats.graph_users, None);
        assert_eq!(stats.graph_chats, None);
        assert_eq!(stats.graph_messages, None);
        assert_eq!(stats.graph_relations, None);
    }
}
