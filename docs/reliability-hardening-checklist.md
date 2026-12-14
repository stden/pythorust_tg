# Reliability hardening checklist

Branch `reliability/hardening-2026-12-14`, local only, based on `f36885c`. Nothing has been pushed, merged or deployed.

This page gives a disposition for each of the 192 findings from the read-only audit of 2026-12-14. The audit covered nine areas: ops, session, text, bots, indexing, lightrag, lifecycle, build and python. Operator-facing changes are described in [operations.md](operations.md#upgrade-notes-session-lock-and-bot-access) and [configuration.md](configuration.md).

**Legend.** FIXED: changed on this branch; evidence names the code or test. PARTIAL: part is fixed, the rest is named. DOCUMENTED: kept on purpose and written down for operators. DEFERRED: confirmed, not changed here; the reason names the work it needs. NOT REPRODUCED, ALREADY FIXED, N/A: the explorer's verdict, unchanged.

## Verification

Final run on the working tree that the commits contain. Commands ran in the worktree with `CARGO_TARGET_DIR` outside the repository and `RUSTC_WRAPPER` empty.

| Step | Command | Outcome |
|---|---|---|
| Format | `cargo fmt --all -- --check` | exit 0 |
| Lint | `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`, with the four `-A` allowances from CI | exit 0. Cargo still prints two manifest notices (unused dependency `csv`; future-incompatibility notice for `proc-macro-error2` 2.0.1). Neither is denied. |
| Tests | `cargo nextest run --locked --workspace --all-features` | 1347 run, 1347 passed, 5 skipped |
| Doctests | `cargo test --locked --workspace --doc --all-features` | exit 0; the workspace has no doctests |
| Coverage gate | `cargo llvm-cov --locked --lib --fail-under-lines 30 --summary-only` | exit 0; 1269 passed, 2 ignored; lines 94.09% (1556 of 26341 missed) |
| Python | `ruff check`, `ruff format --check`, `pytest --cov` | not run: the worktree has no `.venv` |

Baseline at `f36885c`: nextest 1269 run, 1269 passed, 5 skipped; lib tests 1214 passed, 2 ignored; lines 94.01%.

Skipped tests: five `#[ignore]` tests, unchanged by this branch.
- `src/analysis/embeddings.rs:399` and `:408` need an OpenAI API key.
- `tests/commands/test_export.rs:29` needs a Telegram connection.
- `tests/commands/test_init_session.rs:34` needs user interaction.
- `tests/commands/test_active_chats.rs:6` needs a Telegram connection.

Not verified by these runs: live Telegram, LLM, N8N, Qdrant, Neo4j and MySQL behaviour; the GitHub Actions workflows; the Python suites; performance. No load test and no before/after measurement was taken.

## Brief sections

| Section | State |
|---|---|
| 4 Immediate defects | Mostly done. Access, command execution, process limits, UTF-8 truncation and most session-lock items are fixed. Partial items are marked below. |
| 5 Shared identities and boundaries | Partial. Operator bots fail closed. Chat and session identity (F10) not started. |
| 6 Durable message processing and outbox | Not started. |
| 7 Conversation context and HTTP/LLM policy | Not started. Timeouts, retries, error classes and the context builder are open. |
| 8 Idempotent, observable indexing | Not started, apart from the multibyte panic fix. |
| 9 Persistent LightRAG | Not started. |
| 10 Supervision and graceful shutdown | Not started. The session runner is aborted when its client drops. |
| 11 Build-graph split | Not started. The dependency map is recorded in the audit (MAP-1). |
| 12 CI and production-behaviour tests | Not started. No CI file changed. |
| 13 Failure and recovery tests | Partial: unit tests for timeouts, process-group kill, the allowlist, lock exclusion and restart refusal. Durable-recovery tests need section 6. |
| 14 Migrations | None needed by this branch. Operator changes (lock location, file mode, required allowlists, `N8N_INSECURE_TLS`) are in `operations.md`. |
| 15 Observability and performance | Not started. No before/after numbers. |
| 16 Completion | This page and the final report. |

## Found during this pass

These were not in the audit's list. They came up while checking it.

- `devops_ai_bot.rs` cut the `/restart` reply with a byte slice, `result[len - 1500..]`. Multibyte output can panic there. Fixed with `restart_output` and `tail_bytes`, with two tests. Earlier notes said U01 was fully fixed; that was wrong for `/restart`.
- `devops_ai_bot.rs` built its health-check HTTP client with `unwrap()`. A build failure now returns a failed check that shows the error.
- 17 production `unwrap()` or `expect()` sites remain in five files this branch touched. None were added here: `src/commands/n8n.rs` (7), `src/bin/data/chat_stats.rs` (4), `src/python.rs` (3), `src/n8n/backup.rs` (2), `src/bin/bots/ai_project_consultant.rs` (1). Tracked under AUD-25, F18 and PY-15.
- The devops `/status` reply is one message and is not split (U08).

## Coverage gaps in the audit

- The explorers compiled and ran nothing. Runtime claims come from reading source, for example MarkdownV2 rejection (BOT-1, moot for the ops bots now), the process-group kill (PROC-1), the multibyte panics (LR-11) and LightRAG tie order (LR-08).
- Not read: `/srv/pythorust_tg`, the live tree, excluded by rule; most Python legacy code (imports and tests only); grammers and teloxide internals (local registry sources only); `.github/workflows` and `.githooks` (grep only); GitHub branch-protection settings, so the required check names behind CI-3 are unverified here.
- Partly read: `src/commands/n8n.rs`, `src/n8n/backup.rs`, `src/bin/bots/sales_bot.rs`, the community game logic, the OpenAI client's retry and timeout code, and the `embeddings.rs` tests.
- Live Qdrant, Neo4j and MySQL data were not inspected, so statements that existing data needs migration are inferred.
- The Telegram limits used here (4096 UTF-16 units; UTF-16 entity offsets) come from the project brief and were not checked against the live API.

## Findings by area

Python rows are all DEFERRED because the Python code was not changed and no Python check ran. The Rust ops bots and session code are the only code paths this branch changed for operators.

### ops (21)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| AUTH-1 | confirmed | FIXED | `src/operator_access.rs` `from_sources` fails when no id is configured. Devops builds the allowlist before polling. `test_shipped_config_alone_grants_no_access`. |
| AUTH-2 | confirmed | FIXED | Task Assistant fails at startup without `ALLOWED_USERS`. Handlers check `state.allowlist.allows` before side effects. |
| AUTH-3 | confirmed | FIXED | Strict parsing: blank or malformed entries are errors; duplicates collapse. Ten allowlist tests. |
| AUTH-4 | confirmed | FIXED | `read_config` fails with the path in the message. `test_read_config_missing_file_is_an_error`. |
| AUTH-5 | confirmed | DOCUMENTED | Token fallback kept on purpose: `DEVOPS_BOT_TOKEN`, then `TASK_ASSISTANT_BOT_TOKEN`, then `TELEGRAM_BOT_TOKEN`. Written in `operations.md` and `configuration.md`. |
| AUTH-6 | confirmed | FIXED | By construction: sender-less messages map to id 0, and `from_sources` rejects every id of 0 or less, so they are denied. No dedicated test. |
| AUTH-7 | not_reproduced | NOT REPRODUCED | Explorer verdict: the check runs before side effects. |
| SHELL-1 | confirmed | FIXED | `/logs` filters in Rust (`filter_log_lines`). Only configured templates reach `sh -c`. |
| SHELL-2 | not_reproduced | NOT REPRODUCED | Service names are config keys. |
| SHELL-3 | confirmed | DOCUMENTED | Restart command is split on whitespace, run without a shell, and looked up on `PATH`. Backup binary sits under `PROJECT_ROOT`. Written in `operations.md`. |
| PROC-1 | confirmed | FIXED | `src/subprocess.rs`: own process group; `killpg` on timeout and on drop. Seven subprocess tests. |
| PROC-2 | confirmed | FIXED | Task Assistant deadlines: restart 120 s, backup 1800 s, metrics 10 s. |
| PROC-3 | confirmed | FIXED | `RunLimits::max_output_bytes` is 64 KiB per command in both bots; output keeps its tail. |
| PROC-4 | confirmed | FIXED | `src/restart_registry.rs` `try_begin`, used by both bots before side effects. Three tests. |
| PROC-5 | confirmed | FIXED | `validate_timeouts` rejects non-finite, zero, negative and over-3600 values when the config loads. |
| PROC-6 | confirmed | FIXED | `src/text_limits.rs`: `tail_bytes` and `truncate_bytes` cut on character boundaries. |
| BOT-1 | confirmed | FIXED | Ops bots set no parse mode; replies are plain text. |
| BOT-2 | confirmed | FIXED | No production `unwrap()` left in either ops bot. The health-check client build now reports its error. |
| BOT-3 | confirmed | FIXED | Health checks verify TLS. The only opt-out is `N8N_INSECURE_TLS`, read by the n8n code. |
| SCOPE-1 | not_applicable | N/A | Public community bot keeps its open-when-empty access. Intentionally unchanged. |
| INV-1 | not_applicable | N/A | Inventory of privileged commands; not a defect. |

### session (17)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| 4.2-01 | confirmed | FIXED | Lock lives in the session file's directory (`session.rs` `lock_path`). `test_session_lock_excludes_process_in_other_working_directory`. |
| 4.2-02 | confirmed | FIXED | `release` closes the descriptor and never unlinks. `release_keeps_lock_file_on_disk`. |
| 4.2-03 | confirmed | FIXED | Release and drop are idempotent. `double_release_is_safe`. |
| 4.2-04 | confirmed | FIXED | Release no longer re-derives the path. |
| 4.2-05 | confirmed | PARTIAL | `TelegramClient` owns the lock and the runner handle; `Drop` aborts the runner. The abort is requested, not awaited, so the lock can be released a moment before the runner stops. |
| 4.2-06 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| 4.2-07 | confirmed | FIXED | `get_client_for_init` takes the lock. |
| 4.2-08 | confirmed | FIXED | Lock name corrected in `CLAUDE.md`, `architecture.md`, `configuration.md` and `.env.example`. |
| 4.2-09 | confirmed | FIXED | Only `WouldBlock` maps to `SessionLocked`; other errors are `LockError`. |
| 4.2-10 | confirmed | PARTIAL | Session tests share `WORKDIR_LOCK`. Tests in other modules still use their own mutexes around cwd and env. |
| 4.2-11 | confirmed | DEFERRED | Python Telethon session lock. Python is compatibility-only and was not changed. |
| 4.2-12 | confirmed | PARTIAL | Per-command lock acquisition removed from every production call site. Per-item reconnect in batch loops remains. |
| 4.2-13 | confirmed | DEFERRED | Long-running commands never drain the updates queue. Belongs to supervision work. |
| 4.2-14 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| 4.2-15 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| 4.2-16 | confirmed | FIXED | Session file is created and kept at mode 0600. `test_restrict_session_file_creates_and_tightens_to_owner_only`. |
| 4.2-17 | confirmed | N/A | Call-site inventory. It drove the call-site change; it is not a defect. |

### text (20)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| U01 | confirmed | FIXED | `/logs` and `/restart` cut output on character boundaries (`tail_bytes`, `restart_output`). The `/restart` slice was still present earlier in this pass and is fixed now. |
| U02 | confirmed | PARTIAL | Consultant budget is explicit (`truncate_bytes(…, 2000)`) and boundary-safe. The knowledge-base text is still cut and sent on every consult. |
| U03 | confirmed | FIXED | `python.rs` `Message::__repr__` uses `ellipsize(…, 50)`. |
| U04 | confirmed | FIXED | Local CLI truncate helpers replaced by `text_limits::ellipsize` in the data and chat bins. |
| U05 | confirmed | FIXED | `bulk_reactions` preview uses `ellipsize_chars(…, 80, "…")`. |
| U06 | confirmed | FIXED | `export_chats_to_mysql` title preview uses `ellipsize(…, 40)`; both `unwrap()` calls removed. |
| U07 | confirmed | FIXED | `check_all_chats_tasks` (3 sites) and `collect_chat_ideas` (2 sites) use `ellipsize(…, 200)`. |
| U08 | confirmed | PARTIAL | Process output is capped at 64 KiB, and `/logs` and `/restart` keep only their tails. `/status` joins per-service lines and sends them unsplit; it can exceed Telegram's 4096-unit limit. The monitor alert path was not re-checked for length. |
| U09 | confirmed | DEFERRED | `ai_project_consultant` sends the model reply unsplit. Belongs with the HTTP and LLM policy work. |
| U10 | confirmed | DEFERRED | n8n restart alert embeds unbounded stderr. |
| U11 | confirmed | PARTIAL | Ops bots send plain text. MarkdownV2 senders elsewhere (moderation, digest, community) are unchanged. |
| U12 | confirmed | DEFERRED | Community vote message has no size bound, and a send failure strands the round. |
| U13 | confirmed | PARTIAL | Task Assistant replies split at 4096 UTF-16 units. Autoanswer still has no split and no `max_tokens`. |
| U14 | confirmed | DEFERRED | Moderation warning echoes the full message. |
| U15 | confirmed | PARTIAL | `TELEGRAM_MESSAGE_LIMIT` and `split_utf16` exist. Only Task Assistant uses them. |
| U16 | confirmed | PARTIAL | `ellipsize` and `ellipsize_chars` replace most preview helpers. The ellipsis still differs (`…` in bulk reactions, `...` elsewhere). |
| U17 | confirmed | DEFERRED | Dialogue prefix logic bug in a dev tool; no panic. |
| U18 | not_reproduced | NOT REPRODUCED | Explorer verdict. `k8s_dash` moved to `ellipsize` anyway. |
| U19 | already_fixed | ALREADY FIXED | Explorer verdict: embedding batch and filename cuts already sit on character boundaries. |
| U20 | not_reproduced | NOT REPRODUCED | Explorer verdict. |

### bots (21)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| F1-shared-cursor | confirmed | DEFERRED | One cursor shared by all dialogs. Durable processing work. |
| F2-newest-message-only | confirmed | DEFERRED | Only the newest message per dialog is read. Durable processing work. |
| F3-cursor-before-delivery | confirmed | DEFERRED | Progress advances before send succeeds. Needs an outbox. |
| F4-no-durable-cursor-restart-replays | confirmed | DEFERRED | No durable cursor; restarts replay. Needs a migration. |
| F5-errors-reported-as-success | confirmed | DEFERRED | Handlers log failures and report success. |
| F6-no-durable-boundary-for-sends-and-state | confirmed | DEFERRED | No durable boundary around sends and state. Outbox and migration. |
| F7-ambiguous-send-replay-in-process | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| F8-incoming-duplicated-in-llm-request | confirmed | DEFERRED | Current input is stored, then appended again to the LLM request. Context builder. |
| F9-credit-name-check-never-fires | confirmed | DEFERRED | Credit bot name check never fires on the name step. Bot logic. |
| F10-history-no-chat-or-session-identity | confirmed | DEFERRED | History keyed by user and bot only. Identity work with a migration. |
| F11-history-order-without-tiebreaker | confirmed | DEFERRED | Second-precision ordering with no tie-breaker. |
| F12-history-sql-and-index-coverage | confirmed | DEFERRED | History queries not covered by an index. Migration. |
| F13-context-builder-duplicated-no-budget-no-versions | confirmed | DEFERRED | No shared context builder, token budget or prompt version. |
| F14-sentinel-session-and-check-then-insert | confirmed | DEFERRED | Sentinel session 0 and check-then-insert. Needs unique keys. |
| F15-ddl-copies-and-no-migration-tracking | partially_fixed | DEFERRED | Bot DDL still copied in four places. Schema work. |
| F16-bot-users-table-created | already_fixed | ALREADY FIXED | Explorer verdict. |
| F17-migration-001-sqlite-and-reseed | confirmed | DEFERRED | SQLite-only migration with non-idempotent seeds. Migration work. |
| F18-unwrap-in-production | confirmed | DEFERRED | Ops bots fixed (BOT-2). Other bots still have unwraps (see "Found during this pass"). |
| F19-open-allowlist-and-all-dialogs | confirmed | PARTIAL | Ops bots fail closed (AUTH-1 to AUTH-4). Sales, credit and autoanswer bots unchanged. |
| F20-update-queue-unconsumed-in-memory | confirmed | DEFERRED | Polling bots do not consume the update queue. Supervision work. |
| F21-tests-pin-defects-and-misnamed | confirmed | DEFERRED | Ops bot tests updated; other bot tests unchanged. |

### indexing (31)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| doc-identity-random | confirmed | DEFERRED | Random v4 identities create new points on every run. Needs deterministic IDs and a re-keying migration. |
| chat-id-namespace | confirmed | DEFERRED | Two chat-id namespaces in use. Identity and migration work. |
| index-exit-ok | confirmed | DEFERRED | `src/bin/data/index_messages.rs` returns success after `index_all_chats`. Stage failures are logged and swallowed in `src/commands/index.rs` (106-133, 398-399). Needs stage status in `IndexResult` and a seam so a red test does not need Telegram. |
| neo4j-sequential-per-message | confirmed | DEFERRED | Three or four queries per message. Batch after measuring. |
| neo4j-totals-overwritten | confirmed | DEFERRED | Totals replaced by per-run counts. |
| loader-placeholders | confirmed | DEFERRED | Placeholder reactions, forwards and views are written. |
| embedding-metadata-missing | confirmed | DEFERRED | No model, dimension or chunking version stored. Needs a migration. |
| index-counts-stage-status | confirmed | DEFERRED | No per-stage status. Same seam as index-exit-ok. |
| no-reuse-unchanged | confirmed | DEFERRED | Unchanged messages re-embedded on every run. Needs a content hash. |
| edits-create-duplicates | confirmed | DEFERRED | Edited messages inserted as new records. |
| reply-edge-order | confirmed | DEFERRED | Reply edges skipped when the target is written later. |
| export-chats-erase-known | confirmed | DEFERRED | Export overwrites known title, member count and unread count with unknown values. Merge instead. |
| export-chats-duplicate-binary | confirmed | DEFERRED | Standalone exporter duplicates the library exporter. Build-split work. |
| linear-exit-ok | confirmed | DEFERRED | Linear export exits 0 after per-issue failures. Same class as index-exit-ok. |
| bot-user-upsert-erases | confirmed | DEFERRED | Upsert overwrites username and names with empty values. |
| truncate-multibyte-panic | confirmed | FIXED | `index_messages` and the `lightrag` CLI output use `ellipsize`. |
| no-checkpoints | confirmed | DEFERRED | No resumable checkpoints for indexing or exports. |
| embedding-response-unchecked | confirmed | DEFERRED | Response length and order are not checked. |
| empty-chat-node-zero | confirmed | DEFERRED | Empty chat batch creates a node with chat id 0. |
| bot-schema-duplicated | confirmed | DEFERRED | Bot tables defined three times. Schema work. |
| migration-001-not-idempotent | confirmed | DEFERRED | Migration 001 re-inserts seed rows on every run. |
| bot-messages-no-unique-key | confirmed | DEFERRED | Retries insert duplicate rows. Needs a unique key and a migration. |
| neo4j-reply-to-not-stored | confirmed | DEFERRED | Reader expects a field the writer never stores. |
| qdrant-payload-round-trip-lossy | confirmed | DEFERRED | Round trip drops reply, reaction, topic and sentiment fields. |
| stats-unknown-as-zero | confirmed | DEFERRED | Unknown values reported as 0. |
| skipped-messages-uncounted | confirmed | DEFERRED | Media-only and sender-less messages are dropped without a count. |
| embedding-default-expect | confirmed | DEFERRED | `EmbeddingService::default()` panics without an API key; nothing in production calls it. |
| read-side-fabricated-values | confirmed | DEFERRED | Read paths invent UUIDs and timestamps for unparseable stored values. |
| deletion-absence-not-reproduced | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| lightrag-random-chunk-id | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| nil-default-message-id | not_reproduced | NOT REPRODUCED | Explorer verdict. |

### lightrag (16)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| LR-01 | confirmed | DEFERRED | Index rebuilt in memory on every run and never saved. Persistence work. |
| LR-02 | confirmed | DEFERRED | No embedding manifest and no cross-backend check. |
| LR-03 | confirmed | DEFERRED | Incompatible query vectors score 0.0 instead of failing. |
| LR-04 | confirmed | DEFERRED | Local embedder hash is not stable across releases. |
| LR-05 | confirmed | DEFERRED | VectorOnly still walks the graph. |
| LR-06 | confirmed | DEFERRED | Neighbour lookup scans the whole edge map. |
| LR-07 | confirmed | DEFERRED | Every indexed chunk cloned per query before top-k. |
| LR-08 | confirmed | DEFERRED | Tie order depends on HashMap order and an unordered SQL limit. |
| LR-09 | confirmed | DEFERRED | Unchanged messages re-embedded and re-ingested. |
| LR-10 | confirmed | DEFERRED | Graph mutated before embedding can fail. |
| LR-11 | confirmed | FIXED | `truncate` in `src/bin/data/lightrag.rs` uses `text_limits::ellipsize`. |
| LR-12 | confirmed | DEFERRED | Short embedding responses accepted and misaligned. |
| LR-13 | confirmed | DEFERRED | Unknown `--mode` values silently become hybrid. |
| LR-14 | confirmed | DEFERRED | `vector_top_k` unused; `embedding_dim` ignored for OpenAI. |
| LR-15 | confirmed | DEFERRED | README shows a two-run flow that cannot work. |
| LR-16 | confirmed | DEFERRED | Test names break the naming rule; one assertion duplicated. |

### lifecycle (30)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| AUD-01 | confirmed | DEFERRED | LLM provider HTTP clients have no timeouts. HTTP policy work. |
| AUD-02 | confirmed | PARTIAL | n8n Telegram alert client has a 10 s timeout. Other non-LLM clients unchanged. |
| AUD-03 | confirmed | DEFERRED | A failed client build falls back to a client without a timeout. |
| AUD-04 | confirmed | FIXED | Verification on by default; `N8N_INSECURE_TLS=1` or `true` opts out (`src/n8n/mod.rs`; two tests). |
| AUD-05 | confirmed | FIXED | Telegram alert sends map errors with `reqwest::Error::without_url` (`src/n8n/monitor.rs`, `src/commands/n8n.rs`). |
| AUD-06 | partially_fixed | PARTIAL | Alert HTTP status is checked and logged. No retry. |
| AUD-07 | confirmed | DEFERRED | Devops alert cooldown starts even when delivery fails. |
| AUD-08 | confirmed | DEFERRED | n8n restart cooldown set only after a successful restart. |
| AUD-09 | confirmed | DEFERRED | n8n restart command has no timeout; a spawn error ends the monitor. |
| AUD-10 | confirmed | DEFERRED | Monitor loops have no shutdown path; only SIGINT is handled. |
| AUD-11 | confirmed | DEFERRED | Devops monitor task spawned detached. |
| AUD-12 | confirmed | DEFERRED | Community round and vote timers held in memory only. |
| AUD-13 | confirmed | PARTIAL | Runner aborted when `TelegramClient` drops. Not awaited or observed. |
| AUD-14 | partially_fixed | DEFERRED | Updates queue drops updates when full. |
| AUD-15 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| AUD-16 | confirmed | DEFERRED | Metrics server stops permanently after the first accept error. |
| AUD-17 | confirmed | DEFERRED | No connection cap or header-read timeout on the metrics server. |
| AUD-18 | confirmed | DEFERRED | No readiness state; only `/metrics` is served. |
| AUD-19 | confirmed | DEFERRED | Network failures classified as InvalidArgument. Error-class work. |
| AUD-20 | confirmed | DEFERRED | SDK-backed retry honours Retry-After without a cap. |
| AUD-21 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| AUD-22 | confirmed | DEFERRED | No Retry-After or 429 handling in first-party code. |
| AUD-23 | confirmed | DEFERRED | Telegram RPC and SDK errors flattened to strings. |
| AUD-24 | confirmed | DEFERRED | A failed workflow listing is treated as empty; the backup still completes. |
| AUD-25 | confirmed | PARTIAL | Ops bots, the devops health check and `export_chats_to_mysql` are clean. 17 production sites remain (see "Found during this pass"). |
| AUD-26 | confirmed | DEFERRED | `http_bench` worker handles never joined. |
| AUD-27 | confirmed | DEFERRED | `site_monitor` watch mode sends no alerts. |
| AUD-28 | not_applicable | N/A | The accept loop is test-only. |
| AUD-29 | already_fixed | ALREADY FIXED | Explorer verdict: permanent auth errors already fail fast. |
| AUD-30 | confirmed | DEFERRED | `read --watch` returns success after an update-stream error. |

### build (14)

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| DEP-1 | confirmed | DEFERRED | Bin-only heavy dependencies are unconditional. Build-split work. |
| PY-1 | confirmed | DEFERRED | PyO3 is unconditional. Build-split work. |
| PROF-1 | confirmed | DEFERRED | `panic = "abort"` also applies to the maturin build. Build-split work. |
| DEP-2 | confirmed | DEFERRED | `csv`, `schemars` and `tokio-test` declared and unused. Cargo reports `csv` in this run. |
| CI-1 | not_reproduced | NOT REPRODUCED | Explorer verdict: no path filter exists. |
| DOC-1 | confirmed | DEFERRED | Playbook text describes CI that `ci-cd.yml` does not run. Only the lock name in `CLAUDE.md` was corrected. |
| CI-2 | confirmed | DEFERRED | No manual full-validation mode. CI work. |
| CI-3 | partially_fixed | DEFERRED | `ci-status` accepts skipped results. Needs the branch-protection check names. |
| CI-4 | confirmed | DEFERRED | Coverage gate needs a decision. The 30% gate matches CI; this run measured 94.09% lines. |
| CI-5 | confirmed | DEFERRED | CI triggers only for `main`. |
| VAL-1 | partially_fixed | DEFERRED | Migration and prompt changes trigger CI but are not validated. |
| BENCH-1 | already_fixed | ALREADY FIXED | Explorer verdict: the bench already has `harness = false`. |
| BIN-1 | not_reproduced | NOT REPRODUCED | Explorer verdict: the bin count and names are correct. |
| MAP-1 | confirmed | DEFERRED | Dependency-to-consumer map recorded in the audit; input for the build split. |

### python (22)

Python was not changed. No Python check ran, because the worktree has no `.venv`.

| ID | Explorer | Disposition | Evidence or reason |
|---|---|---|---|
| PY-01 | confirmed | DEFERRED | MCP server imports two deleted helper modules and cannot start. |
| PY-02 | confirmed | DEFERRED | MCP compatibility test injects fake helper modules. |
| PY-03 | confirmed | DEFERRED | Four behave step modules import removed modules. |
| PY-04 | confirmed | DEFERRED | Six documented PyO3 names are not registered. |
| PY-05 | confirmed | DEFERRED | No test imports the built wheel or checks the documented names. |
| PY-06 | confirmed | DEFERRED | Package shim swallows ImportError and exports an empty `__all__`. |
| PY-07 | confirmed | DEFERRED | Autoanswer and linear-bot Python tests exercise inline copies. |
| PY-08 | confirmed | DEFERRED | Sales-bot behave suite tests in-file fakes. |
| PY-09 | confirmed | DEFERRED | Behave steps assert values they set themselves. |
| PY-10 | confirmed | DEFERRED | MCP server reaches the client and config through globals. |
| PY-11 | confirmed | DEFERRED | Coverage source and omit list measure two of nine integrations modules. |
| PY-12 | confirmed | DEFERRED | The only skipped test covers a production error path and is disabled. |
| PY-13 | confirmed | DEFERRED | Documented wheel verification and PyO3 version disagree with pyproject and Cargo. |
| PY-14 | confirmed | DEFERRED | Generator under `tests/` is never collected by pytest. |
| PY-15 | confirmed | DEFERRED | Production PyO3 code calls `unwrap()` on static regexes (3 sites in `src/python.rs`). |
| PY-16 | confirmed | DEFERRED | Documented lock-file name disagrees with the Rust constant on the Python side. |
| PY-17 | not_applicable | N/A | PyO3 export inventory; not a defect. |
| NR-01 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| NR-02 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| NR-03 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| NR-04 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
| NR-05 | not_reproduced | NOT REPRODUCED | Explorer verdict. |
