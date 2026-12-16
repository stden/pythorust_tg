# Telegram archives and indexes

## Choose a workflow

- `load_messages_to_db` updates the MySQL message archive. `export_chats_mysql` and `export_chats_to_mysql` update chat metadata. The loader accepts a signed `--chat-id` or the legacy bare ID. Prefer signed IDs to distinguish group and channel numbers.
- `index_messages index` reads Telegram directly. It requires each selected destination. Set `QDRANT_URL` to the gRPC endpoint (default `http://localhost:6334`) and configure `NEO4J_URI`, `NEO4J_USER` and `NEO4J_PASSWORD`. Use `--no-vector` for Neo4j alone or `--no-graph` for Qdrant alone. `--no-embeddings` requires all requested vectors to be cached. These commands use the default `remote-index` feature.
- `lightrag --index` reads the MySQL archive into a reusable local SQLite file. Set `DATABASE_URL` or `MYSQL_HOST`, `MYSQL_PORT`, `MYSQL_DATABASE`, `MYSQL_USER` and `MYSQL_PASSWORD`. The chat title saved by the loader suffices if no chat metadata was exported.

Use a private directory for indexes. They contain message text and sender information in cleartext. For an offline embedding backend, use the same path and `--local` on both invocations.

```sh
lightrag --index --limit 3000 --local --index-path ./lightrag.sqlite3
lightrag --query 'Berlin Rust' --mode hybrid --local --index-path ./lightrag.sqlite3
```

The path also defaults to `LIGHTRAG_INDEX_PATH` or `lightrag.sqlite3`. With `OPENAI_API_KEY` configured, omitting `--local` selects OpenAI and sends embedding inputs to that provider. A query opens the snapshot read-only and needs no MySQL connection. Vector and hybrid modes embed only the query. Graph mode makes no embedding requests. A missing index or an incompatible backend, model, dimension, chunk size, overlap or preprocessing version causes an error. Rebuild into a **new file** before switching spaces.

## Identity and migration

The canonical message key is `tg:{account}:{dialog}:{message}` with the authenticated Telegram account and signed Bot API dialog ID in decimal. Remote stores use UUIDv5 in the URL namespace over UTF-8 `pythorust:v2:{key}`. Account zero is reserved for unscoped library calls. LightRAG stores the key directly. A chunk ID is UUIDv5 over the big-endian unsigned 64-bit starting word offset, in a UUIDv5 namespace derived from the URL namespace and UTF-8 document key. The SHA-256 content fingerprint and Telegram edit time (or original sent time) are separate from identity.

1. Back up the SQL database and retain the original graph and vector indexes. Apply [005_telegram_archive.sql](../migrations/005_telegram_archive.sql) or run a loader or exporter to initialize both v2 tables. MySQL DDL can commit independently. Rerun the idempotent migration after fixing a partially applied setup.
2. Reload the required history for each authenticated account. Legacy unscoped tables cannot reliably determine the account or peer type. Keep ambiguous records for review, and backfill manually only with verified account and signed peer mappings. Old binaries continue to use their old tables. There is no dual write.
3. Rebuild Qdrant `telegram_messages_v2` and Neo4j `TgMessageV2`, `TgUserV2`, `TgChatV2` using the indexer. Build a fresh LightRAG file using the [SQLite migration](../migrations/sqlite/002_lightrag.sql) applied by `--index`. Compare sampled messages, counts, replies and queries before switching readers together. To roll back, restore the former binaries and snapshot paths. Preserve newer writes for replay.

## Progress and retry

| Destination | Durable checkpoint and retry |
| --- | --- |
| MySQL | One acknowledged autocommit per composite primary key. Unknown counters stay NULL or preserve earlier values. Observed zero replaces an older count. Observation time in microseconds guards volatile statistics and the source version guards content. |
| Qdrant | Read stable IDs in batches of 100. Reuse matching points and their vectors for metadata edits. New points require a completed waited write. The payload identifies OpenAI `text-embedding-3-small`, 1536 dimensions and `trim-utf8-8000-v1`. Search filters on this space. |
| Neo4j | A committed transaction covers up to 100 messages. Two parameterized `UNWIND` statements merge changed records and repair reply edges. An indexed pending target UUID reconnects a child when its parent arrives later. |
| LightRAG | Prepare embeddings before starting the transaction. Commit complete document rows containing all vectors, entities and relations. A generation check rejects stale writers. Reopen and retry. The default batch size is 48 documents. |

Rerun the same input window after a failure, widening the limit if the history advanced. Each destination checks its own committed records. A crash before a write is confirmed can require another embedding request. There is no cross-database transaction. The indexer retains earlier acknowledged counts in `IndexFailure`, tries independent destinations, and exits nonzero for required failures. The CLI reports MySQL progress even if a later read fails. Prometheus exports `telegram_index_pending`, `telegram_index_rows_total` and `telegram_index_duration_seconds` in the process registry.

Absence from a page never deletes a document. MySQL-derived LightRAG processes explicit edits that make text ineligible as empty replacements. For deletions unavailable from Telegram history or missed edits, reconcile against a verified complete source by building a replacement index and comparing before cutover. Use a single importer per account and destination. Concurrent remote read/modify/write cycles are not serialized across independent installations.

LightRAG favors small corpora. Its vectors and graph metadata belong to the same atomic document version, unlike the independent full-message Qdrant collection. Reopening loads all chunks into memory. Vector mode bypasses graph construction. Hybrid scoring examines all chunks so graph boosts can change the winners. Partial selection keeps only the best K results and breaks ties by UUID. Use `index_messages search` for remote vector search at larger scale.

## Verification and measurements

The disposable service tests require isolated empty databases. Set `TEST_INDEX_MYSQL_URL`, `TEST_INDEX_QDRANT_URL` (gRPC), `TEST_INDEX_NEO4J_URI` and optionally `TEST_INDEX_NEO4J_PASSWORD`. The checks write and remove test data. They passed locally with MariaDB, Qdrant 1.13.0 and Neo4j Community 5.26.0.

```sh
cargo test --locked --no-default-features --features remote-index --lib -- \
  analysis::archive analysis::graph_db analysis::vector_db --include-ignored
cargo test --locked --no-default-features --lib test_local_index_workload -- --nocapture
```

Local timing medians in milliseconds from five alternating runs of the above workload, before and after the indexing changes. Baseline LightRAG sources at `f36885c` are identical to `0f07a75`. The baseline used the same measurement loop without the new count and ranking assertions. Rust 1.100.1, Linux x86-64, Core i9-13900, shared host, unoptimized test profile with debug info and incremental compilation disabled, mold linker, warm build artifacts. Each run starts with an empty in-memory index, 500 deterministic one-chunk documents and local embeddings. The second pass repeats all documents and the third changes document 42. Each query timing averages ten top-five searches, including first-use graph preparation. No SQL, disk persistence or provider latency is included.

| Workload | Before, ms | Working tree, ms |
| --- | ---: | ---: |
| Initial import | 18.53 | 33.82 |
| Unchanged import | 17.96 | 1.63 |
| One edit | 18.93 | 1.70 |
| Vector query | 64.73 | 1.23 |
| Hybrid query | 61.23 | 2.99 |

The initial import regressed in this run. The old implementation retained 500, 1000 and 1500 chunks across the three passes. The new implementation retained 500 throughout. Query measurements therefore include both the effect of removing duplicates and the retrieval changes. In a separate CLI check with two MariaDB rows, three launches produced 2, 0 and 1 new embeddings. A fourth launch queried the saved file with MySQL deliberately unavailable.
