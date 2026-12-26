mod store;
use crate::analysis::{
    metrics::{Pending, LATENCY, ROWS},
    models::content_hash,
};
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use uuid::Uuid;

use tracing::{info, warn};

use super::chunker::{Chunk, Chunker};
use super::entity_extractor::{Entity, EntityExtractor, Relation};
use super::graph::KnowledgeGraph;
use crate::analysis::embeddings::EmbeddingService;

/// Retrieval strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrievalMode {
    /// Combine vector similarity with graph boosts (default)
    Hybrid,
    /// Only vector similarity
    VectorOnly,
    /// Only graph/entity matching
    GraphOnly,
}

/// Result of a LightRAG retrieval.
#[derive(Debug, Clone)]
pub struct RetrievalResult {
    pub chunk: Chunk,
    pub score: f32,
    pub matched_entities: Vec<String>,
    pub related_entities: Vec<String>,
}

/// LightRAG configuration.
#[derive(Debug, Clone)]
pub struct LightRAGConfig {
    /// Chunk size (words)
    pub chunk_size: usize,
    /// Overlap between chunks (words)
    pub chunk_overlap: usize,
    /// Top-K vector results
    pub vector_top_k: usize,
    /// Max related entities to return
    pub graph_depth: usize,
    /// Embedding dimension for local embeddings
    pub embedding_dim: usize,
}

impl Default for LightRAGConfig {
    fn default() -> Self {
        Self {
            chunk_size: 128,
            chunk_overlap: 16,
            vector_top_k: 8,
            graph_depth: 4,
            embedding_dim: 256,
        }
    }
}

/// Stored chunk with metadata.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IndexedChunk {
    chunk: Chunk,
    embedding: Vec<f32>,
    entities: Vec<Entity>,
    relations: Vec<Relation>,
}

pub(crate) struct Document<'a> {
    pub key: &'a str,
    pub source: &'a str,
    pub text: &'a str,
    pub version: i64,
}

struct IndexedDocument {
    chunks: Vec<IndexedChunk>,
    hash: String,
    version: i64,
}

#[allow(clippy::large_enum_variant)]
enum EmbedBackend {
    OpenAI(EmbeddingService),
    Local(LocalEmbedder),
}

impl EmbedBackend {
    fn space(&self) -> String {
        match self {
            Self::OpenAI(service) => format!(
                "openai:{}:{}",
                service.model(),
                crate::analysis::embeddings::PREPROCESSING
            ),
            Self::Local(_) => "local:fnv1a64-lowercase-v1".to_owned(),
        }
    }

    fn validate_vector(&self, vector: &[f32]) -> Result<()> {
        ensure!(
            vector.len() == self.dimension() && vector.iter().all(|v| v.is_finite()),
            "invalid embedding, expected {} finite values, received {}",
            self.dimension(),
            vector.len()
        );
        Ok(())
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        match self {
            EmbedBackend::OpenAI(service) => service.embed_batch(texts).await,
            EmbedBackend::Local(local) => Ok(texts.iter().map(|t| local.embed(t)).collect()),
        }
    }

    fn dimension(&self) -> usize {
        match self {
            EmbedBackend::OpenAI(service) => service.dimension(),
            EmbedBackend::Local(local) => local.dimension(),
        }
    }
}

/// Deterministic, fast embedding for offline/local use.
#[derive(Debug, Clone)]
struct LocalEmbedder {
    dim: usize,
}

impl LocalEmbedder {
    fn new(dim: usize) -> Self {
        Self { dim: dim.max(8) }
    }

    fn embed(&self, text: &str) -> Vec<f32> {
        let mut vec = vec![0.0f32; self.dim];
        for token in text.split_whitespace() {
            // Fixed FNV-1a 64-bit, independent of Rust's DefaultHasher and word size.
            let hash = token
                .to_lowercase()
                .bytes()
                .fold(0xcbf29ce484222325_u64, |h, b| {
                    (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
                });
            let idx = (hash % self.dim as u64) as usize;
            vec[idx] += 1.0;
        }

        normalize(&mut vec);
        vec
    }

    fn dimension(&self) -> usize {
        self.dim
    }
}

/// Main LightRAG retriever.
pub struct LightRAGRetriever {
    config: LightRAGConfig,
    chunker: Chunker,
    extractor: EntityExtractor,
    neighbors: OnceLock<HashMap<Uuid, Vec<String>>>,
    store: Option<store::Store>,
    backend: EmbedBackend,
    index: BTreeMap<String, IndexedDocument>,
}

impl LightRAGRetriever {
    /// Create retriever using OpenAI embeddings if available, otherwise local.
    pub fn new(config: LightRAGConfig) -> Self {
        let backend = select_backend(EmbeddingService::new(), config.embedding_dim);
        Self::new_with_backend(config, backend)
    }

    /// Create retriever with forced local embeddings (useful for tests or offline).
    pub fn with_local(config: LightRAGConfig) -> Self {
        let backend = EmbedBackend::Local(LocalEmbedder::new(config.embedding_dim));
        Self::new_with_backend(config, backend)
    }

    fn new_with_backend(config: LightRAGConfig, backend: EmbedBackend) -> Self {
        Self {
            chunker: Chunker::new(config.chunk_size, config.chunk_overlap),
            extractor: EntityExtractor::new(),
            neighbors: OnceLock::new(),
            store: None,
            config,
            backend,
            index: BTreeMap::new(),
        }
    }

    /// Number of indexed chunks.
    pub fn len(&self) -> usize {
        self.index.values().map(|doc| doc.chunks.len()).sum()
    }

    /// Returns true if the index is empty.
    pub fn is_empty(&self) -> bool {
        self.index.values().all(|doc| doc.chunks.is_empty())
    }

    /// Ingest text into LightRAG (chunk -> extract -> embed -> graph).
    pub async fn ingest(&mut self, source: &str, text: &str) -> Result<usize> {
        if text.trim().is_empty() {
            return Ok(0);
        }

        self.ingest_documents(&[(source.to_string(), text.to_string())])
            .await
    }

    fn chunks(&self) -> impl Iterator<Item = &IndexedChunk> {
        self.index.values().flat_map(|doc| &doc.chunks)
    }

    /// Build adjacency once per index generation, only for graph-aware queries.
    fn neighbors(&self) -> &HashMap<Uuid, Vec<String>> {
        self.neighbors.get_or_init(|| {
            let mut graph = KnowledgeGraph::new();
            for entry in self.chunks() {
                graph.add_entities(&entry.entities);
                graph.add_relations(&entry.relations);
            }
            graph.retain_top_neighbors(self.config.graph_depth);
            self.chunks()
                .map(|entry| {
                    (
                        entry.chunk.id,
                        graph.neighbors_for_entities(&entry.entities, self.config.graph_depth),
                    )
                })
                .collect()
        })
    }

    pub async fn retrieve(
        &self,
        query: &str,
        limit: usize,
        mode: RetrievalMode,
    ) -> Result<Vec<RetrievalResult>> {
        let _timer = LATENCY.with_label_values(&["lightrag_query"]).start_timer();
        if self.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let vector = if mode == RetrievalMode::GraphOnly {
            None
        } else {
            let embedding = self
                .backend
                .embed(&[query.to_owned()])
                .await?
                .pop()
                .context("missing query vector")?;
            self.backend.validate_vector(&embedding)?;
            Some(embedding)
        };
        let graph = (mode != RetrievalMode::VectorOnly).then(|| self.neighbors());
        let keywords: HashSet<_> = if graph.is_some() {
            self.extractor.extract_keywords(query).into_iter().collect()
        } else {
            HashSet::new()
        };
        // Exhaustive hybrid scoring retains candidates whose graph score outranks
        // a higher cosine score. Only clone the K selected results.
        let mut scored: Vec<_> = self
            .chunks()
            .map(|entry| {
                let mut score = vector
                    .as_ref()
                    .map_or(0.0, |v| cosine_similarity(v, &entry.embedding));
                if let Some(neighbors) = graph {
                    let hits = entry
                        .entities
                        .iter()
                        .filter(|e| keywords.contains(&e.normalized))
                        .count();
                    score += hits as f32 * 0.05 + neighbors[&entry.chunk.id].len() as f32 * 0.01;
                }
                (entry, score)
            })
            .collect();
        let rank = |a: &(&IndexedChunk, f32), b: &(&IndexedChunk, f32)| {
            b.1.total_cmp(&a.1)
                .then_with(|| a.0.chunk.id.cmp(&b.0.chunk.id))
        };
        if scored.len() > limit {
            scored.select_nth_unstable_by(limit, rank);
            scored.truncate(limit);
        }
        scored.sort_unstable_by(rank);
        Ok(scored
            .into_iter()
            .map(|(entry, score)| RetrievalResult {
                chunk: entry.chunk.clone(),
                score,
                matched_entities: entry
                    .entities
                    .iter()
                    .filter(|e| keywords.contains(&e.normalized))
                    .map(|e| e.name.clone())
                    .collect(),
                related_entities: graph
                    .map(|g| g[&entry.chunk.id].clone())
                    .unwrap_or_default(),
            })
            .collect())
    }

    /// The caller-supplied source is the document key for unversioned documents.
    pub async fn ingest_documents(&mut self, docs: &[(String, String)]) -> Result<usize> {
        let records: Vec<_> = docs
            .iter()
            .map(|(source, text)| Document {
                key: source,
                source,
                text,
                version: 0,
            })
            .collect();
        self.ingest_versioned(&records).await?;
        Ok(if docs.iter().all(|(_, text)| text.trim().is_empty()) {
            0
        } else {
            self.len()
        })
    }

    /// Prepare all changed documents before atomically replacing their old rows.
    /// No missing document in a limited fetch is treated as a deletion.
    pub(crate) async fn ingest_versioned(&mut self, docs: &[Document<'_>]) -> Result<usize> {
        let _timer = LATENCY.with_label_values(&["lightrag_index"]).start_timer();
        let mut changed = BTreeMap::new();
        let mut misses = Vec::new();
        let mut hits = 0;
        let mut seen = HashSet::with_capacity(docs.len());
        for doc in docs {
            ensure!(
                seen.insert(doc.key),
                "duplicate document in batch: {}",
                doc.key
            );
            let old = self.index.get(doc.key);
            if old.is_some_and(|o| o.version > doc.version) {
                continue;
            }
            let hash = content_hash(doc.text);
            if let Some(prev) = old {
                if prev.hash == hash
                    && prev.version == doc.version
                    && prev
                        .chunks
                        .first()
                        .is_none_or(|c| c.chunk.source == doc.source)
                {
                    hits += prev.chunks.len();
                    continue;
                }
            }
            let mut chunks = Vec::new();
            for (position, mut chunk) in self
                .chunker
                .chunk(doc.text, doc.key)
                .into_iter()
                .enumerate()
            {
                chunk.source = doc.source.to_owned();
                if let Some(prev) = old
                    .and_then(|o| o.chunks.get(position))
                    .filter(|c| c.chunk.text == chunk.text)
                {
                    let mut reused = prev.clone();
                    reused.chunk = chunk;
                    chunks.push(reused);
                    hits += 1;
                    continue;
                }
                let (entities, relations) = self.extractor.extract(&chunk);
                misses.push(chunk.text.clone());
                chunks.push(IndexedChunk {
                    chunk,
                    entities,
                    relations,
                    embedding: Vec::new(),
                });
            }
            if !chunks.is_empty() || old.is_some() {
                changed.insert(
                    doc.key.to_owned(),
                    IndexedDocument {
                        chunks,
                        version: doc.version,
                        hash,
                    },
                );
            }
        }
        ROWS.with_label_values(&["lightrag_cache", "hit"])
            .inc_by(hits as u64);
        ROWS.with_label_values(&["lightrag_cache", "miss"])
            .inc_by(misses.len() as u64);
        if changed.is_empty() {
            return Ok(0);
        }
        let count = changed.len();
        let mut waiting = Pending::new("lightrag", count);
        let mut embeds = Vec::with_capacity(misses.len());
        for batch in misses.chunks(100) {
            let vectors = self
                .backend
                .embed(batch)
                .await
                .context("failed to embed chunks")?;
            ensure!(vectors.len() == batch.len(), "incomplete embedding batch");
            for vector in vectors {
                self.backend.validate_vector(&vector)?;
                embeds.push(vector);
            }
        }
        // Assign in the same order used to build the provider input, independent
        // of the BTreeMap's canonical ordering.
        let mut vectors = embeds.into_iter();
        for doc in docs {
            if let Some(pending) = changed.get_mut(doc.key) {
                for entry in &mut pending.chunks {
                    if entry.embedding.is_empty() {
                        entry.embedding = vectors.next().context("missing embedding")?;
                    }
                }
            }
        }
        if let Some(store) = &mut self.store {
            store.save(&changed).await?;
        }
        self.index.extend(changed);
        self.neighbors.take();
        waiting.done(count);
        ROWS.with_label_values(&["lightrag_index", "confirmed"])
            .inc_by(count as u64);
        info!(
            documents = count,
            hits,
            misses = misses.len(),
            "LightRAG batch committed"
        );
        Ok(misses.len())
    }
}

/// Prefer OpenAI embeddings when the service is available, otherwise embed locally.
fn select_backend(service: Result<EmbeddingService>, embedding_dim: usize) -> EmbedBackend {
    match service {
        Ok(service) => {
            info!("LightRAG: using OpenAI embeddings");
            EmbedBackend::OpenAI(service)
        }
        Err(err) => {
            warn!("LightRAG: falling back to local embeddings ({err})");
            EmbedBackend::Local(LocalEmbedder::new(embedding_dim))
        }
    }
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }

    let mut dot = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;

    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }

    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }

    dot / (norm_a.sqrt() * norm_b.sqrt())
}

fn normalize(vec: &mut [f32]) {
    let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        for v in vec.iter_mut() {
            *v /= norm;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WithoutOpenAiKey;
    use async_openai::config::OpenAIConfig;
    use httpmock::prelude::*;

    fn openai_service(server: &MockServer) -> EmbeddingService {
        EmbeddingService::with_config(
            OpenAIConfig::new()
                .with_api_key("test_key")
                .with_api_base(server.base_url()),
            "text-embedding-3-small",
        )
    }

    /// Mock OpenAI embeddings: inputs mentioning "rust" point one way, everything else another.
    fn mock_embeddings(server: &MockServer) -> httpmock::Mock<'_> {
        server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.respond_with(|req: &HttpMockRequest| {
                let body: serde_json::Value =
                    serde_json::from_slice(req.body_ref()).expect("JSON body");
                let data: Vec<serde_json::Value> = body["input"]
                    .as_array()
                    .expect("input array")
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        let is_rust = text.as_str().unwrap_or("").to_lowercase().contains("rust");
                        let mut embedding=vec![0.0f32;1536]; embedding[usize::from(!is_rust)]=1.0;
                        serde_json::json!({ "object": "embedding", "index": index, "embedding": embedding })
                    })
                    .collect();
                let response = serde_json::json!({
                    "object": "list",
                    "data": data,
                    "model": "text-embedding-3-small",
                    "usage": { "prompt_tokens": 1, "total_tokens": 1 }
                });
                HttpMockResponse::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(response.to_string())
                    .build()
            });
        })
    }

    #[tokio::test]
    async fn test_persistent_index_reuses_embeddings_and_only_replaces_changed_chunks() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rag.db");
        let server = MockServer::start_async().await;
        let requests = mock_embeddings(&server);
        let config = LightRAGConfig {
            chunk_size: 2,
            chunk_overlap: 0,
            ..Default::default()
        };
        let open = || {
            LightRAGRetriever::new_with_backend(
                config.clone(),
                EmbedBackend::OpenAI(openai_service(&server)),
            )
        };
        assert!(open().open(&path, false).await.is_err());
        let mut writer = open().open(&path, true).await?;
        let key = "tg:1:-7:10";
        let initial = Document {
            key,
            source: "Display label",
            text: "Rust Demo Old Tag Last Part",
            version: 1,
        };
        assert_eq!(
            writer
                .ingest_versioned(std::slice::from_ref(&initial))
                .await?,
            3
        );
        let old_ids: Vec<_> = writer.chunks().map(|entry| entry.chunk.id).collect();
        drop(writer);
        let mut reopened = open().open(&path, true).await?;
        assert_eq!(
            reopened
                .ingest_versioned(std::slice::from_ref(&initial))
                .await?,
            0
        );
        requests.assert_calls(1);
        let edited = Document {
            key,
            source: "Renamed",
            text: "Rust Demo New Tag",
            version: 2,
        };
        assert_eq!(reopened.ingest_versioned(&[edited]).await?, 1);
        assert_eq!(reopened.ingest_versioned(&[initial]).await?, 0);
        requests.assert_calls(2);
        drop(reopened);
        let reader = open().open(&path, false).await?;
        assert_eq!(reader.len(), 2);
        assert_eq!(
            reader.chunks().map(|e| e.chunk.id).collect::<Vec<_>>(),
            old_ids[..2]
        );
        let hits = reader
            .retrieve("Rust", 1, RetrievalMode::VectorOnly)
            .await?;
        requests.assert_calls(3); // one query embedding, no document embedding requests
        assert_eq!(hits[0].chunk.text, "Rust Demo");
        assert_eq!(hits[0].chunk.source, "Renamed");
        assert!(
            reader.neighbors.get().is_none(),
            "vector-only must skip graph traversal"
        );
        let hits = reader
            .retrieve("New Tag", 2, RetrievalMode::GraphOnly)
            .await?;
        assert_eq!(hits[0].chunk.text, "New Tag");
        assert!(hits
            .iter()
            .all(|h| !h.related_entities.contains(&"old".to_owned())));
        requests.assert_calls(3);
        let different_backend = LightRAGRetriever::with_local(LightRAGConfig {
            embedding_dim: 1536,
            ..config
        });
        let err = different_backend
            .open(&path, false)
            .await
            .err()
            .expect("reject provider change");
        assert!(err.to_string().contains("incompatible LightRAG"));
        Ok(())
    }

    #[tokio::test]
    async fn test_failed_embedding_preserves_last_complete_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rag.db");
        let server = MockServer::start_async().await;
        let mut mock = mock_embeddings(&server);
        let open = || {
            LightRAGRetriever::new_with_backend(
                LightRAGConfig::default(),
                EmbedBackend::OpenAI(openai_service(&server)),
            )
        };
        let mut writer = open().open(&path, true).await?;
        writer.ingest("doc", "Old Complete").await?;
        mock.delete();
        server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.status(200).json_body(serde_json::json!({
                "object":"list","data":[],"model":"text-embedding-3-small",
                "usage":{"prompt_tokens":0,"total_tokens":0}
            }));
        });
        assert!(writer.ingest("doc", "New Incomplete").await.is_err());
        assert_eq!(writer.chunks().next().unwrap().chunk.text, "Old Complete");
        drop(writer);
        let reader = open().open(&path, false).await?;
        assert_eq!(reader.chunks().next().unwrap().chunk.text, "Old Complete");
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_failure_rolls_back_whole_batch_and_permits_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rag.db");
        let local = || LightRAGRetriever::with_local(LightRAGConfig::default());
        let mut writer = local().open(&path, true).await?;
        writer.ingest("a", "Old Rust").await?;
        let db = libsql::Builder::new_local(&path).build().await?;
        let conn = db.connect()?;
        conn.execute("CREATE TRIGGER stop_b BEFORE INSERT ON rag_documents WHEN NEW.document_key='b' BEGIN SELECT RAISE(ABORT,'disk fault'); END",()).await?;
        let docs = [
            ("a".to_owned(), "New Rust".to_owned()),
            ("b".to_owned(), "New Berlin".to_owned()),
        ];
        assert!(writer.ingest_documents(&docs).await.is_err());
        assert_eq!(writer.chunks().next().unwrap().chunk.text, "Old Rust");
        let reader = local().open(&path, false).await?;
        assert_eq!(reader.len(), 1);
        assert_eq!(reader.chunks().next().unwrap().chunk.text, "Old Rust");
        conn.execute("DROP TRIGGER stop_b", ()).await?;
        writer.ingest_documents(&docs).await?;
        assert_eq!(local().open(&path, false).await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_only_explicitly_observed_empty_edit_retires_chunks() -> Result<()> {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());
        rag.ingest_documents(&[
            ("a".into(), "Old Rust".into()),
            ("b".into(), "Berlin".into()),
        ])
        .await?;
        let clear = Document {
            key: "a",
            source: "a",
            text: "",
            version: 2,
        };
        assert_eq!(rag.ingest_versioned(&[clear]).await?, 0);
        rag.ingest("a", "Older Replay").await?;
        assert_eq!(rag.len(), 1);
        assert_eq!(rag.chunks().next().unwrap().chunk.text, "Berlin");
        Ok(())
    }

    #[tokio::test]
    async fn test_conflicting_writers_and_incompatible_spaces_are_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rag.db");
        let local = || LightRAGRetriever::with_local(LightRAGConfig::default());
        let mut writer = local().open(&path, true).await?;
        let mut concurrent = local().open(&path, true).await?;
        writer.ingest("doc", "Rust Details").await?;
        assert!(concurrent.ingest("doc", "Overwrite").await.is_err());
        assert!(concurrent.is_empty());
        for config in [
            LightRAGConfig {
                embedding_dim: 128,
                ..Default::default()
            },
            LightRAGConfig {
                chunk_overlap: 7,
                ..Default::default()
            },
        ] {
            assert!(LightRAGRetriever::with_local(config)
                .open(&path, false)
                .await
                .is_err());
        }
        let reader = local().open(&path, false).await?;
        assert_eq!(reader.chunks().next().unwrap().chunk.text, "Rust Details");
        Ok(())
    }

    #[tokio::test]
    async fn test_fixed_corpus_hybrid_ranking_and_ties_are_stable() -> Result<()> {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());
        let mut docs = vec![
            ("a".to_owned(), "Berlin Rust meetup".to_owned()),
            ("b".to_owned(), "Berlin Rust meetup".to_owned()),
            ("c".to_owned(), "Paris Cooking School".to_owned()),
        ];
        rag.ingest_documents(&docs).await?;
        let first = rag
            .retrieve("Berlin Rust", 2, RetrievalMode::Hybrid)
            .await?;
        assert!(first.iter().all(|h| h.chunk.text == "Berlin Rust meetup"));
        assert!(first[0].chunk.id < first[1].chunk.id);
        docs.reverse();
        let mut reversed = LightRAGRetriever::with_local(LightRAGConfig::default());
        reversed.ingest_documents(&docs).await?;
        let second = reversed
            .retrieve("Berlin Rust", 1, RetrievalMode::Hybrid)
            .await?;
        assert_eq!(second[0].chunk.id, first[0].chunk.id);
        Ok(())
    }

    #[test]
    fn test_select_backend_prefers_openai_service() {
        let server = MockServer::start();
        let backend = select_backend(Ok(openai_service(&server)), 32);

        assert!(matches!(backend, EmbedBackend::OpenAI(_)));
        assert_eq!(backend.dimension(), 1536);
    }

    #[test]
    fn test_select_backend_falls_back_to_local() {
        let backend = select_backend(Err(anyhow::anyhow!("no key")), 32);

        assert!(matches!(backend, EmbedBackend::Local(_)));
        assert_eq!(backend.dimension(), 32);
    }

    #[test]
    fn test_new_without_openai_key_uses_local_embeddings() {
        let _no_key = WithoutOpenAiKey::new();

        let rag = LightRAGRetriever::new(LightRAGConfig {
            embedding_dim: 24,
            ..Default::default()
        });

        assert!(matches!(rag.backend, EmbedBackend::Local(_)));
        assert_eq!(rag.backend.dimension(), 24);
        assert!(rag.is_empty());
    }

    #[tokio::test]
    async fn test_openai_backend_embeds_chunks_and_queries() {
        let server = MockServer::start_async().await;
        let embeddings = mock_embeddings(&server);
        let mut rag = LightRAGRetriever::new_with_backend(
            LightRAGConfig::default(),
            EmbedBackend::OpenAI(openai_service(&server)),
        );

        rag.ingest_documents(&[
            (
                "garden".to_string(),
                "Tomatoes grow well in summer".to_string(),
            ),
            (
                "code".to_string(),
                "Rust makes systems programming safe".to_string(),
            ),
        ])
        .await
        .unwrap();
        let results = rag
            .retrieve("rust language", 1, RetrievalMode::VectorOnly)
            .await
            .unwrap();

        embeddings.assert_calls(2);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk.source, "code");
        assert!((results[0].score - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn test_ingest_documents_with_only_blank_texts_skips_embedding() {
        let server = MockServer::start_async().await;
        let embeddings = mock_embeddings(&server);
        let mut rag = LightRAGRetriever::new_with_backend(
            LightRAGConfig::default(),
            EmbedBackend::OpenAI(openai_service(&server)),
        );

        let indexed = rag
            .ingest_documents(&[("a".to_string(), "  ".to_string())])
            .await
            .unwrap();

        assert_eq!(indexed, 0);
        assert!(rag.is_empty());
        embeddings.assert_calls(0);
    }

    #[test]
    fn cosine_similarity_handles_edge_cases() {
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
        assert_eq!(cosine_similarity(&[1.0, 2.0], &[1.0]), 0.0);
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[0.0, 0.0]), 0.0);

        let aligned = cosine_similarity(&[1.0, 0.0], &[2.0, 0.0]);
        assert!((aligned - 1.0).abs() < 1e-6);

        let orthogonal = cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]);
        assert!(orthogonal.abs() < 1e-6);
    }

    #[test]
    fn normalize_scales_vector_to_unit_length() {
        let mut vec = vec![3.0, 4.0];
        normalize(&mut vec);
        let norm = (vec[0].powi(2) + vec[1].powi(2)).sqrt();

        assert!((norm - 1.0).abs() < 1e-6);
        assert!(vec[1] > vec[0]); // preserves proportions
    }

    #[tokio::test]
    async fn retrieves_relevant_chunks_locally() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig {
            chunk_size: 8,
            vector_top_k: 4,
            ..Default::default()
        });

        rag.ingest(
            "doc1",
            "EntityA loves Rust programming and open source projects.",
        )
        .await
        .unwrap();
        rag.ingest(
            "doc2",
            "Gardening on weekends helps EntityB relax and enjoy nature.",
        )
        .await
        .unwrap();

        let results = rag
            .retrieve("What does EntityA love to code?", 3, RetrievalMode::Hybrid)
            .await
            .unwrap();

        assert!(!results.is_empty());
        assert_eq!(results[0].chunk.source, "doc1");
    }

    #[tokio::test]
    async fn ingest_documents_skips_empty_and_counts_chunks() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig {
            chunk_size: 2,
            chunk_overlap: 0,
            ..Default::default()
        });

        let docs = vec![
            ("doc1".to_string(), "one two three four".to_string()),
            ("blank".to_string(), "   ".to_string()),
            ("doc2".to_string(), "five six".to_string()),
        ];

        let indexed = rag.ingest_documents(&docs).await.unwrap();

        assert_eq!(indexed, 3);
        assert_eq!(rag.len(), 3);

        let sources: Vec<String> = rag.chunks().map(|c| c.chunk.source.clone()).collect();
        assert_eq!(sources.iter().filter(|s| s.as_str() == "doc1").count(), 2);
        assert_eq!(sources.iter().filter(|s| s.as_str() == "doc2").count(), 1);
    }

    #[tokio::test]
    async fn ingest_ignores_whitespace_only_texts() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());
        let initial_len = rag.len();

        let added = rag.ingest("src", "   ").await.unwrap();

        assert_eq!(added, 0);
        assert_eq!(rag.len(), initial_len);
    }

    #[test]
    fn local_embedder_produces_consistent_embeddings() {
        let embedder = LocalEmbedder::new(64);
        let text = "hello world rust programming";

        let emb1 = embedder.embed(text);
        let emb2 = embedder.embed(text);

        assert_eq!(emb1, emb2);
        assert_eq!(emb1.len(), 64);
    }

    #[test]
    fn local_embedder_different_texts_different_embeddings() {
        let embedder = LocalEmbedder::new(64);

        let emb1 = embedder.embed("hello world");
        let emb2 = embedder.embed("goodbye world");

        assert_ne!(emb1, emb2);
    }

    #[test]
    fn local_embedder_respects_minimum_dimension() {
        let embedder = LocalEmbedder::new(0);
        assert_eq!(embedder.dimension(), 8); // minimum is 8
    }

    #[test]
    fn local_embedder_empty_text() {
        let embedder = LocalEmbedder::new(32);
        let emb = embedder.embed("");

        // All zeros (normalized -> all zeros)
        assert_eq!(emb.len(), 32);
        assert!(emb.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn lightrag_config_default_values() {
        let config = LightRAGConfig::default();

        assert_eq!(config.chunk_size, 128);
        assert_eq!(config.chunk_overlap, 16);
        assert_eq!(config.vector_top_k, 8);
        assert_eq!(config.graph_depth, 4);
        assert_eq!(config.embedding_dim, 256);
    }

    #[test]
    fn retrieval_mode_equality() {
        assert_eq!(RetrievalMode::Hybrid, RetrievalMode::Hybrid);
        assert_eq!(RetrievalMode::VectorOnly, RetrievalMode::VectorOnly);
        assert_eq!(RetrievalMode::GraphOnly, RetrievalMode::GraphOnly);
        assert_ne!(RetrievalMode::Hybrid, RetrievalMode::VectorOnly);
    }

    #[tokio::test]
    async fn retrieve_from_empty_index_returns_empty() {
        let rag = LightRAGRetriever::with_local(LightRAGConfig::default());
        assert!(rag.is_empty());

        let results = rag
            .retrieve("test query", 5, RetrievalMode::Hybrid)
            .await
            .unwrap();

        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn retrieve_with_vector_only_mode() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig {
            chunk_size: 8,
            ..Default::default()
        });

        rag.ingest(
            "doc1",
            "Machine learning is a subset of artificial intelligence",
        )
        .await
        .unwrap();
        rag.ingest("doc2", "Cooking recipes for healthy meals")
            .await
            .unwrap();

        let results = rag
            .retrieve("AI and machine learning", 2, RetrievalMode::VectorOnly)
            .await
            .unwrap();

        assert!(!results.is_empty());
    }

    #[tokio::test]
    async fn retrieve_with_graph_only_mode() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig {
            chunk_size: 8,
            ..Default::default()
        });

        rag.ingest("doc1", "EntityA collaborates with EntityB on Rust projects")
            .await
            .unwrap();

        let results = rag
            .retrieve("EntityA", 2, RetrievalMode::GraphOnly)
            .await
            .unwrap();

        assert!(!results.is_empty());
    }

    #[tokio::test]
    async fn lightrag_len_and_is_empty() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig {
            chunk_size: 4,
            chunk_overlap: 0,
            ..Default::default()
        });

        assert!(rag.is_empty());
        assert_eq!(rag.len(), 0);

        rag.ingest("doc", "one two three four").await.unwrap();

        assert!(!rag.is_empty());
        assert!(!rag.is_empty());
    }

    #[test]
    fn retrieval_result_construction() {
        let chunk = Chunk::new("test text".to_string(), 0, 2, "source");
        let result = RetrievalResult {
            chunk,
            score: 0.95,
            matched_entities: vec!["entity1".to_string()],
            related_entities: vec!["entity2".to_string(), "entity3".to_string()],
        };

        assert_eq!(result.chunk.text, "test text");
        assert!((result.score - 0.95).abs() < 0.001);
        assert_eq!(result.matched_entities.len(), 1);
        assert_eq!(result.related_entities.len(), 2);
    }

    #[tokio::test]
    async fn ingest_documents_empty_vec_returns_zero() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());

        let count = rag.ingest_documents(&[]).await.unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn retrieve_respects_limit() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig {
            chunk_size: 2,
            chunk_overlap: 0,
            ..Default::default()
        });

        // Ingest text that creates multiple chunks
        rag.ingest("doc", "alpha beta gamma delta epsilon zeta eta theta")
            .await
            .unwrap();

        let results = rag
            .retrieve("alpha", 2, RetrievalMode::Hybrid)
            .await
            .unwrap();

        assert!(results.len() <= 2);
    }

    #[test]
    fn cosine_similarity_mismatched_lengths() {
        assert_eq!(cosine_similarity(&[1.0, 2.0, 3.0], &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn normalize_zero_vector() {
        let mut vec = vec![0.0, 0.0, 0.0];
        normalize(&mut vec);
        // Should remain all zeros without panicking
        assert!(vec.iter().all(|&v| v == 0.0));
    }

    #[tokio::test]
    async fn retrieval_result_clone() {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig {
            chunk_size: 8,
            ..Default::default()
        });

        rag.ingest("doc", "Rust is a systems programming language")
            .await
            .unwrap();

        let results = rag
            .retrieve("Rust programming", 1, RetrievalMode::Hybrid)
            .await
            .unwrap();

        if let Some(result) = results.first() {
            let cloned = result.clone();
            assert_eq!(result.chunk.text, cloned.chunk.text);
            assert_eq!(result.score, cloned.score);
        }
    }

    #[tokio::test]
    async fn open_rejects_already_open_or_non_empty_retriever_and_validates_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rag.sqlite3");
        let rag = LightRAGRetriever::with_local(LightRAGConfig::default())
            .open(&path, true)
            .await
            .unwrap();
        assert!(rag
            .backend
            .validate_vector(&vec![0.0; rag.backend.dimension() - 1])
            .is_err());
        assert!(rag
            .backend
            .validate_vector(&vec![f32::NAN; rag.backend.dimension()])
            .is_err());
        let err = rag.open(&path, false).await.err().unwrap();
        assert!(err.to_string().contains("open a fresh retriever"));

        let mut non_empty = LightRAGRetriever::with_local(LightRAGConfig::default());
        non_empty.ingest("doc", "hello world").await.unwrap();
        assert!(non_empty
            .open(dir.path().join("other.sqlite3"), true)
            .await
            .is_err());
    }
}

#[cfg(test)]
mod measurements {
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    async fn test_local_index_workload() -> Result<()> {
        let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());
        let mut docs: Vec<_> = (0..500)
            .map(|id| {
                (
                    format!("tg:1:-3:{id}"),
                    format!(
                        "Project{} moves to Rust with Team{} at 14:00 in Berlin",
                        id % 25,
                        id % 11
                    ),
                )
            })
            .collect();
        for step in ["initial", "unchanged", "edit"] {
            if step == "edit" {
                docs[42].1.push_str(" in June");
            }
            let start = Instant::now();
            rag.ingest_documents(&docs).await?;
            eprintln!("{step}: {:?}, {} chunks", start.elapsed(), rag.len());
            assert_eq!(rag.len(), docs.len());
        }
        let query = "Project17 moves to Rust";
        for mode in [RetrievalMode::VectorOnly, RetrievalMode::Hybrid] {
            let start = Instant::now();
            for _ in 0..10 {
                let hits = rag.retrieve(query, 5, mode).await?;
                assert_eq!(hits.len(), 5);
                assert!(hits[0].chunk.text.contains("Project17"));
            }
            eprintln!("{mode:?}: {:?} per query", start.elapsed() / 10);
        }
        Ok(())
    }
}
