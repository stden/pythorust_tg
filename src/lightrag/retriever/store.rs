//! Atomic, small-corpus index snapshots. Embeddings are prepared before BEGIN.
use super::{IndexedDocument, LightRAGRetriever};
use anyhow::{ensure, Context, Result};
use libsql::{params, Builder, Connection, TransactionBehavior};
use std::collections::BTreeMap;
use std::path::Path;

pub(super) struct Store {
    conn: Connection,
    generation: i64,
}

impl LightRAGRetriever {
    /// Open a compatible persistent index. Query-only callers must not create one.
    pub async fn open(mut self, path: impl AsRef<Path>, create: bool) -> Result<Self> {
        ensure!(
            self.store.is_none() && self.index.is_empty(),
            "open a fresh retriever"
        );
        ensure!(
            create || path.as_ref().is_file(),
            "LightRAG index missing, run --index first"
        );
        let mut builder = Builder::new_local(path);
        if !create {
            builder = builder.flags(libsql::OpenFlags::SQLITE_OPEN_READ_ONLY);
        }
        let db = builder.build().await?;
        let conn = db.connect()?;
        conn.busy_timeout(std::time::Duration::from_secs(3))?;
        let expected = format!(
            "v1:{}:dim={}:words={}:overlap={}:entities=v1",
            self.backend.space(),
            self.backend.dimension(),
            self.config.chunk_size,
            self.config.chunk_overlap
        );
        if create {
            conn.execute_transactional_batch(include_str!(
                "../../../migrations/sqlite/002_lightrag.sql"
            ))
            .await?;
            conn.execute(
                "INSERT OR IGNORE INTO rag_manifest(id,space) VALUES(1,?)",
                [expected.as_str()],
            )
            .await?;
        }
        let tx = conn.transaction().await?;
        let row = tx
            .query("SELECT space,generation FROM rag_manifest WHERE id=1", ())
            .await?
            .next()
            .await?
            .context("missing LightRAG manifest")?;
        let actual: String = row.get(0)?;
        ensure!(expected==actual, "incompatible LightRAG embedding space: stored {actual}, requested {expected}. Select the original backend or rebuild at a different --index-path");
        let generation = row.get(1)?;
        let mut rows = tx
            .query(
                "SELECT document_key,source_version,content_hash,chunks FROM rag_documents",
                (),
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let key: String = row.get(0)?;
            let doc = IndexedDocument {
                version: row.get(1)?,
                hash: row.get(2)?,
                chunks: serde_json::from_str(&row.get::<String>(3)?)
                    .context("invalid stored chunks")?,
            };
            for entry in &doc.chunks {
                self.backend.validate_vector(&entry.embedding)?;
            }
            self.index.insert(key, doc);
        }
        drop(rows);
        tx.commit().await?;
        self.store = Some(Store { conn, generation });
        Ok(self)
    }
}

impl Store {
    pub(super) async fn save(&mut self, changed: &BTreeMap<String, IndexedDocument>) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;
        let n = tx
            .execute(
                "UPDATE rag_manifest SET generation=generation+1 WHERE id=1 AND generation=?",
                [self.generation],
            )
            .await?;
        ensure!(
            n == 1,
            "concurrent LightRAG writer, reopen the index and retry"
        );
        for (key, doc) in changed {
            tx.execute("INSERT INTO rag_documents(document_key,source_version,content_hash,chunks)
                VALUES(?,?,?,?) ON CONFLICT(document_key) DO UPDATE SET
                source_version=excluded.source_version,content_hash=excluded.content_hash,chunks=excluded.chunks",
                params![key.as_str(),doc.version,doc.hash.as_str(),serde_json::to_string(&doc.chunks)?]).await?;
        }
        tx.commit().await?;
        self.generation += 1;
        Ok(())
    }
}
