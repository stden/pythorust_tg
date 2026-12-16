# AGENTS.md — Architecture & Reorganization Plan

This is the **living architecture / planning document** for the Telegram
Automation Toolkit. It is intentionally *not* a copy of the README.

- **Operator quickstart & usage** → [README.md](README.md) and [docs/](docs/)
- **Engineering rules (Rust-first, TDD, no `.unwrap()`)** → [CLAUDE.md](CLAUDE.md)
- **This file** → the current architecture map, the reorganization plan, and
  the status log of structural changes.

## 1. Architecture and checks (2026-12-14)

- `crates/telegram-core` has no runtime dependencies. Keep canonical Telegram
  identity, Unicode limits and pure rules here. Use signed dialog IDs.
- `crates/telegram-queue` owns SQLite ingestion, claims, leases, retries,
  saved responses and action receipts. Its tests require no Telegram client,
  MySQL, Python or Kubernetes. Keep network calls outside transactions.
- The root package composes transport, storage and provider adapters with
  the CLI and 52 specialized binaries. The default features retain all 53.
  `kubernetes` enables `k8s_dash`, `remote-index` enables `index_messages`
  and remote stores, and `python` enables PyO3. Maturin selects Python alone.
  The shared application still links the Telegram, HTTP and SQL stacks.
- See [recovery](docs/recovery.md) for MTProto history reconciliation,
  Bot API acknowledgement, bot history and operator resolution. Preserve
  per-chat order and the fence on uncertain writes. Review [ownership](docs/ownership.md)
  before changing session locks, privileged commands or shutdown.
- [Indexing](docs/indexing.md) covers the v2 archive and remote indexes,
  incremental writes and local snapshots. Keep schema changes in versioned
  migrations. Avoid assigning ambiguous old rows to an account.

```sh
cargo test --locked -p telegram-core -p telegram-queue
cargo build --locked --no-default-features --bin telegram_reader
cargo tree --locked -p telegram_reader --no-default-features -e normal --depth 1
cargo fmt --all -- --check
cargo nextest run --locked --workspace --all-features
cargo test --locked --workspace --doc --all-features
```

[CI commands](docs/github-actions-performance.md) cover Clippy, opt-in
database contracts and coverage. [Wheel checks](docs/python-contract.md)
use the installed extension, real MCP stdio and offline executable fixtures.
[Verification record](docs/reliability-checklist.md) lists measured results and
limitations. Sections 2–4 below describe the historical June audit.

```
telegram_reader (Rust crate: lib + cdylib)
├── src/lib.rs            library root; re-exports config/error/integrations/prompts/session
├── src/main.rs           main CLI (clap derive) → dispatches to src/commands/*
├── src/commands/         CLI command logic (29 modules) — the real work lives here
├── src/bin/<category>/   52 specialized binaries grouped by domain:
│     chat/ data/ export/ moderation/ analysis/ bots/ ops/ linear/ dev/
├── src/integrations/     AI clients: openai, gemini, claude, ollama, whisper, yandex_tts
├── src/analysis/         vector DB (Qdrant), graph DB (Neo4j), embeddings, models
├── src/analytics/        A/B testing, bot analytics, dialog evaluation
├── src/lightrag/         LightRAG: chunker, entity_extractor, graph, retriever
├── src/n8n/              n8n monitor + backup
├── src/{config,error,prompts,session,metrics,reactions,export,chat,linear}.rs
└── src/python.rs         PyO3 bindings (maturin module `telegram_reader`)

Python (legacy-only, migrated to Rust over time)
├── integrations/         AI client wrappers — ACTIVELY TESTED (pytest/behave)
├── chat_analysis/        legacy analyzer (analyzer/fetcher/llm_*/models/...)
├── python/telegram_reader/   maturin/PyO3 package shim
├── mcp_telegram_server.py    launcher for telegram_reader.mcp (Rust-backed)
└── (root scripts, mostly already migrated)

Meta
├── codev/                SPIDER-SOLO protocol, specs, plans, reviews
├── features/             behave BDD suites
├── tests/                Rust integration + Python pytest + Playwright (mixed)
├── benches/              Rust criterion (config, export, lightrag, moderation, serialization, text_processing) + a stray .py
├── migrations/           MySQL and SQLite schema migrations
└── .github/, .githooks/, scripts/
```

Keep command-line parsing in entry points. Prefer shared services for
stateful behavior. Several bots still contain substantial logic, so include
binary tests and coverage when changing them.

## 2. Historical audit findings (June 2026)

### Confirmed structural problems
| # | Area | Problem | Severity |
|---|------|---------|----------|
| ~~F1~~ | Root | ~~Empty stub dirs at root~~ — **void**: `analysis/ analytics/ lightrag/ n8n/` are `src/` subdirs, not root dirs (an earlier `ls 2>/dev/null` swallowed the "no such dir" error). No action. | n/a |
| F2 | Cargo | `[[bin]]` entries fragmented across the file, unsorted, with `[workspace]` and `[[bench]]` interleaved **inside** the bin list; trailing "previously auto-discovered" block | med |
| F3 | Python | 4 root scripts fully migrated to Rust, kept as duplicates: `check_all_chats_tasks.py`, `collect_chat_ideas.py`, `load_messages_to_db.py`, `sync_linear_tasks.py` | high (DRY) |
| F4 | Python | Sanitization stripped 3 helper modules (`telegram_session`, `chat_export_utils`, `linear_client`) → `mcp_telegram_server.py`, `load_messages_to_db.py`, `sync_linear_tasks.py` import non-existent modules and **cannot run** | high |
| F5 | Python | `chat_analysis/llm_analyzer_refactored.py` is an unused duplicate of `llm_analyzer.py` (only the latter is imported/tested) | med |
| F6 | Docs | AGENTS.md ~90% duplicated README; config split across `ENV_SETUP.md` + `CONFIGURATION_SUMMARY.md`; guides (`CODEX.md`, `OPS_TOOLS.md`) and ops scripts/`PyO3.ru.typ` sit at root | med |
| F7 | Data | `bot_users` is INSERT-ed by `sales_bot`/`community_game_bot`/`credit_expert_bot` but **never created** (no `CREATE TABLE bot_users` anywhere); other bot DDL lives only inside `ensure_tables()` in Rust + duplicated in `ab_testing.py` | high (latent bug) |
| F8 | Tests | `tests/` mixes Rust, Python, and Playwright artifacts flatly; behave suites live in top-level `features/` | low-med |
| F9 | Build | ✅ **RESOLVED** — was: no committed `Cargo.lock` + a fully-yanked `core2` (via `grammers-crypto`→`glass_pumpkin`) made clean builds non-reproducible and failing. Fixed by vendoring `core2 0.4.0` + `[patch.crates-io]` + committing `Cargo.lock`; current verification and remaining full-gate follow-up are in §6. | resolved |
| F10 | Cargo | ✅ **RESOLVED** — was: `benches/serialization.rs` had no `[[bench]]` entry. Auto-discovered benches get the libtest harness, so `criterion_main!` never ran and `cargo bench` measured 0 serialization benchmarks. Every `benches/*.rs` now has a `[[bench]]` entry with `harness = false`; `cargo test --benches` runs each benchmark once. | resolved |

### False positives caught during verification (no action)
- "Rust imports `ab_testing.py`" — impossible; Rust cannot import Python. `ab_testing.py` only *consumes* the PyO3 binding.

---

## 3. Reorganization plan

### Phase 1 — safe, reversible, zero behavior change *(historical)*
- ~~**P1-a (F1)** Remove empty stub dirs.~~ Void — see F1.
- **P1-b (F2)** Rewrite `Cargo.toml`: all 53 Cargo bin targets (main CLI +
  52 specialized `src/bin/<category>/` entries) grouped by category & sorted;
  `[workspace]`/`[[bench]]` moved to coherent positions. Bin names/paths
  byte-identical — verified with `cargo metadata`.
- **P1-c (F6)** Consolidate docs under `docs/`:
  - `CODEX.md` → `docs/testing.md`
  - `OPS_TOOLS.md` → `docs/operations.md`
  - `ENV_SETUP.md` + `CONFIGURATION_SUMMARY.md` → `docs/configuration.md` (merged)
  - `PyO3.ru.typ` → `codev/resources/pyo3-presentation.ru.typ`
  - ops templates `n8n_backup_cron.sh`, `n8n_monitor.service`, `create_venv.cmd`
    → `scripts/ops/`
  - **Keep at root** (tooling/convention): `README.md`, `CLAUDE.md`, `AGENTS.md`,
    `.env.example`, `.gitignore`, `Cargo.toml`, `pyproject.toml`, `run.sh`,
    `config.yml`, and **`devops_bot.yml`** (runtime config the `devops_ai_bot`
    binary loads by default from cwd — moving it would break the default path).
- **P1-d (F6)** Repurpose AGENTS.md (this file) as the architecture/plan doc
  and update every cross-reference: README "Documentation" index, the
  `OPS_TOOLS`/`ENV_SETUP` links in `codev/specs/*`, README line describing
  AGENTS.md.

### Phase 2 — deletions *(user-approved, DONE)*
- **P2-a (F3,F4)** ✅ Deleted the 4 migrated+broken root scripts. The CI `*.py`
  glob doesn't name them, so deletion alone is correct (no filter edit — narrowing
  the glob would risk under-triggering).
- **P2-b (F5)** ✅ Deleted `chat_analysis/llm_analyzer_refactored.py` (no importer).
- **P2-c** ⏸️ `mcp_telegram_server.py` kept as-is (decision: leave pending the
  specced Rust MCP server). `ab_testing.py` / `voice_utils.py` also kept.

### Phase 3 — behavior-changing
- **P3-a (F7)** ✅ DONE — `migrations/002_create_bot_tables.sql` is now the single
  source of truth (bot_users + sessions + messages + experiments) and `bot_users`
  was added to `sales_bot::ensure_tables()` (fixes the crash for the
  self-bootstrapping bot). `community_game_bot`/`credit_expert_bot` rely on the
  migration (they create no tables). README schema note updated.
  *Caveat:* at implementation time, the full Rust gate was still blocked by F9;
  the edit passed `cargo fmt --check` and mirrors the adjacent `ensure_tables`
  blocks verbatim. F9 has since been worked around with the committed lockfile
  and vendored `core2` patch.
- **P3-b (F8)** ⏭️ Skipped by request (higher risk, modest gain).
- **P3-c** ⏭️ Binary-name cleanups (`export_chats_mysql` vs `export_chats_to_mysql`;
  `send_viral_question` vs `send_viral_questions`) — deferred; need confirmation
  they aren't distinct tools / baked into operator scripts.
- **F9 (build health)** ✅ Resolved. The historical core2 vendor patch was
  superseded by grammers 0.10 on 2026-10-13. Both lockfiles are tracked and CI
  uses locked/frozen resolution; full verification is recorded in section 8.

---

## 4. Status log
- [x] ~~P1-a empty stub dirs~~ — void (false finding; they are `src/` subdirs)
- [x] P1-b Cargo.toml reorganized — 53 Cargo bin targets (main CLI + 52 `src/bin`),
  benches preserved, `cargo metadata` MATCH ✓
- [x] P1-c docs consolidated: `CODEX→docs/testing.md`, `OPS_TOOLS→docs/operations.md`,
  `ENV_SETUP`+`CONFIGURATION_SUMMARY→docs/configuration.md`,
  `PyO3.ru.typ→codev/resources/`, ops templates `→scripts/ops/`
- [x] P1-d cross-references updated: README index, `codev/specs/spec-2025-11-23-*`,
  `docs/operations.md` script paths, `.gitignore` dead negations removed
- [x] Phase 1 verification (within env limits): `cargo verify-project` ✓,
  `cargo metadata --no-deps` 53-bin MATCH ✓, `cargo fmt --check` ✓.
  Full `cargo build`/`clippy`/`test` was blocked by F9 at the time; F9 is now
  worked around with the committed lockfile and vendored `core2` patch.
- [x] P2-a/b deletions — 5 files removed; pytest now passes after the F9
  lockfile/vendor workaround.
- [x] P3-a bot schema/migration + `bot_users` fix (fmt-checked at the time;
  Rust/Python checks now pass after the F9 workaround)
- [x] P2-c / P3-b / P3-c — decided: keep mcp, skip test reorg, defer renames
- [x] **F9 RESOLVED:** vendored `core2 0.4.0` + `[patch.crates-io]` + committed
  `Cargo.lock`; full `cargo build` was documented as verified (exit 0, all 53
  bins). Fresh docs-pass verification: `cargo check --workspace --all-features`
  and `uv run pytest -q` pass. Remaining gate: `clippy -D warnings` and
  `cargo test`.

---

## 5. Codev methodology
The project follows Codev (SPIDER-SOLO). Protocol: `codev/protocols/spider-solo/protocol.md`.
Specs in `codev/specs/`, plans in `codev/plans/`, reviews in `codev/reviews/`.
TDD agents (`tdd-tester`, `tdd-coder`, `tdd-refactorer`) live in `.claude/agents/`.
When a structural change here affects protocol docs, update them in the same pass.

## 6. Build health & known issues
**F9 remains resolved; the vendor workaround was removed on 2026-10-13.**

- The historical grammers 0.8/0.9 dependency on glass_pumpkin 1.x required the
  yanked core2 crate. The original workaround vendored core2 0.4.0.
- grammers 0.10 no longer uses core2. The unused vendor directory and Cargo
  patch have been removed; Cargo.lock and uv.lock are now tracked.
- grammers 0.12 (2026-12-14) depends on the stable glass_pumpkin 2.0.0, so the
  former `cargo update -p glass_pumpkin --precise 2.0.0-rc0` pin is gone and a
  plain `cargo update` is safe again.
- Keep all four grammers crates (grammers-client, grammers-session,
  grammers-tl-types, grammers-mtsender) on the same 0.x line (currently 0.12);
  their session, sender and TL types only fit together within one line.
- grammers 0.12 API notes: `Message::date()` returns `jiff::Timestamp` (convert
  with `chat::message_date`), `Peer`/`tl::enums::Chat`/`tl::enums::Dialog` gained
  `Community` variants (communities are skipped wherever a command filters
  chats), `UpdatesConfiguration` moved to grammers-mtsender, and the updates
  channel is bounded (100 by default; overflow is dropped with a warning).
- `rust-toolchain.toml` and CI select Rust 1.100.1. Use Cargo with
  `--locked` and uv with `--frozen`. Cargo currently reports a future
  incompatibility warning from upstream `proc-macro-error2 2.0.1`.
- MCP uses the native adapter. Behave runs the consultant executable.
  Browser example fixtures are independent of these offline checks.

## 7. Dependency upgrade log (2026-06)
- **Python (pyproject.toml):** all floors bumped to PyPI latest. The
  dependabot pip PRs (#29–#33: openai, pytest, pytest-cov, python-dotenv, ruff)
  were merged on GitHub; the 2 GitHub-Actions bumps (setup-python 5→6,
  setup-uv 5→7) were applied locally and pushed. ✅
- **Rust (Cargo.toml):** semver-**compatible** bumps applied — tokio 1.52,
  clap 4.6, bytes 1.12, qdrant-client 1.18, uuid 1.23, kube 3.1, tempfile 3.27. ✅
- **Rust breaking majors — historically deferred, completed in section 8**:
  grammers 0.9, async-openai 0.32→0.41, pyo3 0.24→0.29, kube 3→4, rand 0.8→0.10,
  schemars 0.8→1.2, reqwest 0.12→0.13, criterion 0.5→0.8, mysql_async 0.37,
  k8s-openapi 0.28. Do these on a branch with `cargo build`/`clippy`/`test`
  once F9 is resolved.

Everything validated to the extent this docs pass required: `cargo metadata --no-deps`
53-bin target-set match (main CLI + 52 `src/bin`), `cargo generate-lockfile`,
`cargo check --workspace --all-features`, `uv run pytest -q`, and `git diff --check`.


## 8. Dependency upgrade and branch consolidation (2026-10-13)

- All twelve current Dependabot branches were merged into local main.
- All 64 direct dependency entries were checked against registry latest stable:
  43 Rust runtime/dev libraries, 19 Python runtime/test libraries plus maturin,
  and Playwright. Transitive lockfile dependencies were updated within upstream
  constraints, with the glass_pumpkin prerelease exception described in section 6.
- Notable Rust versions: grammers 0.10.0, async-openai 0.42.2, reqwest 0.13.5,
  pyo3 0.29.3, rand 0.10.3, kube 4.2.0, k8s-openapi 0.28.0,
  mysql_async 0.37.1, criterion 0.8.2.
- Python SDKs now use OpenAI 3.29.0 and MCP 2.3.0; Playwright uses 1.64.0.
- KISS: existing API call sites were migrated directly. DRY: peer reference
  conversion/error mapping is shared in src/chat.rs, with two offline tests.
  Per-chat polling failures continue to be skipped rather than terminating bots.
- The prior Ruff rule set and Python/config file scope are explicit, preserving
  the existing CI lint/format policy despite expanded defaults in Ruff 0.17.
- Verification: cargo fmt, locked all-target/all-feature check, strict Clippy,
  full Rust tests (783 passed, 7 ignored), and all-binary build pass.
- A PyO3 wheel was built with maturin 1.15.0, installed into an isolated Python
  3.14 environment, imported, and exercised with datetime/reaction/message APIs.
  Python tests: 85 passed, 1 skipped; configured coverage passes (100%).
  Ruff lint and format checks pass (48 Python/config files).
- Playwright discovery: 10 tests; runnable smoke subset: 4 passed. Full suite:
  4 passed, 6 failed due to existing fixtures (example.invalid hostname,
  removed example.org heading, and changed IANA URL).
- Behave collection remains blocked by the pre-existing missing
  ai_project_consultant module. Live MCP also retains the missing-helper
  limitation documented in section 6.
- Version audit and before/after table:
  codev/reviews/dependency-upgrade-2026-10-13.md.
- Original history is preserved in refs/backups and a verified Git bundle;
  only local main is consolidated, with no force push.
