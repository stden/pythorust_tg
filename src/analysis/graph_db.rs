//! Graph database integration with Neo4j

use anyhow::Result;
use neo4rs::{query, Graph, Node};
use tracing::{debug, info};

use super::models::{AnalyzedMessage, ChatNode, MessageRelation, UserNode};

/// Graph store backed by Neo4j
pub struct GraphStore {
    graph: Graph,
}

impl GraphStore {
    /// Connect to Neo4j server
    pub async fn new(uri: &str, user: &str, password: &str) -> Result<Self> {
        let graph = Graph::new(uri, user, password).await?;

        Ok(Self { graph })
    }

    /// Connect using environment variables
    pub async fn from_env() -> Result<Self> {
        Self::from_vars(|key| std::env::var(key).ok()).await
    }

    /// Connect using settings from a variable lookup (the process environment in production).
    async fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let uri = var("NEO4J_URI").unwrap_or_else(|| "bolt://localhost:7687".to_string());
        let user = var("NEO4J_USER").unwrap_or_else(|| "neo4j".to_string());
        let password =
            var("NEO4J_PASSWORD").ok_or_else(|| anyhow::anyhow!("NEO4J_PASSWORD not set"))?;

        Self::new(&uri, &user, &password).await
    }

    /// Initialize schema with constraints and indexes
    pub async fn init_schema(&self) -> Result<()> {
        info!("Initializing Neo4j schema...");

        // Create constraints for unique IDs
        let constraints = [
            "CREATE CONSTRAINT user_id IF NOT EXISTS FOR (u:User) REQUIRE u.user_id IS UNIQUE",
            "CREATE CONSTRAINT chat_id IF NOT EXISTS FOR (c:Chat) REQUIRE c.chat_id IS UNIQUE",
            "CREATE CONSTRAINT message_id IF NOT EXISTS FOR (m:Message) REQUIRE m.uuid IS UNIQUE",
        ];

        for constraint in constraints {
            self.graph.run(query(constraint)).await?;
        }

        // Create indexes for common queries
        let indexes = [
            "CREATE INDEX user_name IF NOT EXISTS FOR (u:User) ON (u.name)",
            "CREATE INDEX chat_name IF NOT EXISTS FOR (c:Chat) ON (c.name)",
            "CREATE INDEX message_timestamp IF NOT EXISTS FOR (m:Message) ON (m.timestamp)",
            "CREATE INDEX message_telegram_id IF NOT EXISTS FOR (m:Message) ON (m.telegram_id)",
        ];

        for index in indexes {
            self.graph.run(query(index)).await?;
        }

        info!("Schema initialized successfully");
        Ok(())
    }

    /// Create or update a user node
    pub async fn upsert_user(&self, user: &UserNode) -> Result<()> {
        let q = query(
            "MERGE (u:User {user_id: $user_id})
             SET u.name = $name,
                 u.username = $username,
                 u.message_count = $message_count,
                 u.reactions_received = $reactions_received,
                 u.avg_sentiment = $avg_sentiment,
                 u.updated_at = datetime()",
        )
        .param("user_id", user.user_id)
        .param("name", user.name.clone())
        .param("username", user.username.clone())
        .param("message_count", user.message_count as i64)
        .param("reactions_received", user.reactions_received as i64)
        .param("avg_sentiment", user.avg_sentiment);

        self.graph.run(q).await?;
        debug!("Upserted user: {} ({})", user.name, user.user_id);
        Ok(())
    }

    /// Create or update a chat node
    pub async fn upsert_chat(&self, chat: &ChatNode) -> Result<()> {
        let q = query(
            "MERGE (c:Chat {chat_id: $chat_id})
             SET c.name = $name,
                 c.chat_type = $chat_type,
                 c.message_count = $message_count,
                 c.participant_count = $participant_count,
                 c.updated_at = datetime()",
        )
        .param("chat_id", chat.chat_id)
        .param("name", chat.name.clone())
        .param("chat_type", chat.chat_type.clone())
        .param("message_count", chat.message_count as i64)
        .param("participant_count", chat.participant_count as i64);

        self.graph.run(q).await?;
        debug!("Upserted chat: {} ({})", chat.name, chat.chat_id);
        Ok(())
    }

    /// Create or update a message node with all relationships
    pub async fn upsert_message(&self, msg: &AnalyzedMessage) -> Result<()> {
        // Create message node
        let q = query(
            "MERGE (m:Message {uuid: $uuid})
             SET m.telegram_id = $telegram_id,
                 m.text = $text,
                 m.timestamp = datetime($timestamp),
                 m.reaction_count = $reaction_count,
                 m.reactions = $reactions,
                 m.is_outgoing = $is_outgoing,
                 m.topics = $topics,
                 m.sentiment = $sentiment",
        )
        .param("uuid", msg.id.to_string())
        .param("telegram_id", msg.telegram_id)
        .param("text", msg.text.clone())
        .param("timestamp", msg.timestamp.to_rfc3339())
        .param("reaction_count", msg.reaction_count as i64)
        .param("reactions", msg.reactions.clone())
        .param("is_outgoing", msg.is_outgoing)
        .param("topics", msg.topics.clone())
        .param("sentiment", msg.sentiment);

        self.graph.run(q).await?;

        // Create SENT_BY relationship
        let sent_by = query(
            "MATCH (m:Message {uuid: $uuid})
             MERGE (u:User {user_id: $sender_id})
             ON CREATE SET u.name = $sender_name
             MERGE (u)-[:SENT]->(m)",
        )
        .param("uuid", msg.id.to_string())
        .param("sender_id", msg.sender_id)
        .param("sender_name", msg.sender_name.clone());

        self.graph.run(sent_by).await?;

        // Create IN_CHAT relationship
        let in_chat = query(
            "MATCH (m:Message {uuid: $uuid})
             MERGE (c:Chat {chat_id: $chat_id})
             ON CREATE SET c.name = $chat_name
             MERGE (m)-[:IN_CHAT]->(c)",
        )
        .param("uuid", msg.id.to_string())
        .param("chat_id", msg.chat_id)
        .param("chat_name", msg.chat_name.clone());

        self.graph.run(in_chat).await?;

        // Create REPLIES_TO relationship if applicable
        if let Some(reply_to_id) = msg.reply_to_id {
            let replies_to = query(
                "MATCH (m:Message {uuid: $uuid})
                 MATCH (target:Message {telegram_id: $reply_to_id})
                 WHERE (target)-[:IN_CHAT]->(:Chat {chat_id: $chat_id})
                 MERGE (m)-[:REPLIES_TO]->(target)",
            )
            .param("uuid", msg.id.to_string())
            .param("reply_to_id", reply_to_id)
            .param("chat_id", msg.chat_id);

            self.graph.run(replies_to).await?;
        }

        debug!("Upserted message: {}", msg.id);
        Ok(())
    }

    /// Bulk upsert messages
    pub async fn upsert_messages(&self, messages: &[AnalyzedMessage]) -> Result<usize> {
        let mut count = 0;
        for msg in messages {
            self.upsert_message(msg).await?;
            count += 1;
        }
        info!("Upserted {} messages to Neo4j", count);
        Ok(count)
    }

    /// Create a relationship between nodes
    pub async fn create_relation(&self, relation: &MessageRelation) -> Result<()> {
        let rel_type = relation.relation_type.as_str();

        // Dynamic relationship type requires string interpolation
        // This is safe because rel_type comes from our enum
        let cypher = format!(
            "MATCH (a {{uuid: $from_id}})
             MATCH (b {{uuid: $to_id}})
             MERGE (a)-[r:{}]->(b)
             SET r.weight = $weight,
                 r.properties = $properties",
            rel_type
        );

        let q = query(&cypher)
            .param("from_id", relation.from_id.clone())
            .param("to_id", relation.to_id.clone())
            .param("weight", relation.weight as f64)
            .param("properties", relation.properties.to_string());

        self.graph.run(q).await?;
        debug!(
            "Created relation: {} -[{}]-> {}",
            relation.from_id, rel_type, relation.to_id
        );
        Ok(())
    }

    /// Find users who interact most with a given user
    pub async fn find_interacting_users(
        &self,
        user_id: i64,
        limit: usize,
    ) -> Result<Vec<UserNode>> {
        let q = query(
            "MATCH (u:User {user_id: $user_id})-[:SENT]->(m:Message)-[:IN_CHAT]->(c:Chat)
             MATCH (other:User)-[:SENT]->(om:Message)-[:IN_CHAT]->(c)
             WHERE other.user_id <> $user_id
             WITH other, count(om) as interactions
             ORDER BY interactions DESC
             LIMIT $limit
             RETURN other",
        )
        .param("user_id", user_id)
        .param("limit", limit as i64);

        let mut result = self.graph.execute(q).await?;
        let mut users = Vec::new();

        while let Some(row) = result.next().await? {
            if let Ok(node) = row.get::<Node>("other") {
                let user = UserNode {
                    user_id: node.get("user_id").unwrap_or(0),
                    name: node.get("name").unwrap_or_default(),
                    username: node.get("username").ok(),
                    message_count: node.get::<i64>("message_count").unwrap_or(0) as u32,
                    reactions_received: node.get::<i64>("reactions_received").unwrap_or(0) as u32,
                    avg_sentiment: node.get("avg_sentiment").ok(),
                    active_chats: Vec::new(),
                };
                users.push(user);
            }
        }

        Ok(users)
    }

    /// Find messages in a conversation thread (replies chain)
    pub async fn find_conversation_thread(
        &self,
        message_uuid: &str,
        depth: usize,
    ) -> Result<Vec<AnalyzedMessage>> {
        let q = query(
            "MATCH path = (start:Message {uuid: $uuid})-[:REPLIES_TO*0..$depth]-(related)
             UNWIND nodes(path) as m
             WITH DISTINCT m
             MATCH (sender:User)-[:SENT]->(m)
             MATCH (m)-[:IN_CHAT]->(chat:Chat)
             RETURN m, sender, chat
             ORDER BY m.timestamp",
        )
        .param("uuid", message_uuid)
        .param("depth", depth as i64);

        let mut result = self.graph.execute(q).await?;
        let mut messages = Vec::new();

        while let Some(row) = result.next().await? {
            if let (Ok(m), Ok(sender), Ok(chat)) = (
                row.get::<Node>("m"),
                row.get::<Node>("sender"),
                row.get::<Node>("chat"),
            ) {
                let msg = AnalyzedMessage {
                    id: m
                        .get::<String>("uuid")
                        .ok()
                        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
                        .unwrap_or_else(uuid::Uuid::new_v4),
                    telegram_id: m.get("telegram_id").unwrap_or(0),
                    chat_id: chat.get("chat_id").unwrap_or(0),
                    chat_name: chat.get("name").unwrap_or_default(),
                    sender_id: sender.get("user_id").unwrap_or(0),
                    sender_name: sender.get("name").unwrap_or_default(),
                    text: m.get("text").unwrap_or_default(),
                    timestamp: chrono::DateTime::parse_from_rfc3339(
                        &m.get::<String>("timestamp").unwrap_or_default(),
                    )
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .unwrap_or_else(|_| chrono::Utc::now()),
                    reply_to_id: m.get("reply_to_id").ok(),
                    reaction_count: m.get::<i64>("reaction_count").unwrap_or(0) as u32,
                    reactions: m.get("reactions").unwrap_or_default(),
                    is_outgoing: m.get("is_outgoing").unwrap_or(false),
                    embedding: None,
                    topics: m.get("topics").unwrap_or_default(),
                    sentiment: m.get("sentiment").ok(),
                };
                messages.push(msg);
            }
        }

        Ok(messages)
    }

    /// Get graph statistics
    pub async fn stats(&self) -> Result<GraphStats> {
        let counts = query(
            "MATCH (u:User) WITH count(u) as users
             MATCH (c:Chat) WITH users, count(c) as chats
             MATCH (m:Message) WITH users, chats, count(m) as messages
             MATCH ()-[r]->() WITH users, chats, messages, count(r) as relations
             RETURN users, chats, messages, relations",
        );

        let mut result = self.graph.execute(counts).await?;

        if let Some(row) = result.next().await? {
            return Ok(GraphStats {
                user_count: row.get::<i64>("users").unwrap_or(0) as u64,
                chat_count: row.get::<i64>("chats").unwrap_or(0) as u64,
                message_count: row.get::<i64>("messages").unwrap_or(0) as u64,
                relation_count: row.get::<i64>("relations").unwrap_or(0) as u64,
            });
        }

        Ok(GraphStats::default())
    }
}

/// Graph statistics
#[derive(Debug, Default)]
pub struct GraphStats {
    pub user_count: u64,
    pub chat_count: u64,
    pub message_count: u64,
    pub relation_count: u64,
}

#[cfg(test)]
mod tests {
    use super::fake_bolt::{node, FakeNeo4j, Pack, Reply};
    use super::*;
    use crate::analysis::models::RelationType;
    use chrono::TimeZone;

    #[test]
    fn test_graph_stats_default() {
        let stats = GraphStats::default();
        assert_eq!(stats.user_count, 0);
        assert_eq!(stats.chat_count, 0);
        assert_eq!(stats.message_count, 0);
        assert_eq!(stats.relation_count, 0);
    }

    #[test]
    fn test_graph_stats_custom() {
        let stats = GraphStats {
            user_count: 100,
            chat_count: 50,
            message_count: 5000,
            relation_count: 10000,
        };
        assert_eq!(stats.user_count, 100);
        assert_eq!(stats.chat_count, 50);
        assert_eq!(stats.message_count, 5000);
        assert_eq!(stats.relation_count, 10000);
    }

    #[test]
    fn test_graph_stats_debug() {
        let stats = GraphStats {
            user_count: 42,
            chat_count: 10,
            message_count: 1000,
            relation_count: 2000,
        };
        let debug = format!("{:?}", stats);
        assert!(debug.contains("42"));
        assert!(debug.contains("10"));
        assert!(debug.contains("1000"));
        assert!(debug.contains("2000"));
    }

    #[test]
    fn test_graph_stats_creation() {
        let stats = GraphStats {
            user_count: 5,
            chat_count: 3,
            message_count: 100,
            relation_count: 200,
        };

        assert!(stats.user_count > 0);
        assert!(stats.chat_count > 0);
        assert!(stats.message_count > 0);
        assert!(stats.relation_count > 0);
        assert!(stats.relation_count >= stats.message_count);
    }

    #[tokio::test]
    async fn test_graph_store_from_vars_requires_password() {
        let result = GraphStore::from_vars(|_| None).await;

        let err = result.err().expect("missing password must fail");
        assert!(err.to_string().contains("NEO4J_PASSWORD not set"));
    }

    #[test]
    fn test_graph_stats_zero_values() {
        let stats = GraphStats::default();
        assert_eq!(stats.user_count, 0);
        assert_eq!(stats.chat_count, 0);
        assert_eq!(stats.message_count, 0);
        assert_eq!(stats.relation_count, 0);
    }

    #[test]
    fn test_graph_stats_large_values() {
        let stats = GraphStats {
            user_count: u64::MAX,
            chat_count: u64::MAX,
            message_count: u64::MAX,
            relation_count: u64::MAX,
        };

        assert_eq!(stats.user_count, u64::MAX);
        assert_eq!(stats.chat_count, u64::MAX);
    }

    #[test]
    fn test_graph_stats_mixed_values() {
        let stats = GraphStats {
            user_count: 1000000,
            chat_count: 500,
            message_count: 10000000,
            relation_count: 50000000,
        };

        assert!(stats.relation_count > stats.message_count);
        assert!(stats.message_count > stats.user_count);
        assert!(stats.user_count > stats.chat_count);
    }

    #[test]
    fn test_graph_stats_debug_contains_struct_name() {
        let stats = GraphStats::default();
        let debug = format!("{:?}", stats);

        assert!(debug.contains("GraphStats"));
    }

    #[test]
    fn test_graph_stats_all_fields_accessible() {
        let stats = GraphStats {
            user_count: 11,
            chat_count: 22,
            message_count: 33,
            relation_count: 44,
        };

        let total =
            stats.user_count + stats.chat_count + stats.message_count + stats.relation_count;
        assert_eq!(total, 110);
    }

    #[test]
    fn test_graph_stats_default_is_empty() {
        let stats = GraphStats::default();

        assert_eq!(
            stats.user_count + stats.chat_count + stats.message_count + stats.relation_count,
            0
        );
    }

    #[test]
    fn test_graph_stats_realistic_values() {
        // Simulate realistic graph database stats
        let stats = GraphStats {
            user_count: 5000,
            chat_count: 150,
            message_count: 250000,
            relation_count: 750000,
        };

        // Typical ratios in a messaging app
        assert!(stats.relation_count > stats.message_count);
        assert!(stats.message_count > stats.user_count);
        assert!(stats.user_count > stats.chat_count);
    }

    fn user_node() -> UserNode {
        UserNode {
            user_id: 7,
            name: "Alice".to_string(),
            username: Some("alice".to_string()),
            message_count: 12,
            reactions_received: 3,
            avg_sentiment: Some(0.5),
            active_chats: vec![1],
        }
    }

    fn message(reply_to_id: Option<i32>) -> AnalyzedMessage {
        let mut msg = AnalyzedMessage::new(
            101,
            -1001,
            "Rustaceans".to_string(),
            7,
            "Alice".to_string(),
            "Hello graph".to_string(),
            chrono::Utc.with_ymd_and_hms(2025, 1, 2, 3, 4, 5).unwrap(),
        );
        msg.reply_to_id = reply_to_id;
        msg.reaction_count = 2;
        msg.reactions = vec!["👍".to_string()];
        msg.topics = vec!["rust".to_string()];
        msg.sentiment = Some(0.25);
        msg.is_outgoing = true;
        msg
    }

    async fn store_for(server: &FakeNeo4j) -> GraphStore {
        GraphStore::new(&server.uri, "neo4j", "secret")
            .await
            .expect("lazy Neo4j connection")
    }

    #[tokio::test]
    async fn test_graph_store_from_vars_authenticates_with_configured_user() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;
        let vars: std::collections::HashMap<&str, String> = [
            ("NEO4J_URI", server.uri.clone()),
            ("NEO4J_USER", "graph-user".to_string()),
            ("NEO4J_PASSWORD", "graph-pass".to_string()),
        ]
        .into();
        let store = GraphStore::from_vars(move |key| vars.get(key).cloned())
            .await
            .expect("store");

        store.upsert_user(&user_node()).await.expect("query");

        assert_eq!(
            server.principals(),
            vec![Some(Pack::Str("graph-user".to_string()))]
        );
    }

    #[tokio::test]
    async fn test_init_schema_creates_idempotent_constraints_and_indexes() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;

        store_for(&server)
            .await
            .init_schema()
            .await
            .expect("schema");

        let queries = server.queries();
        assert_eq!(queries.len(), 7);
        assert!(queries[..3]
            .iter()
            .all(|q| q.starts_with("CREATE CONSTRAINT")));
        assert!(queries[3..].iter().all(|q| q.starts_with("CREATE INDEX")));
        assert!(queries.iter().all(|q| q.contains("IF NOT EXISTS")));
    }

    #[tokio::test]
    async fn test_upsert_user_merges_by_user_id() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;

        store_for(&server)
            .await
            .upsert_user(&user_node())
            .await
            .expect("upsert");

        let runs = server.runs();
        assert_eq!(runs.len(), 1);
        assert!(runs[0].query.contains("MERGE (u:User {user_id: $user_id})"));
        assert_eq!(runs[0].param("user_id"), &Pack::Int(7));
        assert_eq!(runs[0].param("name"), &Pack::Str("Alice".to_string()));
        assert_eq!(runs[0].param("username"), &Pack::Str("alice".to_string()));
        assert_eq!(runs[0].param("message_count"), &Pack::Int(12));
        assert_eq!(runs[0].param("reactions_received"), &Pack::Int(3));
        assert_eq!(runs[0].param("avg_sentiment"), &Pack::Float(0.5));
    }

    #[tokio::test]
    async fn test_upsert_user_sends_null_for_missing_optional_fields() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;
        let user = UserNode {
            username: None,
            avg_sentiment: None,
            ..user_node()
        };

        store_for(&server)
            .await
            .upsert_user(&user)
            .await
            .expect("upsert");

        let runs = server.runs();
        assert_eq!(runs[0].param("username"), &Pack::Null);
        assert_eq!(runs[0].param("avg_sentiment"), &Pack::Null);
    }

    #[tokio::test]
    async fn test_upsert_chat_merges_by_chat_id() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;
        let chat = ChatNode {
            chat_id: -1001,
            name: "Rustaceans".to_string(),
            chat_type: "group".to_string(),
            message_count: 500,
            participant_count: 42,
        };

        store_for(&server)
            .await
            .upsert_chat(&chat)
            .await
            .expect("upsert");

        let runs = server.runs();
        assert!(runs[0].query.contains("MERGE (c:Chat {chat_id: $chat_id})"));
        assert_eq!(runs[0].param("chat_id"), &Pack::Int(-1001));
        assert_eq!(runs[0].param("chat_type"), &Pack::Str("group".to_string()));
        assert_eq!(runs[0].param("message_count"), &Pack::Int(500));
        assert_eq!(runs[0].param("participant_count"), &Pack::Int(42));
    }

    #[tokio::test]
    async fn test_upsert_message_links_sender_chat_and_reply_target() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;
        let msg = message(Some(100));

        store_for(&server)
            .await
            .upsert_message(&msg)
            .await
            .expect("upsert");

        let runs = server.runs();
        assert_eq!(runs.len(), 4);
        let uuid = Pack::Str(msg.id.to_string());
        assert!(runs[0].query.contains("MERGE (m:Message {uuid: $uuid})"));
        assert_eq!(runs[0].param("uuid"), &uuid);
        assert_eq!(runs[0].param("telegram_id"), &Pack::Int(101));
        assert_eq!(
            runs[0].param("timestamp"),
            &Pack::Str("2025-01-02T03:04:05+00:00".to_string())
        );
        assert_eq!(
            runs[0].param("topics"),
            &Pack::List(vec![Pack::Str("rust".to_string())])
        );
        assert_eq!(runs[0].param("sentiment"), &Pack::Float(0.25));
        assert_eq!(runs[0].param("is_outgoing"), &Pack::Bool(true));
        assert!(runs[1].query.contains("MERGE (u)-[:SENT]->(m)"));
        assert_eq!(runs[1].param("sender_id"), &Pack::Int(7));
        assert!(runs[2].query.contains("MERGE (m)-[:IN_CHAT]->(c)"));
        assert_eq!(runs[2].param("chat_id"), &Pack::Int(-1001));
        assert!(runs[3].query.contains("MERGE (m)-[:REPLIES_TO]->(target)"));
        assert_eq!(runs[3].param("reply_to_id"), &Pack::Int(100));
        assert_eq!(runs[3].param("uuid"), &uuid);
    }

    #[tokio::test]
    async fn test_upsert_messages_counts_messages_without_reply_links() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;

        let count = store_for(&server)
            .await
            .upsert_messages(&[message(None), message(None)])
            .await
            .expect("upsert");

        assert_eq!(count, 2);
        let queries = server.queries();
        assert_eq!(queries.len(), 6);
        assert!(queries.iter().all(|q| !q.contains("REPLIES_TO")));
    }

    #[tokio::test]
    async fn test_create_relation_uses_relation_type_label() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;
        let relation = MessageRelation {
            from_id: "a".to_string(),
            to_id: "b".to_string(),
            relation_type: RelationType::SimilarTo,
            weight: 0.75,
            properties: serde_json::json!({ "score": 1 }),
        };

        store_for(&server)
            .await
            .create_relation(&relation)
            .await
            .expect("relation");

        let runs = server.runs();
        assert!(runs[0].query.contains("MERGE (a)-[r:SIMILAR_TO]->(b)"));
        assert_eq!(runs[0].param("from_id"), &Pack::Str("a".to_string()));
        assert_eq!(runs[0].param("to_id"), &Pack::Str("b".to_string()));
        assert_eq!(runs[0].param("weight"), &Pack::Float(0.75));
        assert_eq!(
            runs[0].param("properties"),
            &Pack::Str(r#"{"score":1}"#.to_string())
        );
    }

    #[tokio::test]
    async fn test_find_interacting_users_maps_user_nodes() {
        let server = FakeNeo4j::start(|_| {
            Reply::rows(
                &["other"],
                vec![
                    vec![node(
                        1,
                        "User",
                        vec![
                            ("user_id", Pack::Int(8)),
                            ("name", Pack::Str("Bob".to_string())),
                            ("username", Pack::Str("bob".to_string())),
                            ("message_count", Pack::Int(30)),
                            ("reactions_received", Pack::Int(4)),
                            ("avg_sentiment", Pack::Float(0.5)),
                        ],
                    )],
                    vec![node(2, "User", vec![])],
                    vec![Pack::Null],
                ],
            )
        })
        .await;

        let users = store_for(&server)
            .await
            .find_interacting_users(7, 5)
            .await
            .expect("users");

        let runs = server.runs();
        assert!(runs[0].query.contains("WHERE other.user_id <> $user_id"));
        assert_eq!(runs[0].param("user_id"), &Pack::Int(7));
        assert_eq!(runs[0].param("limit"), &Pack::Int(5));
        assert_eq!(users.len(), 2, "non-node rows are skipped");
        assert_eq!(users[0].user_id, 8);
        assert_eq!(users[0].name, "Bob");
        assert_eq!(users[0].username.as_deref(), Some("bob"));
        assert_eq!(users[0].message_count, 30);
        assert_eq!(users[0].reactions_received, 4);
        assert_eq!(users[0].avg_sentiment, Some(0.5));
        assert_eq!(users[1].user_id, 0);
        assert_eq!(users[1].name, "");
        assert_eq!(users[1].username, None);
        assert_eq!(users[1].avg_sentiment, None);
    }

    #[tokio::test]
    async fn test_find_conversation_thread_maps_messages() {
        let uuid = uuid::Uuid::new_v4();
        let full_message = node(
            1,
            "Message",
            vec![
                ("uuid", Pack::Str(uuid.to_string())),
                ("telegram_id", Pack::Int(101)),
                ("text", Pack::Str("Hello".to_string())),
                (
                    "timestamp",
                    Pack::Str("2025-01-02T03:04:05+00:00".to_string()),
                ),
                ("reply_to_id", Pack::Int(100)),
                ("reaction_count", Pack::Int(2)),
                ("reactions", Pack::List(vec![Pack::Str("🔥".to_string())])),
                ("is_outgoing", Pack::Bool(true)),
                ("topics", Pack::List(vec![Pack::Str("rust".to_string())])),
                ("sentiment", Pack::Float(0.25)),
            ],
        );
        let sender = node(
            2,
            "User",
            vec![
                ("user_id", Pack::Int(7)),
                ("name", Pack::Str("Alice".to_string())),
            ],
        );
        let chat = node(
            3,
            "Chat",
            vec![
                ("chat_id", Pack::Int(-1001)),
                ("name", Pack::Str("Rustaceans".to_string())),
            ],
        );
        let rows = vec![
            vec![full_message, sender.clone(), chat.clone()],
            vec![node(4, "Message", vec![]), sender.clone(), chat.clone()],
            vec![Pack::Null, sender, chat],
        ];
        let server =
            FakeNeo4j::start(move |_| Reply::rows(&["m", "sender", "chat"], rows.clone())).await;

        let messages = store_for(&server)
            .await
            .find_conversation_thread(&uuid.to_string(), 3)
            .await
            .expect("thread");

        let runs = server.runs();
        assert!(runs[0].query.contains("[:REPLIES_TO*0..$depth]"));
        assert_eq!(runs[0].param("depth"), &Pack::Int(3));
        assert_eq!(messages.len(), 2, "rows without a message node are skipped");
        let first = &messages[0];
        assert_eq!(first.id, uuid);
        assert_eq!(first.telegram_id, 101);
        assert_eq!(first.chat_id, -1001);
        assert_eq!(first.chat_name, "Rustaceans");
        assert_eq!(first.sender_id, 7);
        assert_eq!(first.sender_name, "Alice");
        assert_eq!(first.text, "Hello");
        assert_eq!(
            first.timestamp,
            chrono::Utc.with_ymd_and_hms(2025, 1, 2, 3, 4, 5).unwrap()
        );
        assert_eq!(first.reply_to_id, Some(100));
        assert_eq!(first.reaction_count, 2);
        assert_eq!(first.reactions, vec!["🔥".to_string()]);
        assert!(first.is_outgoing);
        assert_eq!(first.topics, vec!["rust".to_string()]);
        assert_eq!(first.sentiment, Some(0.25));
        let sparse = &messages[1];
        assert_ne!(sparse.id, uuid, "missing uuid gets a fresh one");
        assert_eq!(sparse.telegram_id, 0);
        assert!(sparse.text.is_empty());
        assert!(chrono::Utc::now() - sparse.timestamp < chrono::Duration::minutes(1));
        assert!(!sparse.is_outgoing);
        assert_eq!(sparse.sentiment, None);
    }

    #[tokio::test]
    async fn test_stats_reads_counts() {
        let server = FakeNeo4j::start(|_| {
            Reply::rows(
                &["users", "chats", "messages", "relations"],
                vec![vec![
                    Pack::Int(5),
                    Pack::Int(2),
                    Pack::Int(300),
                    Pack::Int(900),
                ]],
            )
        })
        .await;

        let stats = store_for(&server).await.stats().await.expect("stats");

        assert_eq!(stats.user_count, 5);
        assert_eq!(stats.chat_count, 2);
        assert_eq!(stats.message_count, 300);
        assert_eq!(stats.relation_count, 900);
    }

    #[tokio::test]
    async fn test_stats_without_rows_returns_zeroes() {
        let server = FakeNeo4j::start(|_| Reply::rows(&["users"], vec![])).await;

        let stats = store_for(&server).await.stats().await.expect("stats");

        assert_eq!(
            stats.user_count + stats.chat_count + stats.message_count + stats.relation_count,
            0
        );
    }

    #[tokio::test]
    async fn test_query_failure_is_propagated() {
        let server = FakeNeo4j::start(|_| Reply::failure("Invalid input 'MERGE'")).await;

        let err = store_for(&server)
            .await
            .upsert_user(&user_node())
            .await
            .expect_err("server failure must surface");

        assert!(err.to_string().contains("Invalid input 'MERGE'"));
    }
}

/// Minimal in-process Bolt 4.1 server: records RUN statements and replies with canned rows.
#[cfg(test)]
mod fake_bolt {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const HELLO: u8 = 0x01;
    const RUN: u8 = 0x10;
    const PULL: u8 = 0x3F;
    const SUCCESS: u8 = 0x70;
    const RECORD: u8 = 0x71;
    const FAILURE: u8 = 0x7F;
    const NODE: u8 = 0x4E;

    /// PackStream values used by the fake server.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Pack {
        Null,
        Bool(bool),
        Int(i64),
        Float(f64),
        Str(String),
        List(Vec<Pack>),
        Map(Vec<(String, Pack)>),
        Struct(u8, Vec<Pack>),
    }

    /// Node with a single label.
    pub fn node(id: i64, label: &str, properties: Vec<(&str, Pack)>) -> Pack {
        let properties = properties
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        Pack::Struct(
            NODE,
            vec![
                Pack::Int(id),
                Pack::List(vec![Pack::Str(label.to_string())]),
                Pack::Map(properties),
            ],
        )
    }

    /// Canned answer for one RUN statement.
    pub enum Reply {
        Rows(Vec<String>, Vec<Vec<Pack>>),
        Failure(String),
    }

    impl Reply {
        pub fn empty() -> Self {
            Self::Rows(Vec::new(), Vec::new())
        }

        pub fn rows(fields: &[&str], rows: Vec<Vec<Pack>>) -> Self {
            Self::Rows(fields.iter().map(|f| f.to_string()).collect(), rows)
        }

        pub fn failure(message: &str) -> Self {
            Self::Failure(message.to_string())
        }
    }

    /// A RUN statement received by the server.
    #[derive(Debug, Clone)]
    pub struct Run {
        pub query: String,
        params: Pack,
    }

    impl Run {
        pub fn param(&self, key: &str) -> &Pack {
            map_get(&self.params, key).expect("query parameter present")
        }
    }

    type Responder = Arc<dyn Fn(&str) -> Reply + Send + Sync>;

    #[derive(Default)]
    struct Log {
        runs: Vec<Run>,
        principals: Vec<Option<Pack>>,
    }

    pub struct FakeNeo4j {
        pub uri: String,
        log: Arc<Mutex<Log>>,
    }

    impl FakeNeo4j {
        pub async fn start(responder: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let uri = format!("bolt://{}", listener.local_addr().expect("addr"));
            let log = Arc::new(Mutex::new(Log::default()));
            let responder: Responder = Arc::new(responder);
            let server_log = log.clone();
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(serve(socket, responder.clone(), server_log.clone()));
                }
            });
            Self { uri, log }
        }

        pub fn runs(&self) -> Vec<Run> {
            self.log.lock().expect("log").runs.clone()
        }

        pub fn queries(&self) -> Vec<String> {
            self.runs().into_iter().map(|r| r.query).collect()
        }

        pub fn principals(&self) -> Vec<Option<Pack>> {
            self.log.lock().expect("log").principals.clone()
        }
    }

    /// Serve one client connection until it disconnects.
    async fn serve(
        mut socket: TcpStream,
        responder: Responder,
        log: Arc<Mutex<Log>>,
    ) -> Option<()> {
        let mut handshake = [0u8; 20];
        socket.read_exact(&mut handshake).await.ok()?;
        assert_eq!(handshake[..4], [0x60, 0x60, 0xB0, 0x17], "Bolt magic");
        socket.write_all(&[0, 0, 1, 4]).await.ok()?; // Bolt 4.1

        let mut pending_rows = Vec::new();
        while let Some(message) = read_message(&mut socket).await {
            let Pack::Struct(signature, fields) = decode(&message, &mut 0) else {
                panic!("client message is not a struct");
            };
            let replies = match signature {
                HELLO => {
                    let principal = map_get(&fields[0], "principal").cloned();
                    log.lock().expect("log").principals.push(principal);
                    vec![success(vec![])]
                }
                RUN => {
                    let Pack::Str(query) = &fields[0] else {
                        panic!("RUN without query");
                    };
                    log.lock().expect("log").runs.push(Run {
                        query: query.clone(),
                        params: fields[1].clone(),
                    });
                    match responder(query) {
                        Reply::Rows(columns, rows) => {
                            pending_rows = rows;
                            let columns = columns.into_iter().map(Pack::Str).collect();
                            vec![success(vec![("fields", Pack::List(columns))])]
                        }
                        Reply::Failure(message) => vec![Pack::Struct(
                            FAILURE,
                            vec![Pack::Map(vec![
                                (
                                    "code".to_string(),
                                    Pack::Str("Neo.ClientError.Statement.SyntaxError".to_string()),
                                ),
                                ("message".to_string(), Pack::Str(message)),
                            ])],
                        )],
                    }
                }
                PULL => {
                    let mut replies: Vec<Pack> = pending_rows
                        .drain(..)
                        .map(|row| Pack::Struct(RECORD, vec![Pack::List(row)]))
                        .collect();
                    replies.push(success(vec![("has_more", Pack::Bool(false))]));
                    replies
                }
                _ => vec![success(vec![])],
            };
            for reply in replies {
                write_message(&mut socket, &reply).await.ok()?;
            }
        }
        Some(())
    }

    fn success(metadata: Vec<(&str, Pack)>) -> Pack {
        let metadata = metadata
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        Pack::Struct(SUCCESS, vec![Pack::Map(metadata)])
    }

    fn map_get<'a>(map: &'a Pack, key: &str) -> Option<&'a Pack> {
        let Pack::Map(entries) = map else {
            panic!("expected a map, got {map:?}");
        };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    async fn read_message(socket: &mut TcpStream) -> Option<Vec<u8>> {
        let mut message = Vec::new();
        loop {
            let size = socket.read_u16().await.ok()? as usize;
            if size == 0 {
                return Some(message);
            }
            let start = message.len();
            message.resize(start + size, 0);
            socket.read_exact(&mut message[start..]).await.ok()?;
        }
    }

    async fn write_message(socket: &mut TcpStream, message: &Pack) -> std::io::Result<()> {
        let mut body = Vec::new();
        encode(message, &mut body);
        let mut framed = Vec::with_capacity(body.len() + 4);
        for chunk in body.chunks(u16::MAX as usize) {
            framed.extend((chunk.len() as u16).to_be_bytes());
            framed.extend(chunk);
        }
        framed.extend([0, 0]);
        socket.write_all(&framed).await
    }

    /// Encode with fixed-width forms (INT_64, 16-bit sizes): valid PackStream and branch-free.
    fn encode(value: &Pack, out: &mut Vec<u8>) {
        match value {
            Pack::Null => out.push(0xC0),
            Pack::Bool(b) => out.push(if *b { 0xC3 } else { 0xC2 }),
            Pack::Int(i) => {
                out.push(0xCB);
                out.extend(i.to_be_bytes());
            }
            Pack::Float(f) => {
                out.push(0xC1);
                out.extend(f.to_be_bytes());
            }
            Pack::Str(s) => {
                encode_size(0xD1, s.len(), out);
                out.extend(s.as_bytes());
            }
            Pack::List(items) => {
                encode_size(0xD5, items.len(), out);
                items.iter().for_each(|item| encode(item, out));
            }
            Pack::Map(entries) => {
                encode_size(0xD9, entries.len(), out);
                for (key, value) in entries {
                    encode(&Pack::Str(key.clone()), out);
                    encode(value, out);
                }
            }
            Pack::Struct(signature, fields) => {
                out.push(0xB0 | fields.len() as u8);
                out.push(*signature);
                fields.iter().for_each(|field| encode(field, out));
            }
        }
    }

    fn encode_size(marker: u8, len: usize, out: &mut Vec<u8>) {
        out.push(marker);
        out.extend(u16::try_from(len).expect("fits in 16 bits").to_be_bytes());
    }

    fn take<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> &'a [u8] {
        let bytes = &buf[*pos..*pos + len];
        *pos += len;
        bytes
    }

    fn read_len(buf: &[u8], pos: &mut usize, width: usize) -> usize {
        take(buf, pos, width)
            .iter()
            .fold(0, |acc, b| (acc << 8) | *b as usize)
    }

    fn decode(buf: &[u8], pos: &mut usize) -> Pack {
        let marker = take(buf, pos, 1)[0];
        match marker {
            0x00..=0x7F => Pack::Int(i64::from(marker)),
            0xF0..=0xFF => Pack::Int(i64::from(marker as i8)),
            0xC0 => Pack::Null,
            0xC2 => Pack::Bool(false),
            0xC3 => Pack::Bool(true),
            0xC1 => {
                let bytes: [u8; 8] = take(buf, pos, 8).try_into().expect("f64");
                Pack::Float(f64::from_be_bytes(bytes))
            }
            0xC8..=0xCB => {
                let width = 1 << (marker - 0xC8);
                let bytes = take(buf, pos, width);
                let unsigned = bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
                let shift = 64 - 8 * width as u32;
                Pack::Int(((unsigned << shift) as i64) >> shift)
            }
            0x80..=0x8F => decode_str(buf, pos, usize::from(marker & 0x0F)),
            0xD0..=0xD2 => {
                let len = read_len(buf, pos, 1 << (marker - 0xD0));
                decode_str(buf, pos, len)
            }
            0x90..=0x9F => decode_list(buf, pos, usize::from(marker & 0x0F)),
            0xD4..=0xD6 => {
                let len = read_len(buf, pos, 1 << (marker - 0xD4));
                decode_list(buf, pos, len)
            }
            0xA0..=0xAF => decode_map(buf, pos, usize::from(marker & 0x0F)),
            0xD8..=0xDA => {
                let len = read_len(buf, pos, 1 << (marker - 0xD8));
                decode_map(buf, pos, len)
            }
            0xB0..=0xBF => {
                let signature = take(buf, pos, 1)[0];
                let fields = (0..marker & 0x0F).map(|_| decode(buf, pos)).collect();
                Pack::Struct(signature, fields)
            }
            other => panic!("unsupported PackStream marker {other:#04x}"),
        }
    }

    fn decode_str(buf: &[u8], pos: &mut usize, len: usize) -> Pack {
        Pack::Str(String::from_utf8(take(buf, pos, len).to_vec()).expect("UTF-8 string"))
    }

    fn decode_list(buf: &[u8], pos: &mut usize, len: usize) -> Pack {
        Pack::List((0..len).map(|_| decode(buf, pos)).collect())
    }

    fn decode_map(buf: &[u8], pos: &mut usize, len: usize) -> Pack {
        let entries = (0..len)
            .map(|_| {
                let Pack::Str(key) = decode(buf, pos) else {
                    panic!("map key is not a string");
                };
                (key, decode(buf, pos))
            })
            .collect();
        Pack::Map(entries)
    }
}
