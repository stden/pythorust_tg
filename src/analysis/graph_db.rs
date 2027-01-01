//! Graph database integration with Neo4j

use anyhow::Result;
use neo4rs::{query, BoltType, Graph, Node};
use std::collections::HashMap;
use tracing::{debug, info};

use super::models::{AnalyzedMessage, ChatNode, MessageRelation, UserNode};

// The v2 labels keep old random-UUID records available for inspection.
const UPSERT_NODES: &str = r#"
UNWIND $rows AS row
MERGE (m:TgMessageV2 {uuid: row.uuid})
WITH row, m WHERE m.source_version IS NULL OR
    (row.source_version >= m.source_version AND (m.document_hash IS NULL OR row.document_hash <> m.document_hash))
MERGE (u:TgUserV2 {account_id: row.account_id, user_id: row.sender_id})
MERGE (c:TgChatV2 {account_id: row.account_id, chat_id: row.chat_id})
SET u.name = row.sender_name, c.name = row.chat_name,
    m.account_id = row.account_id, m.telegram_id = row.telegram_id,
    m.text = row.text, m.timestamp = row.timestamp, m.content_hash = row.content_hash,
    m.source_version = row.source_version, m.document_hash = row.document_hash, m.reply_uuid = row.reply_uuid,
    m.reply_to_id = row.reply_to_id, m.reply_chat_id = row.reply_chat_id,
    m.reactions = coalesce(row.reactions, m.reactions),
    m.reaction_count = coalesce(row.reaction_count, m.reaction_count),
    m.topics = row.topics, m.is_outgoing = row.is_outgoing, m.sentiment = row.sentiment
MERGE (u)-[:SENT]->(m)
MERGE (m)-[:IN_CHAT]->(c)
WITH row, m
OPTIONAL MATCH (m)-[old:REPLIES_TO]->(target:TgMessageV2)
WHERE row.reply_uuid IS NULL OR row.reply_uuid <> target.uuid
DELETE old
"#;

// The second MATCH targets the indexed pending reply key, so importing a parent
// tomorrow repairs older children too. No artificial parent node is needed.
const RESOLVE_REPLIES: &str = r#"
UNWIND $ids AS id
MATCH (m:TgMessageV2 {uuid:id})
OPTIONAL MATCH (target:TgMessageV2 {uuid:m.reply_uuid})
FOREACH (_ IN CASE WHEN target IS NULL THEN [] ELSE [1] END | MERGE (m)-[:REPLIES_TO]->(target))
WITH m
MATCH (child:TgMessageV2 {reply_uuid:m.uuid})
MERGE (child)-[:REPLIES_TO]->(m)
"#;

fn graph_row(m: &AnalyzedMessage) -> Result<HashMap<&'static str, BoltType>> {
    // Include metadata changes independently of the text fingerprint. The graph
    // has no dependency on the vector destination or its embedding backend.
    let mut document = m.clone();
    document.embedding = None;
    let fingerprint = super::models::content_hash(&serde_json::to_string(&document)?);
    let observed = m.reactions_observed || m.reaction_count > 0;
    Ok(HashMap::from([
        ("document_hash", fingerprint.into()),
        ("uuid", m.id.to_string().into()),
        ("account_id", m.account_id.into()),
        ("chat_id", m.chat_id.into()),
        ("chat_name", m.chat_name.clone().into()),
        ("sender_id", m.sender_id.into()),
        ("sender_name", m.sender_name.clone().into()),
        ("telegram_id", m.telegram_id.into()),
        ("text", m.text.clone().into()),
        ("timestamp", m.timestamp.to_rfc3339().into()),
        ("content_hash", super::models::content_hash(&m.text).into()),
        ("source_version", m.source_version.into()),
        ("reply_uuid", m.reply_uuid().map(|id| id.to_string()).into()),
        ("reply_to_id", m.reply_to_id.into()),
        ("reply_chat_id", m.reply_chat_id.into()),
        (
            "reaction_count",
            observed.then_some(i64::from(m.reaction_count)).into(),
        ),
        ("reactions", observed.then(|| m.reactions.clone()).into()),
        ("topics", m.topics.clone().into()),
        ("is_outgoing", m.is_outgoing.into()),
        ("sentiment", m.sentiment.into()),
    ]))
}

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
            "CREATE CONSTRAINT tg_v2_user_id IF NOT EXISTS FOR (u:TgUserV2) REQUIRE (u.account_id, u.user_id) IS UNIQUE",
            "CREATE CONSTRAINT tg_v2_chat_id IF NOT EXISTS FOR (c:TgChatV2) REQUIRE (c.account_id, c.chat_id) IS UNIQUE",
            "CREATE CONSTRAINT tg_v2_message_id IF NOT EXISTS FOR (m:TgMessageV2) REQUIRE m.uuid IS UNIQUE",
        ];

        for constraint in constraints {
            self.graph.run(query(constraint)).await?;
        }

        // Create indexes for common queries
        let indexes = [
            "CREATE INDEX tg_v2_user_name IF NOT EXISTS FOR (u:TgUserV2) ON (u.name)",
            "CREATE INDEX tg_v2_chat_name IF NOT EXISTS FOR (c:TgChatV2) ON (c.name)",
            "CREATE INDEX tg_v2_message_timestamp IF NOT EXISTS FOR (m:TgMessageV2) ON (m.timestamp)",
            "CREATE INDEX tg_v2_pending_reply IF NOT EXISTS FOR (m:TgMessageV2) ON (m.reply_uuid)",
            "CREATE INDEX tg_v2_message_telegram_id IF NOT EXISTS FOR (m:TgMessageV2) ON (m.telegram_id)",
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
            "MERGE (u:TgUserV2 {account_id: 0, user_id: $user_id})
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
            "MERGE (c:TgChatV2 {account_id: 0, chat_id: $chat_id})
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

    pub async fn upsert_message(&self, msg: &AnalyzedMessage) -> Result<()> {
        self.upsert_messages(std::slice::from_ref(msg)).await?;
        Ok(())
    }

    /// The caller checkpoints complete batches only. Never publish a partial set of
    /// nodes without updating both existing and previously unresolved reply links.
    pub async fn upsert_messages(&self, messages: &[AnalyzedMessage]) -> Result<usize> {
        for batch in messages.chunks(100) {
            let rows: Vec<_> = batch.iter().map(graph_row).collect::<Result<_>>()?;
            let ids: Vec<_> = batch.iter().map(|m| m.id.to_string()).collect();
            let mut tx = self.graph.start_txn().await?;
            tx.run(query(UPSERT_NODES).param("rows", rows)).await?;
            tx.run(query(RESOLVE_REPLIES).param("ids", ids)).await?;
            tx.commit().await?;
        }
        Ok(messages.len())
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
            "MATCH (u:TgUserV2 {user_id: $user_id})-[:SENT]->(m:TgMessageV2)-[:IN_CHAT]->(c:TgChatV2)
             MATCH (other:TgUserV2)-[:SENT]->(om:TgMessageV2)-[:IN_CHAT]->(c)
             WHERE other.user_id <> $user_id
             WITH other, count(DISTINCT om) as interactions
             ORDER BY interactions DESC
             LIMIT $limit
             RETURN other, interactions",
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
                    message_count: row
                        .get::<i64>("interactions")
                        .or_else(|_| node.get("message_count"))
                        .unwrap_or(0) as u32,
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
        // Cypher only accepts a literal bound here. `depth` is a usize.
        anyhow::ensure!(depth <= 32, "reply traversal depth exceeds 32");
        let q = query(&format!(
            "MATCH path = (start:TgMessageV2 {{uuid: $uuid}})-[:REPLIES_TO*0..{depth}]-(related)
             UNWIND nodes(path) as m
             WITH DISTINCT m
             MATCH (sender:TgUserV2)-[:SENT]->(m)
             MATCH (m)-[:IN_CHAT]->(chat:TgChatV2)
             RETURN m, sender, chat
             ORDER BY m.timestamp, m.uuid"
        ))
        .param("uuid", message_uuid);

        let mut result = self.graph.execute(q).await?;
        let mut messages = Vec::new();

        while let Some(row) = result.next().await? {
            if let (Ok(m), Ok(sender), Ok(chat)) = (
                row.get::<Node>("m"),
                row.get::<Node>("sender"),
                row.get::<Node>("chat"),
            ) {
                let Some(id) = m
                    .get::<String>("uuid")
                    .ok()
                    .and_then(|s| uuid::Uuid::parse_str(&s).ok())
                else {
                    continue;
                };
                let msg = AnalyzedMessage {
                    id,
                    account_id: m.get("account_id").unwrap_or_default(),
                    source_version: m.get("source_version").unwrap_or_default(),
                    reply_chat_id: m.get("reply_chat_id").ok(),
                    reactions_observed: m.get::<i64>("reaction_count").is_ok(),
                    telegram_id: m.get("telegram_id").unwrap_or(0),
                    chat_id: chat.get("chat_id").unwrap_or(0),
                    chat_name: chat.get("name").unwrap_or_default(),
                    sender_id: sender.get("user_id").unwrap_or(0),
                    sender_name: sender.get("name").unwrap_or_default(),
                    text: m.get("text").unwrap_or_default(),
                    timestamp: chrono::DateTime::parse_from_rfc3339(
                        &m.get::<String>("timestamp")?,
                    )?
                    .with_timezone(&chrono::Utc),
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
            "MATCH (u:TgUserV2) WITH count(u) as users
             MATCH (c:TgChatV2) WITH users, count(c) as chats
             MATCH (m:TgMessageV2) WITH users, chats, count(m) as messages
             MATCH ()-[r]->(v) WHERE v:TgMessageV2 OR v:TgChatV2 WITH users, chats, messages, count(r) as relations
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
        assert_eq!(queries.len(), 8);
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
        assert!(runs[0]
            .query
            .contains("MERGE (u:TgUserV2 {account_id: 0, user_id: $user_id})"));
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
        assert!(runs[0]
            .query
            .contains("MERGE (c:TgChatV2 {account_id: 0, chat_id: $chat_id})"));
        assert_eq!(runs[0].param("chat_id"), &Pack::Int(-1001));
        assert_eq!(runs[0].param("chat_type"), &Pack::Str("group".to_string()));
        assert_eq!(runs[0].param("message_count"), &Pack::Int(500));
        assert_eq!(runs[0].param("participant_count"), &Pack::Int(42));
    }

    #[tokio::test]
    #[ignore = "requires a disposable TEST_INDEX_NEO4J_URI"]
    async fn test_neo4j_reverse_import_and_idempotent_edits() -> Result<()> {
        let uri = std::env::var("TEST_INDEX_NEO4J_URI")?;
        let password =
            std::env::var("TEST_INDEX_NEO4J_PASSWORD").unwrap_or_else(|_| "disposable".to_owned());
        let store = GraphStore::new(&uri, "neo4j", &password).await?;
        store.init_schema().await?;
        store.init_schema().await?;
        let base = store.stats().await?;
        let account = chrono::Utc::now().timestamp_micros();
        let mut child = message(Some(100)).for_account(account);
        store.upsert_message(&child).await?;
        let id = child.id.to_string();
        assert_eq!(store.find_conversation_thread(&id, 2).await?.len(), 1);
        let mut parent = message(None);
        parent.telegram_id = 100;
        let parent = parent.for_account(account);
        let rows = [parent.clone(), child.clone()];
        for _ in 0..2 {
            store.upsert_messages(&rows).await?;
            let stats = store.stats().await?;
            assert_eq!(stats.message_count, base.message_count + 2);
            assert_eq!(stats.relation_count, base.relation_count + 5);
            let thread = store.find_conversation_thread(&id, 2).await?;
            assert_eq!(thread.len(), 2);
            assert!(thread
                .iter()
                .any(|m| m.id == parent.id && m.account_id == account));
        }
        child.text = "Modified once".into();
        child.source_version += 1;
        child.reply_to_id = None;
        store.upsert_message(&child).await?;
        store.upsert_messages(&rows).await?; // older source cannot restore a stale edge
        let single = store.find_conversation_thread(&id, 2).await?;
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].text, child.text);
        assert_eq!(store.stats().await?.message_count, base.message_count + 2);
        store.graph.run(query("MATCH (n {account_id:$id}) WHERE n:TgMessageV2 OR n:TgUserV2 OR n:TgChatV2 DETACH DELETE n").param("id",account)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_upsert_message_links_sender_chat_and_reply_target() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;
        let msg = message(Some(100)).for_account(9);
        let store = store_for(&server).await;
        store.upsert_message(&msg).await.expect("child first");
        let mut parent = message(None);
        parent.telegram_id = 100;
        let parent = parent.for_account(9);
        store.upsert_message(&parent).await.expect("parent later");
        let runs = server.runs();
        assert_eq!(runs.len(), 4);
        let Pack::List(rows) = runs[0].param("rows") else {
            panic!("expected rows")
        };
        let Pack::Map(fields) = &rows[0] else {
            panic!("expected map")
        };
        let field = |key: &str| &fields.iter().find(|(k, _)| k == key).unwrap().1;
        assert_eq!(field("uuid"), &Pack::Str(msg.id.to_string()));
        assert_eq!(field("account_id"), &Pack::Int(9));
        assert_eq!(field("reply_uuid"), &Pack::Str(parent.id.to_string()));
        assert_eq!(field("telegram_id"), &Pack::Int(101));
        assert_eq!(field("sender_id"), &Pack::Int(7));
        assert_eq!(field("chat_id"), &Pack::Int(-1001));
        assert_eq!(
            field("timestamp"),
            &Pack::Str("2025-01-02T03:04:05+00:00".into())
        );
        assert_eq!(field("topics"), &Pack::List(vec![Pack::Str("rust".into())]));
        assert_eq!(field("is_outgoing"), &Pack::Bool(true));
        assert_eq!(field("sentiment"), &Pack::Float(0.25));
        assert!(runs[0].query.contains("MERGE (u)-[:SENT]->(m)"));
        assert!(runs[0].query.contains("MERGE (m)-[:IN_CHAT]->(c)"));
        assert!(runs[1].query.contains("MERGE (m)-[:REPLIES_TO]->(target)"));
        assert_eq!(
            runs[3].param("ids"),
            &Pack::List(vec![Pack::Str(parent.id.to_string())])
        );
        assert!(runs[3].query.contains("MERGE (child)-[:REPLIES_TO]->(m)"));
    }

    #[tokio::test]
    async fn test_upsert_messages_bounds_transactions_and_propagates_link_failure() {
        let server = FakeNeo4j::start(|_| Reply::empty()).await;
        let store = store_for(&server).await;
        let messages = vec![message(None); 101];
        assert_eq!(store.upsert_messages(&messages).await.unwrap(), 101);
        let runs = server.runs();
        assert_eq!(runs.len(), 4);
        assert!(matches!(runs[0].param("rows"),Pack::List(rows) if rows.len()==100));
        assert!(matches!(runs[2].param("rows"),Pack::List(rows) if rows.len()==1));
        let broken = FakeNeo4j::start(|q| {
            if q.contains("UNWIND $ids") {
                Reply::failure("reply graph unavailable")
            } else {
                Reply::empty()
            }
        })
        .await;
        let err = store_for(&broken)
            .await
            .upsert_message(&message(Some(8)))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reply graph unavailable"));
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
        assert!(runs[0].query.contains("[:REPLIES_TO*0..3]"));
        assert_eq!(
            messages.len(),
            1,
            "rows without a message identity are skipped"
        );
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
