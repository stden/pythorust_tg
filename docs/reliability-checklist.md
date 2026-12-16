# Reliability implementation and verification, 2026-12-14

## 1. Changes and acceptance checklist

- [x] Reject malformed or empty privileged allowlists before handlers run.
  Exercise literal log filters, argument boundaries, child cancellation,
  process group termination, reaping and duplicate restart attempts.
- [x] Keep session locks through client and runner lifetimes. Exercise
  equivalent paths, separate processes, failure, explicit release and drop.
- [x] Separate UTF-8 bytes, scalar and Telegram UTF-16 limits. Cover mixed
  languages, exact boundaries, empty input and the byte 8000 regression.
- [x] Persist dialog cursors and accepted events. Test independent histories,
  bursts, duplicates, edits, failed SQL writes, restart and offset advancement.
- [x] Persist responses and remote receipts. Test competing workers, expired
  owners, retry limits, ordering, interrupted sends and manual reconciliation.
- [x] Scope shared sales and credit history by account, chat, user and
  session. Test repeated migrations, existing rows and current input once.
- [x] Use stable IDs and resumable writes. Check edits, statistics, missing
  parents, destination failure and reuse of persisted LightRAG data.
- [x] Isolate dependencies and exercise installed Python, MCP and executable
  behavior. Check missing, skipped, failed and cancelled jobs in CI.
- [x] Document deployment, recovery, measurement scope and open limitations.

## 2. Baseline and confirmed findings

The supplied audit referenced `1eccf42`. Inspection began on clean main at
`f36885c52aa49022ca6483967f26269a29b90878`. During this work another
process moved main and origin/main to `0f07a7554de2b617ef69052bfa3de29f2cae888f`.
Both snapshots have Git tree `aebd40fa05bf3c65e4f1ffc23c10302167a2fa12`.
The original coverage work remains separate in the detached coverage worktree.

The global newest-only scan, premature acknowledgement risk, unstable lock
path, permissive authorization, shell interpolation, repeated current input,
unscoped history, changing index identities and ephemeral retrieval were
present. Failure tests also exposed a lock held by a duplicate descriptor,
a metrics test that relied on immediate port reuse, and an aggregate status
that accepted missing checks. The old Python tests copied application logic
or injected missing modules. MCP failed on a missing helper and Behave
failed importing a removed consultant module.

The earlier grammers upgrade failure was already fixed. The workflow path
filter was gone, the shared bot tables already included `bot_users`, and the
Criterion serialization target already had its own harness setting. The
remaining duplicate experiment DDL now comes from migration 002. See the
[hosted job evidence](github-actions-performance.md) for what actually ran
before these edits. There was no hosted run of the new workflow.

## 3. Components and dependencies

The CLI and 52 standalone binaries retain their names. The root package
composes clients and pools, handlers, migrations, runtime supervision and
adapters. `telegram-core` has no runtime dependencies. It owns message,
event and conversation identity and text boundaries. `telegram-queue` owns
the SQLite scheduler, retry and delivery protocol. It takes asynchronous
work and send functions. Its tests use libsql without Telegram or MySQL.

`cargo tree --locked -p telegram_reader --no-default-features -e normal --depth 1`
and the individual feature variants showed that `python` adds PyO3,
`kubernetes` adds kube and k8s-openapi, and `remote-index` adds Qdrant and
Neo4j. Defaults retain all three. Maturin enables Python alone. Basic list
and export commands need no database or LLM credentials. The root library
still includes the shared Telegram, HTTP, LLM and MySQL stacks.

The locked graph includes grammers 0.12.0, teloxide 0.17.0, async-openai
0.43, mysql_async 0.37.1, libsql 0.10.0, PyO3 0.30.1, qdrant-client 1.20
and neo4rs 0.8.1. UUIDv5 uses the lockfile's sha1_smol dependency.

## 4. Message processing and recovery

Autoanswer and Linear reconcile accessible MTProto history per signed dialog
at startup, on notifications and periodically. The initial activation time
avoids answering old archives. A cursor and its event commit together. Sales
and Credit poll the Bot API and advance their offset only after persistence.
Redelivery reuses the service, account, dialog and message identity. Bots
record edits separately and skip automatic repeat replies.

One persistent host supports four active chats per consumer. Within a chat,
the oldest unfinished job goes first. A 120 s work deadline fits within a
180 s lease. The owner token prevents stale updates. Retries reuse persisted
answers and confirmed actions. Exhaustion after eight failed attempts allows
later work. A lost send confirmation blocks that chat pending operator review.
Use [resolve-delivery](recovery.md) with evidence of a receipt or a verified
non-send. A crash before saving model output may repeat a provider call.
Remote delivery cannot be guaranteed exactly once.

## 5. Migration and compatibility

1. Stop all older session clients, pollers and scheduled tasks. Back up
   sessions, SQL, SQLite files with WAL state, and indexes. Use one canonical
   session path and leave the persistent sidecar in place. Configure positive
   Telegram user IDs for privileged bots and share a private `OPS_STATE_DIR`.
   [Ownership](ownership.md) covers legacy locks, shell templates and pending
   restart receipts.
2. Set an absolute `TELEGRAM_QUEUE_FILE` on persistent local storage.
   The four consumers bootstrap SQLite 001. Apply MySQL 002 for Community
   and 002 then 003 for Sales and Credit. Keep ambiguous history for review
   outside LLM context. See [recovery](recovery.md) for shutdown and rollback.
3. Apply MySQL 005 and reload the archive with verified account and signed
   peer identities. Rebuild the v2 graph and vector data beside the originals.
   Build the LightRAG SQLite 002 snapshot at a new `LIGHTRAG_INDEX_PATH`.
   Compare samples and counts before cutover. Use Qdrant gRPC, normally 6334.
   Retain old indexes and preserve newer writes if rolling back. MySQL DDL
   may partially commit. Fix the failure and rerun the idempotent migrations.
   [Indexing](indexing.md) details compatibility and checkpoint semantics.
4. Rebuild the Python package for the new native adapter. Use a Rust session
   for the MCP server. [Python contracts](python-contract.md) describe the
   supported entry points and offline fixtures.

## 6. Verification

The exact [Rust and CI commands](github-actions-performance.md),
[wheel and behavior checks](python-contract.md) and [index contracts](indexing.md)
are reproducible with disposable resources. Counts from overlapping suites
are reported separately.

| Check | Result |
| --- | --- |
| rustfmt, workspace all-feature all-target Clippy, actionlint, diff whitespace | Passed with the four existing Clippy exceptions |
| Core and queue | 3 and 16 passed independently |
| Workspace nextest | 1,328 passed, 0 failed, 11 skipped, 3.376 s test execution |
| Rust library repeatability | Five consecutive parallel runs each passed 1,238 and ignored 6 after the descriptor fix |
| Doctests | Ran for all three packages, 0 examples collected |
| SQL contracts | 4 passed on disposable MariaDB 11.8.6, including both bot handlers with loopback HTTP |
| Remote index contracts | Qdrant 1.13.0 and Neo4j Community 5.26.0 passed in a focused 247-test run |
| LLVM coverage | 1,279 passed, 8 skipped, 25,851 of 33,710 Rust lines covered (76.69%). Core 100%, queue 99.44% |
| Packaging | Frozen uv environment, Maturin 1.16.0 locked Linux abi3 wheel, clean install, dependency check, isolated API smoke and sdist build passed |
| Python 3.15.2 | 88 pytest tests passed, including installed MCP stdio. Ruff lint and formatting passed for 53 files |
| Behave | 10 features, 61 scenarios, 164 steps passed, none skipped |
| CI aggregate | 63 combinations passed, including missing results. Manual validation on tags cannot enter release jobs |

The 11 optional tests comprise four SQL and two remote contracts run separately,
three requiring interactive or live Telegram, and two requiring paid
embeddings. Those five external tests were left unrun. The local SQL plan
used the `context_order` range index and a primary-key lookup on messages.
GitHub uses Oracle MySQL 8.4, which was not tested locally. OpenAI, Telegram
and Linear behavior used offline fixtures. No live calls or service restarts
were needed. No hosted release, deployment, browser fixture or PyPI upload
was attempted.

Rust coverage measures workspace library and binary tests and excludes
separate integration and optional service runs. The baseline measured only
the root library, so percentages are not comparable. Python coverage was
100% for 81 statements and 24 branches in the configured Ollama and prompt
helpers. The native extension, MCP, other providers and CLI are outside
that denominator. See [the boundary tests](python-contract.md).

## 6.1 Recheck on the squashed tree

`0f07a75` has the same Git tree as `f36885c`. A later session re-ran the
offline suite after fixing `k8s_dash` display truncation, which still sliced
bytes and could panic on Cyrillic. Rustfmt, strict Clippy (`--all-targets
--all-features -D warnings`), and `cargo test --locked --offline --all-features
--lib --bins --tests --examples` passed: 1,310 tests, 0 failed, 11 ignored.
`--all-targets` also builds Criterion benches; passing `--test-threads` to
those harnesses fails before any benchmark runs. `telegram-core` has no
runtime dependencies. `cargo tree --locked -p telegram_reader
--no-default-features -e normal --depth 1` omits PyO3, kube, Qdrant, and
Neo4j. Pytest collected 88 tests and passed. MariaDB, Qdrant, Neo4j, Behave,
the installed wheel, coverage, and the timings in section 7 were not
re-executed in that session.

## 7. Performance evidence

Local runs used Linux x86-64 on a shared Core i9-13900, Rust 1.100.1, mold,
16 Cargo jobs, default unoptimized test profile with debug info and incremental
compilation disabled, no compiler wrapper, populated registry and a tmpfs
target directory. Each cold run used an empty target. Timings are observations,
not a load test. See [hosted timings](github-actions-performance.md) for cache,
queue, compilation and execution times on GitHub.

| Command and snapshot | Cargo cold | Cold wall | Cargo warm | Warm wall |
| --- | ---: | ---: | ---: | ---: |
| `cargo test --locked --lib`, baseline f36885c | 118 s | 120.09 s | 0.16 s | 1.28 s |
| Same, local changes | 135 s | 136.95 s | 0.16 s | 1.65 s |
| `cargo test --locked -p telegram-core -p telegram-queue`, local split | 73 s | 73.95 s | 0.08 s | 0.17 s |

The full cold run took longer. Other validation jobs overlapped the start
of that run, so the timings do not isolate the cost of the new code. Warm
Cargo time was unchanged. The root library went from 1,214 passing tests
and two ignored to 1,238 passing and six ignored.

The package timing used 14 tests before five more queue regressions were
added. The final package run passed all 19. Earlier full runs exposed the
metrics port-reuse assumption and an operation lock issue. A deterministic
test duplicated the lock descriptor. Explicit unlock now makes the pending
receipt observable immediately after command cleanup.

[LightRAG workload](indexing.md) medians from five alternating runs on
500 deterministic one-chunk documents with local embeddings, in milliseconds.

| Operation | Baseline | Local changes |
| --- | ---: | ---: |
| First import | 18.53 | 33.82 |
| Unchanged import | 17.96 | 1.63 |
| One edit | 18.93 | 1.70 |
| Vector-only query | 64.73 | 1.23 |
| Hybrid query | 61.23 | 2.99 |

First import regressed. The baseline grew to 1,500 chunks across three
passes. The new implementation retained 500. Query differences include
both duplicate elimination and retrieval changes. In separate persistent
CLI runs, initial load, repeat and one edit produced 2, 0 and 1 embeddings.
Query-only mode worked with MySQL offline. Missing or incompatible indexes
exited with status 1.

`cargo run --locked -p telegram-queue --example queue_probe` used 16 events,
a fresh temporary SQLite file per case and a single-thread Tokio runtime.
Draining one chat versus four took 26.06 versus 12.36 ms with zero provider
delay. At 50 ms simulated latency it took 848.44 versus 216.24 ms. Four
chats with one transient failure took 1.427 s and 17 calls including backoff.
Ingestion alone took 0.96–1.32 ms. There was no comparable baseline scheduler.

`cargo bench --locked --profile dev --bench serialization -- --quick` ran four
Criterion benchmarks. Midpoint estimates were 122.31 and 153.38 µs to
serialize and deserialize one message, 113.10 and 102.43 ms for 1,000.

## 8. Limitations

- One local persistent queue and one active poller per credential. Protect
  cleartext state and monitor space. Deleted or inaccessible MTProto history,
  pre-activation messages and expired Bot API updates can be unavailable.
  Community game rounds remain in memory. Other manual tools and MCP do
  not share the four consumers' delivery protocol.
- Reconcile uncertain external outcomes manually. The custom HTTP adapters
  measure wait and latency to headers. The OpenAI SDK has deadlines but
  lacks equivalent header-level retry telemetry.
- Remote stores commit independently. Rerun a complete input window after
  partial failure. Serialize remote importers and rebuild with verified
  legacy mappings. Local LightRAG reopens documents in memory.
- On this host Maturin produced a Linux x86-64 wheel without a portable
  manylinux tag. Cargo warns about future compatibility in upstream
  `proc-macro-error2 2.0.1`. Production deployment and hosted workflow
  results remain unverified.

## 9. Files and version control

Local edits cover 157 files, including 36 new files. Principal changes are
in `crates/telegram-{core,queue}`, `src/{commands,analysis,lightrag,integrations,bin}`,
the session, metrics, history, operations and Bot API modules, migrations,
prompts, Python bindings, packaging, feature scenarios, test suites, lockfiles,
workflow and operator documentation. The downloadable bundle contains the
full path manifest and patch. No commit was created. No edits were staged
in the working index or published.
