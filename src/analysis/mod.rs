//! Message analysis module
//!
//! Provides tools for:
//! - Generating embeddings for messages using OpenAI
//! - Storing messages in vector database (Qdrant)
//! - Building relationship graphs in Neo4j

pub mod archive;
pub mod embeddings;
#[cfg(feature = "remote-index")]
pub mod graph_db;
pub(crate) mod metrics;
pub mod models;
#[cfg(feature = "remote-index")]
pub mod vector_db;

pub use embeddings::EmbeddingService;
#[cfg(feature = "remote-index")]
pub use graph_db::GraphStore;
pub use models::{AnalyzedMessage, MessageRelation, UserNode};
#[cfg(feature = "remote-index")]
pub use vector_db::VectorStore;
