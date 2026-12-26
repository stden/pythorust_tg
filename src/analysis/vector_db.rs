//! Vector database integration with Qdrant

use super::embeddings::{DEFAULT_MODEL, PREPROCESSING};
use anyhow::{ensure, Result};
use qdrant_client::qdrant::{
    vector_output, vectors_config, Condition, CreateCollectionBuilder, Distance, FieldCondition,
    Filter, GetPointsBuilder, Match, PointId, PointStruct, RetrievedPoint, ScoredPoint,
    SearchPointsBuilder, UpdateResult, UpdateStatus, UpsertPointsBuilder, Value as QdrantValue,
    VectorParamsBuilder,
};
use qdrant_client::Qdrant;
use std::collections::HashMap;
use tracing::{debug, info};
use uuid::Uuid;

use super::models::{AnalyzedMessage, SearchResult};

const COLLECTION_NAME: &str = "telegram_messages_v2";

/// Vector store backed by Qdrant
pub struct VectorStore {
    client: Qdrant,
    dimension: usize,
}

impl VectorStore {
    /// Connect to Qdrant server
    pub async fn new(url: &str) -> Result<Self> {
        let client = Qdrant::from_url(url)
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(30))
            .build()?;

        Ok(Self {
            client,
            dimension: 1536, // text-embedding-3-small dimension
        })
    }

    /// Connect with custom dimension
    pub async fn with_dimension(url: &str, dimension: usize) -> Result<Self> {
        let mut store = Self::new(url).await?;
        store.dimension = dimension;
        Ok(store)
    }

    /// Initialize the collection if it doesn't exist
    pub async fn init_collection(&self) -> Result<()> {
        let collections = self.client.list_collections().await?;

        let exists = collections
            .collections
            .iter()
            .any(|c| c.name == COLLECTION_NAME);

        if !exists {
            info!("Creating collection '{}'", COLLECTION_NAME);

            self.client
                .create_collection(
                    CreateCollectionBuilder::new(COLLECTION_NAME).vectors_config(
                        VectorParamsBuilder::new(self.dimension as u64, Distance::Cosine),
                    ),
                )
                .await?;

            info!("Collection created successfully");
        } else {
            let info = self.client.collection_info(COLLECTION_NAME).await?.result;
            let config = info
                .and_then(|i| i.config)
                .and_then(|c| c.params)
                .and_then(|p| p.vectors_config)
                .and_then(|v| v.config);
            ensure!(matches!(config,Some(vectors_config::Config::Params(p)) if p.size==self.dimension as u64 && p.distance()==Distance::Cosine),
                "incompatible Qdrant collection {COLLECTION_NAME}, expected {} dimensions and cosine distance",self.dimension);
        }

        Ok(())
    }

    /// Fetch by deterministic id. A confirmed point is its own durable checkpoint.
    /// On metadata-only changes, keep the already paid-for vector.
    pub(crate) async fn changes(
        &self,
        messages: &[AnalyzedMessage],
    ) -> Result<Vec<AnalyzedMessage>> {
        let ids: Vec<PointId> = messages.iter().map(|m| m.id.to_string().into()).collect();
        let response = self
            .client
            .get_points(
                GetPointsBuilder::new(COLLECTION_NAME, ids)
                    .with_payload(true)
                    .with_vectors(true),
            )
            .await?;
        let mut existing: HashMap<_, _> = response
            .result
            .into_iter()
            .filter_map(|mut p| Some((p.id.take()?, p)))
            .collect();
        let mut changed = Vec::new();
        for message in messages {
            let id = PointId::from(message.id.to_string());
            let Some(point) = existing.remove(&id) else {
                changed.push(message.clone());
                continue;
            };
            if let Some(update) = prepare_update(message, point, self.dimension)? {
                changed.push(update);
            }
        }
        Ok(changed)
    }

    /// Upsert messages into the vector store
    pub async fn upsert_messages(&self, messages: &[AnalyzedMessage]) -> Result<usize> {
        let points: Vec<PointStruct> = messages.iter().filter_map(message_point).collect();

        if points.is_empty() {
            return Ok(0);
        }

        let count = points.len();
        debug!("Upserting {} points to Qdrant", count);

        ensure!(
            messages
                .iter()
                .filter_map(|m| m.embedding.as_ref())
                .all(|v| v.len() == self.dimension && v.iter().all(|n| n.is_finite())),
            "invalid Qdrant embedding dimension or value"
        );
        let response = self
            .client
            .upsert_points(UpsertPointsBuilder::new(COLLECTION_NAME, points).wait(true))
            .await?;
        require_completed(response.result)?;

        info!("Successfully upserted {} messages", count);
        Ok(count)
    }

    /// Search for similar messages
    pub async fn search(
        &self,
        query_embedding: Vec<f32>,
        limit: u64,
        filter: Option<SearchFilter>,
    ) -> Result<Vec<SearchResult>> {
        let _timer = super::metrics::LATENCY
            .with_label_values(&["qdrant_query"])
            .start_timer();
        ensure!(
            query_embedding.len() == self.dimension
                && query_embedding.iter().all(|n| n.is_finite()),
            "invalid query vector or incompatible dimension"
        );
        let mut criteria = filter.unwrap_or_default().into_qdrant_filter();
        criteria.must.extend([
            Condition::matches("provider", "openai".to_owned()),
            Condition::matches("model", DEFAULT_MODEL.to_owned()),
            Condition::matches("preprocessing", PREPROCESSING.to_owned()),
            Condition::matches("dimension", self.dimension as i64),
        ]);
        let search_builder = SearchPointsBuilder::new(COLLECTION_NAME, query_embedding, limit)
            .with_payload(true)
            .filter(criteria);

        let results = self.client.search_points(search_builder).await?;

        let search_results: Vec<SearchResult> = results
            .result
            .into_iter()
            .filter_map(search_result)
            .collect();

        Ok(search_results)
    }

    /// Legacy unscoped messages use account zero. Never delete another account's data.
    pub async fn delete_by_chat(&self, chat_id: i64) -> Result<()> {
        self.delete_for_account(0, chat_id).await
    }

    pub async fn delete_for_account(&self, account_id: i64, chat_id: i64) -> Result<()> {
        use qdrant_client::qdrant::DeletePointsBuilder;

        let mut filter = SearchFilter::new().chat(chat_id).into_qdrant_filter();
        filter
            .must
            .push(Condition::matches("account_id", account_id));

        let delete_request = DeletePointsBuilder::new(COLLECTION_NAME).points(filter);

        require_completed(
            self.client
                .delete_points(delete_request.wait(true))
                .await?
                .result,
        )?;

        info!("Deleted messages for chat {}", chat_id);
        Ok(())
    }

    /// Get collection statistics
    pub async fn stats(&self) -> Result<CollectionStats> {
        let info = self.client.collection_info(COLLECTION_NAME).await?;

        Ok(CollectionStats {
            points_count: info
                .result
                .map(|r| r.points_count.unwrap_or(0))
                .unwrap_or(0),
            dimension: self.dimension,
        })
    }
}

fn prepare_update(
    input: &AnalyzedMessage,
    point: RetrievedPoint,
    dimension: usize,
) -> Result<Option<AnalyzedMessage>> {
    let stored = point.payload;
    if stored
        .get("source_version")
        .and_then(QdrantValue::as_integer)
        .is_some_and(|version| version > input.source_version)
    {
        return Ok(None);
    }
    let mut update = input.clone();
    if !input.reactions_observed && input.reaction_count == 0 {
        if let Some(count) = stored
            .get("reaction_count")
            .and_then(QdrantValue::as_integer)
        {
            update.reaction_count = u32::try_from(count)?;
            update.reactions_observed = true;
            if let Some(reactions) = stored.get("reactions").and_then(QdrantValue::as_list) {
                update.reactions = reactions
                    .iter()
                    .filter_map(|v| v.as_str().cloned())
                    .collect();
            }
        }
    }
    let expected = message_payload(&update, dimension);
    if [
        "content_hash",
        "provider",
        "model",
        "dimension",
        "preprocessing",
    ]
    .iter()
    .all(|&key| stored.get(key) == expected.get(key))
    {
        if let Some(vector_output::Vector::Dense(v)) = point.vectors.and_then(|v| v.get_vector()) {
            ensure!(v.data.len() == dimension, "invalid stored vector length");
            if stored == expected {
                return Ok(None);
            }
            update.embedding = Some(v.data);
        }
    }
    Ok(Some(update))
}

fn message_payload(msg: &AnalyzedMessage, dimension: usize) -> HashMap<String, QdrantValue> {
    let mut payload: HashMap<String, QdrantValue> = HashMap::new();
    payload.insert("account_id".into(), msg.account_id.into());
    payload.insert("source_version".into(), msg.source_version.into());
    payload.insert(
        "content_hash".into(),
        super::models::content_hash(&msg.text).into(),
    );
    payload.insert("provider".into(), "openai".into());
    payload.insert("model".into(), DEFAULT_MODEL.into());
    payload.insert("dimension".into(), (dimension as i64).into());
    payload.insert("preprocessing".into(), PREPROCESSING.into());
    payload.insert("telegram_id".into(), (msg.telegram_id as i64).into());
    payload.insert("chat_id".into(), msg.chat_id.into());
    payload.insert("chat_name".into(), msg.chat_name.clone().into());
    payload.insert("sender_id".into(), msg.sender_id.into());
    payload.insert("sender_name".into(), msg.sender_name.clone().into());
    payload.insert("text".into(), msg.text.clone().into());
    payload.insert("timestamp".into(), msg.timestamp.to_rfc3339().into());
    if msg.reactions_observed || msg.reaction_count > 0 {
        payload.insert("reaction_count".into(), (msg.reaction_count as i64).into());
        payload.insert("reactions".into(), msg.reactions.clone().into());
    }
    if let Some(id) = msg.reply_to_id {
        payload.insert("reply_to_id".into(), i64::from(id).into());
    }
    if let Some(id) = msg.reply_chat_id {
        payload.insert("reply_chat_id".into(), id.into());
    }
    if let Some(score) = msg.sentiment {
        payload.insert("sentiment".into(), score.into());
    }
    payload.insert("topics".into(), msg.topics.clone().into());
    payload.insert("is_outgoing".into(), msg.is_outgoing.into());
    payload
}

/// Build a Qdrant point for a message that has a non-empty embedding.
fn message_point(msg: &AnalyzedMessage) -> Option<PointStruct> {
    let embedding = msg.embedding.as_ref().filter(|v| !v.is_empty())?;
    Some(PointStruct::new(
        msg.id.to_string(),
        embedding.clone(),
        message_payload(msg, embedding.len()),
    ))
}

fn require_completed(result: Option<UpdateResult>) -> Result<()> {
    ensure!(
        result.is_some_and(|r| r.status() == UpdateStatus::Completed),
        "Qdrant write was not confirmed complete"
    );
    Ok(())
}

/// Parse a search hit back into a message; hits missing required payload fields are dropped.
fn search_result(point: ScoredPoint) -> Option<SearchResult> {
    let payload = point.payload;
    let score = point.score;

    // Parse payload back to AnalyzedMessage
    let msg = AnalyzedMessage {
        id: point.id.and_then(|id| {
            if let qdrant_client::qdrant::point_id::PointIdOptions::Uuid(uuid_str) =
                id.point_id_options?
            {
                Uuid::parse_str(&uuid_str).ok()
            } else {
                None
            }
        })?,
        account_id: payload
            .get("account_id")
            .and_then(|v| v.as_integer())
            .unwrap_or_default(),
        source_version: payload
            .get("source_version")
            .and_then(|v| v.as_integer())
            .unwrap_or_default(),
        reply_chat_id: payload.get("reply_chat_id").and_then(|v| v.as_integer()),
        reactions_observed: payload.contains_key("reaction_count"),
        telegram_id: payload.get("telegram_id")?.as_integer()? as i32,
        chat_id: payload.get("chat_id")?.as_integer()?,
        chat_name: payload.get("chat_name")?.as_str()?.to_string(),
        sender_id: payload.get("sender_id")?.as_integer()?,
        sender_name: payload.get("sender_name")?.as_str()?.to_string(),
        text: payload.get("text")?.as_str()?.to_string(),
        timestamp: chrono::DateTime::parse_from_rfc3339(payload.get("timestamp")?.as_str()?)
            .ok()?
            .with_timezone(&chrono::Utc),
        reply_to_id: payload
            .get("reply_to_id")
            .and_then(|v| v.as_integer())
            .map(|v| v as i32),
        reaction_count: payload
            .get("reaction_count")
            .and_then(|v| v.as_integer())
            .unwrap_or(0) as u32,
        reactions: payload
            .get("reactions")
            .and_then(|v| v.as_list())
            .map(|list| {
                list.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        is_outgoing: payload
            .get("is_outgoing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        embedding: None, // Don't include embedding in results
        topics: payload
            .get("topics")
            .and_then(|v| v.as_list())
            .map(|list| {
                list.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        sentiment: payload
            .get("sentiment")
            .and_then(|v| v.as_double())
            .map(|v| v as f32),
    };

    Some(SearchResult {
        message: msg,
        score,
    })
}

/// Filter for vector search
#[derive(Debug, Default)]
pub struct SearchFilter {
    pub chat_id: Option<i64>,
    pub sender_id: Option<i64>,
    pub is_outgoing: Option<bool>,
    pub min_reactions: Option<u32>,
}

impl SearchFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn chat(mut self, chat_id: i64) -> Self {
        self.chat_id = Some(chat_id);
        self
    }

    pub fn sender(mut self, sender_id: i64) -> Self {
        self.sender_id = Some(sender_id);
        self
    }

    pub fn outgoing(mut self, is_outgoing: bool) -> Self {
        self.is_outgoing = Some(is_outgoing);
        self
    }

    fn into_qdrant_filter(self) -> Filter {
        let mut conditions = Vec::new();

        if let Some(chat_id) = self.chat_id {
            conditions.push(
                FieldCondition {
                    key: "chat_id".to_string(),
                    r#match: Some(Match {
                        match_value: Some(qdrant_client::qdrant::r#match::MatchValue::Integer(
                            chat_id,
                        )),
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }

        if let Some(sender_id) = self.sender_id {
            conditions.push(
                FieldCondition {
                    key: "sender_id".to_string(),
                    r#match: Some(Match {
                        match_value: Some(qdrant_client::qdrant::r#match::MatchValue::Integer(
                            sender_id,
                        )),
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }

        if let Some(is_outgoing) = self.is_outgoing {
            conditions.push(
                FieldCondition {
                    key: "is_outgoing".to_string(),
                    r#match: Some(Match {
                        match_value: Some(qdrant_client::qdrant::r#match::MatchValue::Boolean(
                            is_outgoing,
                        )),
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }

        Filter::must(conditions)
    }
}

/// Collection statistics
#[derive(Debug)]
pub struct CollectionStats {
    pub points_count: u64,
    pub dimension: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::unreachable_url;
    use chrono::TimeZone;
    use qdrant_client::qdrant::condition::ConditionOneOf;
    use qdrant_client::qdrant::point_id::PointIdOptions;
    use qdrant_client::qdrant::r#match::MatchValue;
    use qdrant_client::qdrant::value::Kind;
    use qdrant_client::qdrant::{Condition, FieldCondition, ListValue, PointId};

    fn extract_field(condition: &Condition) -> &FieldCondition {
        match condition
            .condition_one_of
            .as_ref()
            .expect("condition should exist")
        {
            ConditionOneOf::Field(field) => field,
            _ => panic!("expected field condition"),
        }
    }

    #[test]
    fn search_filter_builds_expected_conditions() {
        let filter = SearchFilter::new()
            .chat(42)
            .sender(7)
            .outgoing(true)
            .into_qdrant_filter();

        assert_eq!(filter.must.len(), 3);

        let mut seen_chat = false;
        let mut seen_sender = false;
        let mut seen_outgoing = false;

        for condition in &filter.must {
            let field = extract_field(condition);
            let match_value = field
                .r#match
                .as_ref()
                .and_then(|m| m.match_value.as_ref())
                .expect("match value");

            match field.key.as_str() {
                "chat_id" => {
                    assert!(matches!(match_value, MatchValue::Integer(v) if *v == 42));
                    seen_chat = true;
                }
                "sender_id" => {
                    assert!(matches!(match_value, MatchValue::Integer(v) if *v == 7));
                    seen_sender = true;
                }
                "is_outgoing" => {
                    assert!(matches!(match_value, MatchValue::Boolean(v) if *v));
                    seen_outgoing = true;
                }
                other => panic!("unexpected field key {}", other),
            }
        }

        assert!(seen_chat && seen_sender && seen_outgoing);
        assert!(filter.should.is_empty());
        assert!(filter.must_not.is_empty());
    }

    #[test]
    fn empty_search_filter_has_no_conditions() {
        let filter = SearchFilter::new().into_qdrant_filter();
        assert!(filter.must.is_empty());
        assert!(filter.should.is_empty());
        assert!(filter.must_not.is_empty());
    }

    #[test]
    fn qdrant_value_helpers_extract_values() {
        let int_value = QdrantValue {
            kind: Some(Kind::IntegerValue(10)),
        };
        assert_eq!(int_value.as_integer(), Some(10));
        assert!(int_value.as_str().is_none());

        let string_value = QdrantValue {
            kind: Some(Kind::StringValue("hello".into())),
        };
        assert_eq!(string_value.as_str().map(String::as_str), Some("hello"));
        assert!(string_value.as_bool().is_none());

        let bool_value = QdrantValue {
            kind: Some(Kind::BoolValue(true)),
        };
        assert_eq!(bool_value.as_bool(), Some(true));

        let double_value = QdrantValue {
            kind: Some(Kind::DoubleValue(1.5)),
        };
        assert_eq!(double_value.as_double(), Some(1.5));
        assert!(double_value.as_integer().is_none());

        let list_value = QdrantValue {
            kind: Some(Kind::ListValue(ListValue {
                values: vec![
                    QdrantValue {
                        kind: Some(Kind::StringValue("a".into())),
                    },
                    QdrantValue {
                        kind: Some(Kind::IntegerValue(2)),
                    },
                ],
            })),
        };
        let list = list_value.as_list().expect("list value");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].as_str().map(String::as_str), Some("a"));
        assert_eq!(list[1].as_integer(), Some(2));
    }

    #[test]
    fn search_filter_default_is_empty() {
        let filter = SearchFilter::default();
        assert!(filter.chat_id.is_none());
        assert!(filter.sender_id.is_none());
        assert!(filter.is_outgoing.is_none());
        assert!(filter.min_reactions.is_none());
    }

    #[test]
    fn search_filter_new_equals_default() {
        let new_filter = SearchFilter::new();
        let default_filter = SearchFilter::default();

        assert_eq!(new_filter.chat_id, default_filter.chat_id);
        assert_eq!(new_filter.sender_id, default_filter.sender_id);
    }

    #[test]
    fn search_filter_chat_builder() {
        let filter = SearchFilter::new().chat(12345);
        assert_eq!(filter.chat_id, Some(12345));
    }

    #[test]
    fn search_filter_sender_builder() {
        let filter = SearchFilter::new().sender(67890);
        assert_eq!(filter.sender_id, Some(67890));
    }

    #[test]
    fn search_filter_outgoing_builder() {
        let filter = SearchFilter::new().outgoing(true);
        assert_eq!(filter.is_outgoing, Some(true));

        let filter2 = SearchFilter::new().outgoing(false);
        assert_eq!(filter2.is_outgoing, Some(false));
    }

    #[test]
    fn search_filter_chaining() {
        let filter = SearchFilter::new().chat(100).sender(200).outgoing(true);

        assert_eq!(filter.chat_id, Some(100));
        assert_eq!(filter.sender_id, Some(200));
        assert_eq!(filter.is_outgoing, Some(true));
    }

    #[test]
    fn search_filter_debug() {
        let filter = SearchFilter::new().chat(42);
        let debug_str = format!("{:?}", filter);

        assert!(debug_str.contains("SearchFilter"));
        assert!(debug_str.contains("42"));
    }

    #[test]
    fn collection_stats_debug() {
        let stats = CollectionStats {
            points_count: 1000,
            dimension: 1536,
        };

        let debug_str = format!("{:?}", stats);
        assert!(debug_str.contains("CollectionStats"));
        assert!(debug_str.contains("1000"));
        assert!(debug_str.contains("1536"));
    }

    #[test]
    fn collection_stats_fields() {
        let stats = CollectionStats {
            points_count: 5000,
            dimension: 768,
        };

        assert_eq!(stats.points_count, 5000);
        assert_eq!(stats.dimension, 768);
    }

    #[test]
    fn collection_name_constant() {
        assert_eq!(COLLECTION_NAME, "telegram_messages_v2");
    }

    #[test]
    fn single_condition_filter() {
        let filter = SearchFilter::new().chat(99).into_qdrant_filter();

        assert_eq!(filter.must.len(), 1);
        let field = extract_field(&filter.must[0]);
        assert_eq!(field.key, "chat_id");
    }

    #[test]
    fn search_filter_sender_only() {
        let filter = SearchFilter::new().sender(12345);

        assert!(filter.chat_id.is_none());
        assert_eq!(filter.sender_id, Some(12345));
        assert!(filter.is_outgoing.is_none());
    }

    #[test]
    fn search_filter_outgoing_only() {
        let filter = SearchFilter::new().outgoing(false);

        assert!(filter.chat_id.is_none());
        assert!(filter.sender_id.is_none());
        assert_eq!(filter.is_outgoing, Some(false));
    }

    #[test]
    fn search_filter_into_qdrant_filter_sender() {
        let filter = SearchFilter::new().sender(999).into_qdrant_filter();

        assert_eq!(filter.must.len(), 1);
        let field = extract_field(&filter.must[0]);
        assert_eq!(field.key, "sender_id");
    }

    #[test]
    fn search_filter_into_qdrant_filter_outgoing() {
        let filter = SearchFilter::new().outgoing(true).into_qdrant_filter();

        assert_eq!(filter.must.len(), 1);
        let field = extract_field(&filter.must[0]);
        assert_eq!(field.key, "is_outgoing");
    }

    #[test]
    fn search_filter_three_conditions() {
        let filter = SearchFilter::new()
            .chat(1)
            .sender(2)
            .outgoing(true)
            .into_qdrant_filter();

        assert_eq!(filter.must.len(), 3);
    }

    #[test]
    fn collection_stats_zero_values() {
        let stats = CollectionStats {
            points_count: 0,
            dimension: 0,
        };

        assert_eq!(stats.points_count, 0);
        assert_eq!(stats.dimension, 0);
    }

    #[test]
    fn collection_stats_large_points() {
        let stats = CollectionStats {
            points_count: u64::MAX,
            dimension: 4096,
        };

        assert_eq!(stats.points_count, u64::MAX);
        assert_eq!(stats.dimension, 4096);
    }

    #[test]
    fn search_filter_negative_chat_id() {
        // Telegram can have negative chat IDs for groups
        let filter = SearchFilter::new().chat(-1001);

        assert_eq!(filter.chat_id, Some(-1001));

        let qdrant_filter = filter.into_qdrant_filter();
        assert_eq!(qdrant_filter.must.len(), 1);
    }

    #[test]
    fn collection_stats_typical_values() {
        let stats = CollectionStats {
            points_count: 100000,
            dimension: 1536,
        };

        assert!(stats.points_count > 0);
        assert!(stats.dimension == 1536 || stats.dimension == 768 || stats.dimension == 3072);
    }

    #[test]
    fn search_filter_chain_override() {
        let filter = SearchFilter::new().chat(1).chat(2).chat(3);

        // Last value should be used
        assert_eq!(filter.chat_id, Some(3));
    }

    #[test]
    fn search_filter_empty_generates_empty_must() {
        let filter = SearchFilter::new().into_qdrant_filter();

        assert!(filter.must.is_empty());
    }

    fn message_with_embedding(embedding: Option<Vec<f32>>) -> AnalyzedMessage {
        let mut msg = AnalyzedMessage::new(
            101,
            -1001,
            "Rustaceans".to_string(),
            7,
            "Alice".to_string(),
            "Vector search works".to_string(),
            chrono::Utc.with_ymd_and_hms(2025, 1, 2, 3, 4, 5).unwrap(),
        );
        msg.embedding = embedding;
        msg.reaction_count = 3;
        msg.is_outgoing = true;
        msg
    }

    fn scored(id: Option<PointId>, payload: HashMap<String, QdrantValue>) -> ScoredPoint {
        ScoredPoint {
            id,
            payload,
            score: 0.875,
            ..Default::default()
        }
    }

    #[test]
    fn test_message_point_requires_non_empty_embedding() {
        assert!(message_point(&message_with_embedding(None)).is_none());
        assert!(message_point(&message_with_embedding(Some(Vec::new()))).is_none());
    }

    #[test]
    fn test_message_point_stores_id_and_payload() {
        let msg = message_with_embedding(Some(vec![0.1, 0.2, 0.3]));

        let point = message_point(&msg).expect("point");

        assert_eq!(
            point.id.and_then(|id| id.point_id_options),
            Some(PointIdOptions::Uuid(msg.id.to_string()))
        );
        assert!(point.vectors.is_some());
        let payload = &point.payload;
        assert_eq!(payload["model"].as_str().unwrap(), DEFAULT_MODEL);
        assert_eq!(payload["dimension"].as_integer(), Some(3));
        assert_eq!(
            payload["content_hash"].as_str().unwrap(),
            &super::super::models::content_hash(&msg.text)
        );
        assert_eq!(payload["telegram_id"].as_integer(), Some(101));
        assert_eq!(payload["chat_id"].as_integer(), Some(-1001));
        assert_eq!(
            payload["chat_name"].as_str().map(String::as_str),
            Some("Rustaceans")
        );
        assert_eq!(payload["sender_id"].as_integer(), Some(7));
        assert_eq!(
            payload["text"].as_str().map(String::as_str),
            Some("Vector search works")
        );
        assert_eq!(
            payload["timestamp"].as_str().map(String::as_str),
            Some("2025-01-02T03:04:05+00:00")
        );
        assert_eq!(payload["reaction_count"].as_integer(), Some(3));
        assert_eq!(payload["is_outgoing"].as_bool(), Some(true));
    }

    #[test]
    fn test_search_result_round_trips_stored_payload() {
        let msg = message_with_embedding(Some(vec![1.0]));
        let point = message_point(&msg).expect("point");

        let result = search_result(scored(point.id, point.payload)).expect("result");

        assert_eq!(result.score, 0.875);
        let found = result.message;
        assert_eq!(found.id, msg.id);
        assert_eq!(found.telegram_id, 101);
        assert_eq!(found.chat_id, -1001);
        assert_eq!(found.chat_name, "Rustaceans");
        assert_eq!(found.sender_id, 7);
        assert_eq!(found.sender_name, "Alice");
        assert_eq!(found.text, "Vector search works");
        assert_eq!(found.timestamp, msg.timestamp);
        assert_eq!(found.reaction_count, 3);
        assert!(found.is_outgoing);
        assert!(found.embedding.is_none());
        assert!(found.reply_to_id.is_none());
        assert!(found.reactions.is_empty());
        assert!(found.topics.is_empty());
        assert!(found.sentiment.is_none());
    }

    #[test]
    fn test_search_result_reads_optional_fields() {
        let point = message_point(&message_with_embedding(Some(vec![1.0]))).expect("point");
        let mut payload = point.payload;
        let strings = |items: &[&str]| QdrantValue {
            kind: Some(Kind::ListValue(ListValue {
                values: items
                    .iter()
                    .map(|s| QdrantValue::from(s.to_string()))
                    .collect(),
            })),
        };
        payload.insert("reply_to_id".into(), QdrantValue::from(100_i64));
        payload.insert("reactions".into(), strings(&["🔥", "👍"]));
        payload.insert("topics".into(), strings(&["rust"]));
        payload.insert("sentiment".into(), QdrantValue::from(0.5_f64));

        let found = search_result(scored(point.id, payload))
            .expect("result")
            .message;

        assert_eq!(found.reply_to_id, Some(100));
        assert_eq!(found.reactions, vec!["🔥".to_string(), "👍".to_string()]);
        assert_eq!(found.topics, vec!["rust".to_string()]);
        assert_eq!(found.sentiment, Some(0.5));
    }

    #[test]
    fn test_search_result_without_uuid_id_is_not_fabricated() {
        let msg = message_with_embedding(Some(vec![1.0]));
        let point = message_point(&msg).expect("point");
        let numeric_id = Some(PointId {
            point_id_options: Some(PointIdOptions::Num(5)),
        });

        assert!(search_result(scored(numeric_id, point.payload.clone())).is_none());
        assert!(search_result(scored(None, point.payload)).is_none());
    }

    #[test]
    fn test_search_result_drops_points_with_incomplete_payload() {
        let point = message_point(&message_with_embedding(Some(vec![1.0]))).expect("point");

        let mut without_text = point.payload.clone();
        without_text.remove("text");
        assert!(search_result(scored(point.id.clone(), without_text)).is_none());

        let mut bad_timestamp = point.payload;
        bad_timestamp.insert(
            "timestamp".into(),
            QdrantValue::from("yesterday".to_string()),
        );
        assert!(search_result(scored(point.id, bad_timestamp)).is_none());
    }

    #[tokio::test]
    async fn test_vector_store_dimension_defaults_and_override() {
        let url = unreachable_url();

        let default_store = VectorStore::new(&url).await.expect("lazy client");
        let custom_store = VectorStore::with_dimension(&url, 768)
            .await
            .expect("lazy client");

        assert_eq!(default_store.dimension, 1536);
        assert_eq!(custom_store.dimension, 768);
    }

    #[tokio::test]
    async fn test_upsert_messages_without_embeddings_skips_server() {
        // The server is unreachable, so reaching it would turn into an error.
        let store = VectorStore::new(&unreachable_url())
            .await
            .expect("lazy client");

        let count = store
            .upsert_messages(&[
                message_with_embedding(None),
                message_with_embedding(Some(Vec::new())),
            ])
            .await
            .expect("nothing to upsert");

        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn test_vector_store_operations_surface_connection_errors() {
        let store = VectorStore::new(&unreachable_url())
            .await
            .expect("lazy client");

        assert!(store.init_collection().await.is_err());
        assert!(store
            .upsert_messages(&[message_with_embedding(Some(vec![1.0]))])
            .await
            .is_err());
        assert!(store
            .search(vec![1.0], 5, Some(SearchFilter::new().chat(-1001)))
            .await
            .is_err());
        assert!(store.delete_by_chat(-1001).await.is_err());
        assert!(store.stats().await.is_err());
    }
}

#[cfg(test)]
mod contract {
    use super::*;
    use std::slice::from_ref;

    #[test]
    fn test_waited_writes_must_be_applied() {
        assert!(require_completed(None).is_err());
        for status in [
            UpdateStatus::Acknowledged,
            UpdateStatus::WaitTimeout,
            UpdateStatus::ClockRejected,
            UpdateStatus::Completed,
        ] {
            let result = UpdateResult {
                status: status.into(),
                ..Default::default()
            };
            assert_eq!(
                require_completed(Some(result)).is_ok(),
                status == UpdateStatus::Completed
            );
        }
    }

    fn dense_vectors_output(data: Vec<f32>) -> qdrant_client::qdrant::VectorsOutput {
        use qdrant_client::qdrant::{
            vectors_output::VectorsOptions, DenseVector, VectorOutput, VectorsOutput,
        };
        VectorsOutput {
            vectors_options: Some(VectorsOptions::Vector(VectorOutput {
                vector: Some(vector_output::Vector::Dense(DenseVector { data })),
                ..Default::default()
            })),
        }
    }

    #[test]
    fn test_message_payload_and_prepare_update_offline() -> Result<()> {
        let mut msg = AnalyzedMessage::new(
            7,
            -99,
            "Eng".into(),
            12,
            "Alice".into(),
            "Hello vector".into(),
            chrono::Utc::now(),
        )
        .for_account(3);
        msg.reactions_observed = true;
        msg.reaction_count = 2;
        msg.reactions = vec!["👍".into()];
        msg.reply_to_id = Some(5);
        msg.reply_chat_id = Some(-99);
        msg.sentiment = Some(0.75);

        assert!(message_point(&msg).is_none());
        msg.embedding = Some(vec![]);
        assert!(message_point(&msg).is_none());

        msg.embedding = Some(vec![0.5, 0.25, 0.0, 1.0]);
        let pt = message_point(&msg).expect("point with non-empty embedding");
        assert!(pt.payload.contains_key("reply_to_id"));
        assert!(pt.payload.contains_key("reply_chat_id"));
        assert!(pt.payload.contains_key("sentiment"));
        assert!(pt.payload.contains_key("reaction_count"));

        let stored_same = RetrievedPoint {
            id: Some(msg.id.to_string().into()),
            payload: message_payload(&msg, 4),
            vectors: Some(dense_vectors_output(vec![0.5, 0.25, 0.0, 1.0])),
            ..Default::default()
        };
        assert!(prepare_update(&msg, stored_same, 4)?.is_none());

        let mut newer_payload = message_payload(&msg, 4);
        newer_payload.insert("source_version".into(), (msg.source_version + 5).into());
        let stored_newer = RetrievedPoint {
            payload: newer_payload,
            ..Default::default()
        };
        assert!(prepare_update(&msg, stored_newer, 4)?.is_none());

        let mut wrong_vec = RetrievedPoint {
            payload: message_payload(&msg, 4),
            vectors: Some(dense_vectors_output(vec![1.0, 2.0])),
            ..Default::default()
        };
        assert!(prepare_update(&msg, wrong_vec.clone(), 4).is_err());

        wrong_vec.vectors = Some(dense_vectors_output(vec![0.5, 0.25, 0.0, 1.0]));
        let mut msg_without_reactions = msg.clone();
        msg_without_reactions.reactions_observed = false;
        msg_without_reactions.reaction_count = 0;
        msg_without_reactions.reactions.clear();
        msg_without_reactions.embedding = None;
        let unchanged_with_preserved_reactions =
            prepare_update(&msg_without_reactions, wrong_vec, 4)?;
        assert!(unchanged_with_preserved_reactions.is_none());

        let mut changed_meta = msg.clone();
        changed_meta.embedding = None;
        changed_meta.sender_name = "Alice B.".into();
        let stored_old_meta = RetrievedPoint {
            payload: message_payload(&msg, 4),
            vectors: Some(dense_vectors_output(vec![0.5, 0.25, 0.0, 1.0])),
            ..Default::default()
        };
        let reused = prepare_update(&changed_meta, stored_old_meta, 4)?
            .expect("metadata change should keep vector");
        assert_eq!(reused.embedding, Some(vec![0.5, 0.25, 0.0, 1.0]));

        let mut changed_text = msg;
        changed_text.embedding = None;
        changed_text.text = "Completely new body".into();
        let stored_for_hash_miss = RetrievedPoint {
            payload: message_payload(&changed_meta, 4),
            vectors: Some(dense_vectors_output(vec![0.5, 0.25, 0.0, 1.0])),
            ..Default::default()
        };
        let reembed = prepare_update(&changed_text, stored_for_hash_miss, 4)?
            .expect("text change requires re-embedding");
        assert!(reembed.embedding.is_none());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a fresh disposable TEST_INDEX_QDRANT_URL"]
    async fn test_qdrant_deduplicates_edits_and_reuses_vectors() -> Result<()> {
        let url = std::env::var("TEST_INDEX_QDRANT_URL")?;
        let store = VectorStore::new(&url).await?;
        store.init_collection().await?;
        store.init_collection().await?;
        let mut input = AnalyzedMessage::new(
            1,
            -42,
            "Chat".into(),
            8,
            "Test".into(),
            "Old".into(),
            chrono::Utc::now(),
        )
        .for_account(7);
        let mut vector = vec![0.0; 1536];
        vector[0] = 1.0;
        input.embedding = Some(vector.clone());
        assert_eq!(store.upsert_messages(from_ref(&input)).await?, 1);
        input.embedding = None;
        assert!(store.changes(from_ref(&input)).await?.is_empty());
        input.reactions_observed = true;
        input.reaction_count = 7;
        let metadata = store.changes(from_ref(&input)).await?;
        assert_eq!(metadata[0].embedding.as_ref(), Some(&vector));
        store.upsert_messages(&metadata).await?;
        input.text = "Changed".into();
        input.source_version += 1;
        let mut changed = store.changes(from_ref(&input)).await?;
        assert_eq!(changed.len(), 1);
        assert!(changed[0].embedding.is_none());
        changed[0].embedding = Some(vector.clone());
        store.upsert_messages(&changed).await?;
        let hits = store
            .search(vector, 5, Some(SearchFilter::new().chat(-42)))
            .await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, input.id);
        assert_eq!(hits[0].message.text, "Changed");
        assert_eq!(hits[0].message.account_id, 7);
        assert!(store.changes(&changed).await?.is_empty());
        store.delete_by_chat(-42).await?;
        assert!(store.changes(&changed).await?.is_empty());
        store.delete_for_account(input.account_id, -42).await?;
        assert_eq!(store.changes(&changed).await?.len(), 1);
        Ok(())
    }
}
