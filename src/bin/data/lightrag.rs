//! Rust port of `analyze_with_lightrag.py`.
//!
//! Update the persistent LightRAG index from MySQL or query a saved snapshot.

use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use telegram_reader::commands::lightrag::{
    index_messages, load_messages, mode_from_str, DEFAULT_BATCH_SIZE, DEFAULT_LIMIT,
};
use telegram_reader::lightrag::{LightRAGConfig, LightRAGRetriever, RetrievalResult};

#[derive(Parser)]
#[command(name = "lightrag")]
#[command(about = "Graph RAG over Telegram messages stored in MySQL")]
struct Cli {
    /// Update the persistent index from MySQL
    #[arg(long)]
    index: bool,

    /// Choose a separate file for each embedding space.
    #[arg(long, env = "LIGHTRAG_INDEX_PATH", default_value = "lightrag.sqlite3")]
    index_path: std::path::PathBuf,

    /// Force the offline embedding backend even when an OpenAI key is available.
    #[arg(long)]
    local: bool,

    /// Search an existing index, optionally after updating it
    #[arg(long)]
    query: Option<String>,

    /// Max messages to load from MySQL
    #[arg(long, default_value_t = DEFAULT_LIMIT)]
    limit: usize,

    /// How many LightRAG results to display
    #[arg(long, default_value_t = 5)]
    results: usize,

    /// Retrieval mode: hybrid | vector | graph | naive | local | global
    #[arg(long, default_value = "hybrid")]
    mode: String,

    /// Documents per embedding batch (smaller = more API calls, larger = heavier requests)
    #[arg(long, default_value_t = DEFAULT_BATCH_SIZE)]
    batch_size: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::from_default_env().add_directive("telegram_reader=info".parse()?),
        )
        .init();

    let cli = Cli::parse();
    if !cli.index && cli.query.is_none() {
        println!(
            "Nothing to do: pass --index to build the RAG index and/or --query <text> to search"
        );
        return Ok(());
    }

    let retrieval_mode = mode_from_str(&cli.mode);

    let config = LightRAGConfig::default();
    let mut rag = if cli.local {
        LightRAGRetriever::with_local(config)
    } else {
        LightRAGRetriever::new(config)
    }
    .open(&cli.index_path, cli.index)
    .await?;
    if cli.index {
        let messages = load_messages(cli.limit).await?;
        if messages.is_empty() {
            warn!("No matching messages. Existing documents were retained.");
        }
        let embedded = index_messages(&mut rag, &messages, cli.batch_size).await?;
        println!(
            "Processed {} messages, {} new embeddings, {} total chunks",
            messages.len(),
            embedded,
            rag.len()
        );
    }

    if let Some(query) = cli.query {
        info!(
            "Running query '{}' with mode {:?} (top {})",
            query, retrieval_mode, cli.results
        );
        let results = rag.retrieve(&query, cli.results, retrieval_mode).await?;
        print_results(&query, &results);
    }

    Ok(())
}

fn print_results(query: &str, results: &[RetrievalResult]) {
    println!("\n=== LightRAG results for '{}' ===\n", query);

    if results.is_empty() {
        println!("No results found.");
        return;
    }

    for (idx, res) in results.iter().enumerate() {
        println!(
            "{}. score: {:.3} | source: {}",
            idx + 1,
            res.score,
            res.chunk.source
        );

        println!("   {}", truncate(&res.chunk.text.replace('\n', " "), 240));

        if !res.matched_entities.is_empty() {
            println!("   matched entities: {}", res.matched_entities.join(", "));
        }

        if !res.related_entities.is_empty() {
            println!("   related entities: {}", res.related_entities.join(", "));
        }

        println!();
    }
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        format!("{}...", telegram_reader::text::prefix_bytes(s, max_len))
    }
}
