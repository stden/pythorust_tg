//! Graph database integration with Neo4j

use anyhow::Result;
use neo4rs::{query, Graph, Node, Row};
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
        let uri =
            std::env::var("NEO4J_URI").unwrap_or_else(|_| "bolt://localhost:7687".to_string());
        let user = std::env::var("NEO4J_USER").unwrap_or_else(|_| "neo4j".to_string());
        let password = std::env::var("NEO4J_PASSWORD")
            .map_err(|_| anyhow::anyhow!("NEO4J_PASSWORD not set"))?;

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
            users.extend(interacting_user(&row));
        }

        Ok(users)
    }

    /// Find messages in a conversation thread (replies chain)
    pub async fn find_conversation_thread(
        &self,
        message_uuid: &str,
        depth: usize,
    ) -> Result<Vec<AnalyzedMessage>> {
        // Cypher requires a literal path length. Only interpolate the numeric bound.
        let cypher = format!(
            "MATCH path = (start:Message {{uuid: $uuid}})-[:REPLIES_TO*0..{depth}]-(related)
             UNWIND nodes(path) as m
             WITH DISTINCT m
             MATCH (sender:User)-[:SENT]->(m)
             MATCH (m)-[:IN_CHAT]->(chat:Chat)
             RETURN m, sender, chat
             ORDER BY m.timestamp",
        );
        let q = query(&cypher).param("uuid", message_uuid);

        let mut result = self.graph.execute(q).await?;
        let mut messages = Vec::new();

        while let Some(row) = result.next().await? {
            messages.extend(thread_message(&row));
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

        Ok(GraphStats::from_counts(result.next().await?))
    }
}

// Rows with missing nodes cannot identify a contact or thread participant.
fn interacting_user(row: &Row) -> Option<UserNode> {
    let node = row.get::<Node>("other").ok()?;
    Some(UserNode {
        user_id: node.get("user_id").unwrap_or(0),
        name: node.get("name").unwrap_or_default(),
        username: node.get("username").ok(),
        message_count: node.get::<i64>("message_count").unwrap_or(0) as u32,
        reactions_received: node.get::<i64>("reactions_received").unwrap_or(0) as u32,
        avg_sentiment: node.get("avg_sentiment").ok(),
        active_chats: Vec::new(),
    })
}

fn thread_message(row: &Row) -> Option<AnalyzedMessage> {
    let m = row.get::<Node>("m").ok()?;
    let sender = row.get::<Node>("sender").ok()?;
    let chat = row.get::<Node>("chat").ok()?;
    Some(AnalyzedMessage {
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
    })
}

/// Graph statistics
#[derive(Debug, Default)]
pub struct GraphStats {
    pub user_count: u64,
    pub chat_count: u64,
    pub message_count: u64,
    pub relation_count: u64,
}

impl GraphStats {
    fn from_counts(row: Option<Row>) -> Self {
        let Some(row) = row else {
            return Self::default();
        };
        Self {
            user_count: row.get::<i64>("users").unwrap_or(0) as u64,
            chat_count: row.get::<i64>("chats").unwrap_or(0) as u64,
            message_count: row.get::<i64>("messages").unwrap_or(0) as u64,
            relation_count: row.get::<i64>("relations").unwrap_or(0) as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_incomplete_graph_rows_do_not_create_contacts_or_messages() {
        let row = Row::new(neo4rs::BoltList::new(), neo4rs::BoltList::new());
        assert!(interacting_user(&row).is_none());
        assert!(thread_message(&row).is_none());
    }

    #[test]
    fn test_graph_stats_default() {
        let stats = GraphStats::from_counts(None);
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
    async fn test_graph_store_from_env_requires_password() {
        if !crate::test_support::isolated(&[
            ("NEO4J_URI", None),
            ("NEO4J_USER", None),
            ("NEO4J_PASSWORD", None),
        ]) {
            return;
        }
        let result = GraphStore::from_env().await;
        assert!(matches!(result, Err(error) if error.to_string().contains("NEO4J_PASSWORD")));
    }

    #[tokio::test]
    async fn test_neo4j_message_threads_contacts_and_stats() -> Result<()> {
        use chrono::{Duration, TimeZone, Utc};

        let Ok(uri) = std::env::var("TEST_NEO4J_URI") else {
            eprintln!("Set TEST_NEO4J_URI to a disposable local Neo4j instance to run this test");
            return Ok(());
        };
        crate::analysis::local_endpoint(&uri, "bolt")?;
        if !crate::test_support::isolated(&[
            ("NEO4J_URI", Some(&uri)),
            ("NEO4J_USER", Some("neo4j")),
            ("NEO4J_PASSWORD", Some("test")),
        ]) {
            return Ok(());
        }

        let graph = GraphStore::from_env().await?;
        graph.init_schema().await?;
        // Never overwrite the fixed user and chat IDs from the Telegram fixture.
        let mut existing = graph
            .graph
            .execute(query(
                "MATCH (n) WHERE (n:Chat AND n.chat_id = -22) OR (n:User AND n.user_id = 11)
             RETURN n LIMIT 1",
            ))
            .await?;
        assert!(
            existing.next().await?.is_none(),
            "Index fixture IDs already exist"
        );
        let sender = rand::random_range(1_000_000_000_i64..i64::MAX);
        let chat = ChatNode {
            chat_id: -sender,
            name: "Project".into(),
            chat_type: "group".into(),
            message_count: 2,
            participant_count: 2,
        };
        let contact = UserNode {
            user_id: sender + 1,
            name: "Taylor".into(),
            username: Some("taylor".into()),
            message_count: 1,
            reactions_received: 2,
            avg_sentiment: Some(0.5),
            active_chats: vec![chat.chat_id],
        };
        let start = Utc.with_ymd_and_hms(2024, 8, 1, 10, 0, 0).unwrap();
        let question = AnalyzedMessage::new(
            1,
            chat.chat_id,
            chat.name.clone(),
            sender,
            "Sam".into(),
            "Ready?".into(),
            start,
        );
        let mut reply = AnalyzedMessage::new(
            2,
            chat.chat_id,
            chat.name.clone(),
            contact.user_id,
            contact.name.clone(),
            "Yes".into(),
            start + Duration::seconds(30),
        );
        reply.reply_to_id = Some(1);
        reply.topics = vec!["planning".into()];
        reply.reactions = vec!["👍".into()];
        reply.reaction_count = 2;
        reply.sentiment = Some(0.5);
        let messages = [question, reply];
        let cleanup = query(
            "MATCH (n) WHERE (n:Message AND n.uuid IN $ids)
             OR (n:Message)-[:IN_CHAT]->(:Chat {chat_id: -22})
             OR (n:User AND n.user_id IN $users)
             OR (n:Chat AND n.chat_id IN [$chat, -22]) DETACH DELETE n",
        )
        .param(
            "ids",
            messages.each_ref().map(|m| m.id.to_string()).to_vec(),
        )
        .param("users", vec![sender, contact.user_id, 11])
        .param("chat", chat.chat_id);
        crate::analysis::with_cleanup(
            check_threads(&graph, chat, contact, messages),
            graph.graph.run(cleanup),
        )
        .await
    }

    async fn check_threads(
        graph: &GraphStore,
        chat: ChatNode,
        contact: UserNode,
        messages: [AnalyzedMessage; 2],
    ) -> Result<()> {
        use crate::analysis::models::RelationType;
        use crate::commands::index::{tests::index_sample, IndexConfig};
        use crate::commands::search::{find_contacts, find_conversation};

        let before = graph.stats().await?;
        graph.upsert_chat(&chat).await?;
        graph.upsert_user(&contact).await?;
        assert_eq!(graph.upsert_messages(&messages).await?, 2);
        graph.upsert_message(&messages[1]).await?;
        let ids = messages.each_ref().map(|message| message.id.to_string());
        let logs = crate::test_support::capture_logs();
        graph
            .create_relation(&MessageRelation {
                from_id: ids[0].clone(),
                to_id: ids[1].clone(),
                relation_type: RelationType::SimilarTo,
                weight: 0.75,
                properties: serde_json::json!({"topic": "planning"}),
            })
            .await?;
        assert!(logs.text().contains(&format!(
            "Created relation: {} -[SIMILAR_TO]-> {}",
            ids[0], ids[1]
        )));

        let stats = graph.stats().await?;
        assert_eq!(stats.user_count, before.user_count + 2);
        assert_eq!(stats.chat_count, before.chat_count + 1);
        assert_eq!(stats.message_count, before.message_count + 2);
        assert_eq!(stats.relation_count, before.relation_count + 6);
        let contacts = find_contacts(messages[0].sender_id, 1).await?;
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].user_id, contact.user_id);
        assert_eq!(contacts[0].name, contact.name);
        assert_eq!(contacts[0].message_count, 1);

        let thread = find_conversation(&ids[1], 1).await?;
        assert_eq!(thread.len(), 2);
        for (actual, expected) in thread.iter().zip(&messages) {
            assert_eq!(actual.id, expected.id);
            assert_eq!(actual.timestamp, expected.timestamp);
            assert_eq!(actual.sender_id, expected.sender_id);
            assert_eq!(actual.chat_id, expected.chat_id);
            assert_eq!(actual.text, expected.text);
            assert_eq!(actual.topics, expected.topics);
            assert_eq!(actual.reactions, expected.reactions);
            assert_eq!(actual.sentiment, expected.sentiment);
        }
        let single = find_conversation(&ids[1], 0).await?;
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].id, messages[1].id);

        // A partially populated message should still be retrievable.
        graph
            .graph
            .run(
                query("MATCH (m:Message {uuid: $id}) REMOVE m.timestamp")
                    .param("id", ids[0].clone()),
            )
            .await?;
        let partial = find_conversation(&ids[0], 0).await?;
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].id, messages[0].id);
        assert_eq!(partial[0].text, messages[0].text);

        let result = index_sample(&IndexConfig {
            use_vector_db: false,
            generate_embeddings: false,
            ..Default::default()
        })
        .await?;
        assert_eq!(result.graph_db_indexed, 2);
        let mut summary = graph.graph.execute(query(
            "MATCH (u:User {user_id: 11})-[:SENT]->(m:Message)-[:IN_CHAT]->(c:Chat {chat_id: -22})
             RETURN u.message_count AS sent, c.participant_count AS participants, count(m) AS stored"
        )).await?;
        let row = summary.next().await?.expect("indexed group");
        assert_eq!(row.get::<i64>("sent")?, 2);
        assert_eq!(row.get::<i64>("participants")?, 1);
        assert_eq!(row.get::<i64>("stored")?, 2);
        Ok(())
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
}
