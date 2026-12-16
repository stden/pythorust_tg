//! LightRAG pipeline benchmarks: ingestion, retrieval and graph neighbour lookup.
//!
//! Documents are built with the same `format_document`/`format_source` helpers the
//! `lightrag` command uses, so chunk and entity shapes match production.
//! Embeddings use the local (offline) backend: no network, no env vars.

use chrono::{DateTime, NaiveDateTime};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use std::hint::black_box;
use telegram_reader::commands::lightrag::{
    format_document, format_source, RagMessage, DEFAULT_BATCH_SIZE, DEFAULT_LIMIT,
};
use telegram_reader::lightrag::{
    Entity, KnowledgeGraph, LightRAGConfig, LightRAGRetriever, Relation, RetrievalMode,
};
use tokio::runtime::Runtime;
use uuid::Uuid;

/// Corpus sizes in messages; the largest is the `lightrag` command default.
const DOC_COUNTS: [usize; 3] = [100, 1_000, DEFAULT_LIMIT];
/// Retain the original retrieval corpus sizes for comparison.
const RETRIEVE_DOC_COUNTS: [usize; 3] = [100, 500, 1_000];
/// Results requested per query (the `lightrag` binary default).
const RESULTS_PER_QUERY: usize = 5;
const QUERY: &str = "Что Ivan говорил про релиз Pythorust и миграцию на Qdrant?";

const CHATS: [&str; 4] = [
    "Rust Moscow",
    "Telegram Bots",
    "LightRAG Lab",
    "DevOps Chat",
];
const SENDERS: [&str; 8] = [
    "Ivan", "Maria", "Oleg", "Anna", "Dmitry", "Elena", "Sergey", "Olga",
];
const PROJECTS: [&str; 6] = [
    "Pythorust",
    "Qdrant",
    "Neo4j",
    "Grammers",
    "Tokio",
    "Kubernetes",
];
const TEMPLATES: [&str; 6] = [
    "Обсуждаем релиз {project} на следующей неделе, {sender} готовит демо и чеклист миграции",
    "Кто идёт на митап #rust в Berlin? Начало в 19:00, {sender} принесёт пиццу",
    "{sender} поделился статьёй про LightRAG, графы знаний и интеграцию с {project}",
    "После обновления {project} latency упала до 120ms, спасибо @devops_team за помощь",
    "Подскажите, как настроить {project} в Docker Compose, у меня падает healthcheck",
    "Итоги недели: {project} v2 в проде, {sender} закрыл 15 задач, следующий шаг Neo4j",
];

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("failed to build tokio runtime")
}

fn sample_message(i: usize) -> RagMessage {
    let sender = SENDERS[i % SENDERS.len()];
    let text = TEMPLATES[i % TEMPLATES.len()]
        .replace("{project}", PROJECTS[(i / 3) % PROJECTS.len()])
        .replace("{sender}", SENDERS[(i / 5) % SENDERS.len()]);
    let date: NaiveDateTime = DateTime::from_timestamp(1_700_000_000 + i as i64 * 977, 0)
        .expect("valid timestamp")
        .naive_utc();

    RagMessage {
        account_id: 1,
        chat_id: -((i % CHATS.len()) as i64 + 1),
        source_version: date.and_utc().timestamp(),
        message_id: i as i64,
        chat_title: CHATS[i % CHATS.len()].to_string(),
        sender_name: Some(sender.to_string()),
        message_text: text,
        date,
        reactions_count: Some((i % 7) as u32),
        reactions_raw: i.is_multiple_of(3).then(|| "👍 3, 🔥 2".to_string()),
        views: Some(100 + (i % 50) as u32),
        forwards: Some((i % 4) as u32),
        reply_to_msg_id: i.is_multiple_of(2).then_some(i as i64 - 1),
    }
}

/// Source/document pairs exactly as `build_retriever` produces them.
fn documents(count: usize) -> Vec<(String, String)> {
    (0..count)
        .map(sample_message)
        .map(|msg| (format_source(&msg), format_document(&msg)))
        .collect()
}

async fn ingest(docs: &[(String, String)]) -> LightRAGRetriever {
    let mut rag = LightRAGRetriever::with_local(LightRAGConfig::default());
    for batch in docs.chunks(DEFAULT_BATCH_SIZE) {
        rag.ingest_documents(batch)
            .await
            .expect("local ingestion must not fail");
    }
    rag
}

/// Chunking + entity extraction + graph update + local embedding for a whole corpus.
fn ingest_benchmark(c: &mut Criterion) {
    let rt = runtime();
    let mut group = c.benchmark_group("lightrag_ingest");
    group.sample_size(20);

    for count in DOC_COUNTS {
        let docs = documents(count);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &docs, |b, docs| {
            // Criterion drops the returned retriever outside the measured time.
            b.iter_with_large_drop(|| rt.block_on(ingest(black_box(docs))));
        });
    }
    group.finish();
}

/// One query against a pre-built index, using each strategy.
fn retrieve_benchmark(c: &mut Criterion) {
    let rt = runtime();
    let mut group = c.benchmark_group("lightrag_retrieve");
    group.sample_size(10);

    let modes = [
        ("hybrid", RetrievalMode::Hybrid),
        ("vector_only", RetrievalMode::VectorOnly),
        ("graph_only", RetrievalMode::GraphOnly),
    ];

    for count in RETRIEVE_DOC_COUNTS {
        let rag = rt.block_on(ingest(&documents(count)));
        group.throughput(Throughput::Elements(rag.len() as u64));
        for (mode_name, mode) in modes {
            group.bench_with_input(BenchmarkId::new(mode_name, count), &rag, |b, rag| {
                b.iter(|| {
                    let results = rt
                        .block_on(rag.retrieve(black_box(QUERY), RESULTS_PER_QUERY, mode))
                        .expect("local retrieval must not fail");
                    black_box(results.len())
                });
            });
        }
    }
    group.finish();
}

fn entity(index: usize, chunk_id: Uuid) -> Entity {
    let name = format!("Entity{index}");
    Entity {
        normalized: name.to_lowercase(),
        name,
        chunk_id,
        position: index,
    }
}

/// Graph with exactly `edge_count` distinct edges: each node links to its next 4 nodes.
fn graph_with_edges(edge_count: usize) -> KnowledgeGraph {
    let node_count = edge_count / 4;
    let chunk_id = Uuid::nil();
    let entities: Vec<Entity> = (0..node_count).map(|i| entity(i, chunk_id)).collect();
    let relations: Vec<Relation> = (0..edge_count)
        .map(|i| {
            let from = i % node_count;
            let to = (from + 1 + i / node_count) % node_count;
            Relation {
                from: entities[from].normalized.clone(),
                to: entities[to].normalized.clone(),
                relation_type: "co_occurs".to_string(),
                weight: 1.0,
            }
        })
        .collect();

    let mut graph = KnowledgeGraph::new();
    graph.add_entities(&entities);
    graph.add_relations(&relations);
    graph
}

/// Per-chunk graph lookup done by `retrieve` (8 entities, `graph_depth` = 4).
fn graph_neighbors_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("lightrag_graph_neighbors");
    let top_k = LightRAGConfig::default().graph_depth;
    let chunk_entities: Vec<Entity> = (0..8).map(|i| entity(i * 3, Uuid::nil())).collect();

    for edge_count in [1_000, 10_000, 100_000] {
        let graph = graph_with_edges(edge_count);
        group.throughput(Throughput::Elements(edge_count as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(edge_count),
            &graph,
            |b, graph| {
                b.iter(|| graph.neighbors_for_entities(black_box(&chunk_entities), top_k));
            },
        );
    }
    group.finish();
}

criterion_group!(
    lightrag,
    ingest_benchmark,
    retrieve_benchmark,
    graph_neighbors_benchmark
);
criterion_main!(lightrag);
