//! Message analysis module
//!
//! Provides tools for:
//! - Generating embeddings for messages using OpenAI
//! - Storing messages in vector database (Qdrant)
//! - Building relationship graphs in Neo4j

pub mod embeddings;
pub mod graph_db;
pub mod models;
pub mod vector_db;

pub use embeddings::EmbeddingService;
pub use graph_db::GraphStore;
pub use models::{AnalyzedMessage, MessageRelation, UserNode};
pub use vector_db::VectorStore;

/// Run cleanup even when a database assertion panics. Preserve the panic payload.
#[cfg(test)]
async fn with_cleanup<T, E: Into<anyhow::Error>>(
    check: impl std::future::Future<Output = anyhow::Result<()>>,
    cleanup: impl std::future::Future<Output = Result<T, E>>,
) -> anyhow::Result<()> {
    use futures::FutureExt;
    use std::panic::{resume_unwind, AssertUnwindSafe};

    let outcome = AssertUnwindSafe(check).catch_unwind().await;
    cleanup.await.map_err(Into::into)?;
    match outcome {
        Ok(result) => result,
        Err(payload) => resume_unwind(payload),
    }
}

#[tokio::test]
async fn database_cleanup_errors_are_reported_after_successful_checks() {
    let check = std::future::ready(Ok(()));
    let cleanup = std::future::ready(std::io::Result::<()>::Err(
        std::io::ErrorKind::PermissionDenied.into(),
    ));
    let error = with_cleanup(check, cleanup).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

#[tokio::test]
async fn database_cleanup_runs_whether_assertions_pass_or_fail() {
    use futures::FutureExt;
    use std::panic::AssertUnwindSafe;

    for pass in [true, false] {
        let mut cleaned = false;
        let check = async {
            assert!(pass, "failed database assertion");
            Ok(())
        };
        let cleanup = async {
            cleaned = true;
            anyhow::Ok(())
        };
        let outcome = AssertUnwindSafe(with_cleanup(check, cleanup))
            .catch_unwind()
            .await;
        assert!(cleaned);
        if pass {
            outcome.unwrap().unwrap();
        } else {
            let payload = outcome.unwrap_err();
            assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"failed database assertion")
            );
        }
    }
}

/// Only explicit loopback endpoints are valid for disposable test databases.
#[cfg(test)]
fn local_endpoint(url: &str, scheme: &str) -> anyhow::Result<()> {
    let address = url
        .strip_prefix(scheme)
        .and_then(|rest| rest.strip_prefix("://"))
        .ok_or_else(|| anyhow::anyhow!("Expected a {scheme} URL for the local test database"))?
        .parse::<std::net::SocketAddr>()?;
    anyhow::ensure!(
        address.ip().is_loopback() && address.port() != 0,
        "Expected a loopback IP and explicit port for the test database"
    );
    Ok(())
}

#[test]
fn test_local_endpoint_rejects_nonlocal_or_ambiguous_urls() {
    assert!(local_endpoint("bolt://127.0.0.1:7687", "bolt").is_ok());
    assert!(local_endpoint("http://[::1]:6334", "http").is_ok());
    for url in [
        "bolt://192.0.2.1:7687",
        "bolt://127.0.0.1:7687@example.org:7687",
        "bolt://127.0.0.1:0",
        "http://127.0.0.1:7687",
    ] {
        assert!(local_endpoint(url, "bolt").is_err(), "{url}");
    }
}
