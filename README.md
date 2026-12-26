# 🤖 Telegram Automation Toolkit (Rust-first)

Rust-first toolkit for Telegram automation. High-speed chat exports, AI auto-responder, reactions/digests/moderation/CRM parsing, LightRAG indexing, and ops helpers (N8N monitor/backup, HTTP bench, site monitor, k8s dashboard). Python remains only for legacy analysis/MCP/helpers while migration continues.

## 📦 What you get
- Chat export and insights: Markdown exports with reactions/media, active chat listing, AI-powered analysis and digests, optional cleanup of low-engagement posts.
- AI automation: auto-responder, digest summarization, profanity stats/moderation, CRM/contact parsing, user hunting by keywords, viral question sender.
- Reactions and hygiene: targeted likes, reaction blasts from ids/links/files, delete Zoom invites, delete unanswered or low-reaction posts.
- DevOps and ops: N8N monitor + backups, HTTP benchmark, site availability monitor, k8s dashboard, Prometheus metrics for CLI commands.
- RAG and data: LightRAG indexer over Telegram history/MySQL, chat indexing and search helpers.
- Bots: Rust bots with MySQL logging and A/B prompts — Sales, Credit Expert, AI Project Consultant, Task Assistant, DevOps AI, Community Game.

### Related reading

[What gets replies in Telegram: 25,768 messages analysed (in Russian)](https://money.hara.center/communication-rules/)

## ⚡ Why Rust
- grammers-based MTProto client: faster and leaner than Python clients.
- Type-safe async pipeline with clear error handling.
- A persistent advisory lock protects each session file across cooperating clients.
- Tracing + Prometheus metrics for observability.

## 🛠️ Install

### Rust (recommended)
```bash
cargo build --locked --release
# binaries land in target/release
```

Rust 1.100.1 is pinned. For the main CLI alone, use
`cargo build --locked --no-default-features --bin telegram_reader`.
See [AGENTS.md](AGENTS.md) for optional features.

**Before upgrading**, stop older session clients, back up data and review
[session and operation ownership](docs/ownership.md), [durable job recovery](docs/recovery.md)
and [index migration](docs/indexing.md). Privileged bots require explicit
allowlists. Keep session, queue and operation files in private persistent directories.

### Python (legacy analysis/MCP/helpers)
```bash
brew install uv   # or pip install uv
uv sync --frozen  # install the locked environment and extension
```

## ⚙️ Configure
1) Get Telegram API credentials at https://my.telegram.org/ (API_ID, API_HASH, phone).
2) Copy `.env.example` to `.env` and fill the basics:
```env
TELEGRAM_API_ID=your_api_id
TELEGRAM_API_HASH=your_api_hash
TELEGRAM_PHONE=your_phone_number
TELEGRAM_SESSION_NAME=telegram_session
TELEGRAM_SESSION_FILE=telegram_session

OPENAI_API_KEY=sk-...
OPENAI_MODEL=gpt-4o-mini
LINEAR_API_KEY=lin_api_...

# Ops / N8N / bots
N8N_URL=https://n8n.example.com
N8N_API_KEY=...
TELEGRAM_BOT_TOKEN=...
TELEGRAM_CHAT_ID=...
TASK_ASSISTANT_BOT_TOKEN=...
AI_CONSULTANT_BOT_TOKEN=...

# MySQL for bots/analytics
MYSQL_HOST=localhost
MYSQL_PORT=3306
MYSQL_DATABASE=pythorust_tg
MYSQL_USER=pythorust_tg
MYSQL_PASSWORD=...
```
3) Initialize the configured session once. The default file is `telegram_session.session`.
```bash
cargo run --bin telegram_reader -- init-session
```
4) Map your chats in `config.yml` (aliases → channel/user id or username):
```yaml
chats:
  my_channel:
    type: channel
    id: your_channel_id
  my_user:
    type: username
    username: example_name
```

## 🚀 Usage (Rust CLI `telegram_reader`)

### Chat export and listing
```bash
cargo run --bin telegram_reader -- list-chats --limit 20 --filter channels
cargo run --bin telegram_reader -- active-chats --limit 20
cargo run --bin telegram_reader -- dialogs --limit 50 --format table --output dialogs.yaml
cargo run --bin telegram_reader -- read chat_alpha --limit 3000 --delete-unengaged
cargo run --bin telegram_reader -- tg chat_alpha --limit 200
cargo run --bin telegram_reader -- export username --limit 300 --output chat.md
cargo run --bin telegram_reader -- delete-zoom username --limit 3000
```

### AI automation and analysis
```bash
OPENAI_API_KEY=sk-... cargo run --bin telegram_reader -- auto-answer --model gpt-4o-mini
cargo run --bin telegram_reader -- digest chat_alpha --hours 24 --limit 500 --model gpt-4o-mini
cargo run --bin telegram_reader -- analyze @channel --provider openai --limit 800 --days 30 --output-format both --prompt prompts/chat_categorizer.md
cargo run --bin telegram_reader -- crm chat_alpha --limit 100 --export-csv contacts.csv --model gpt-4o-mini
cargo run --bin telegram_reader -- hunt --chats chat1,chat2 --keywords "jobs,vacancy" --required "python" --exclude "spam" --days 30 --export-csv results.csv --top 50
```

### Reactions and moderation
```bash
cargo run --bin telegram_reader -- react --chat chat_alias --ids 123,124,125 --emoji "🔥" --delay-ms 600 --dry-run
cargo run --bin telegram_reader -- react --chat chat_alias --file ids.txt --recent 20 --user-id 123456 --emoji "🔥"
cargo run --bin telegram_reader -- like --chat chat_alias --user target_user --emoji "❤️" --limit 200
cargo run --bin telegram_reader -- moderate chat_alpha --delete --warn
cargo run --bin telegram_reader -- profanity-stats chat_alpha --limit 1000
cargo run --bin telegram_reader -- n8n-monitor
cargo run --bin telegram_reader -- n8n-backup backup
```

### Additional binaries
```bash
# Delete your unanswered messages
cargo run --bin delete_unanswered -- --all --limit 500 --hours 1

# LightRAG index/query
cargo run --bin lightrag -- --index --limit 3000
cargo run --bin lightrag -- --query "who is looking for designers?" --mode hybrid --results 5

# Message indexing and search helpers
cargo run --bin index_messages -- index --limit 2000
cargo run --bin search_messages -- chat_alpha "linear bug" --limit 200

# HTTP bench / site monitor / k8s dash
cargo run --bin http_bench -- https://api.example.com -c 100 -d 10
cargo run --bin site_monitor -- watch --interval 60 https://example.com
cargo run --bin k8s_dash -- pods default
```

### Bots and ops
```bash
# Rust Sales Bot with MySQL logging and A/B prompts
cargo run --bin sales_bot

# Other Rust bots and ops tools
cargo run --bin credit_expert_bot
cargo run --bin ai_project_consultant -- --mode interactive
cargo run --bin task_assistant_bot
cargo run --bin telegram_reader -- n8n-monitor
cargo run --bin telegram_reader -- n8n-backup backup
```
Apply MySQL migration 002 for Community Game. Sales and Credit apply
002 and 003 at startup. See [schema and deployment steps](docs/recovery.md).
Use [the installed wheel](docs/python-contract.md) for MCP.

## 🗂️ Project layout
```
crates/                 # Shared identities, text limits and durable queue
src/                    # Rust library + CLI commands
src/bin/                # 52 specialized binaries grouped by category
prompts/                # System prompts used by analyzers/bots
chat_analysis/          # Legacy Python analyzer
migrations/             # MySQL and SQLite schema migrations
scripts/ops/            # systemd/cron helper templates
docs/                   # Operator and engineering documentation
codev/                  # Specs, plans, protocols, reviews
.claude/agents/         # Agent configs (mirrors codev/agents)
```

## 📊 Capability matrix
| Feature | Rust CLI | Python (legacy) | Status |
|---------|----------|-----------------|--------|
| Chat export to Markdown | ✅ | Removed legacy scripts | Stable |
| AI auto-responder | ✅ | — | In progress (Rust improvements planned) |
| Linear integration | ✅ | Removed legacy helper | Stable |
| Reactions/likes | ✅ | — | Stable |
| Delete Zoom / cleanup | ✅ | Removed legacy scripts | Stable |
| AI digest / analysis | ✅ | Legacy analyzer | Stable |
| CRM parsing / user hunt | ✅ | — | New |
| N8N monitor/backup | ✅ CLI | Shell/systemd templates only | Stable |
| LightRAG indexing | ✅ | — | New |
| K8s dashboard / HTTP bench / site monitor | ✅ | — | Stable |
| Gifts / Stories API | 🔜 | — | Planned |

## 🔒 Security
- Session files contain Telegram auth tokens — keep them private.
- Secrets live in `.env`; never commit them.
- A persistent advisory lock protects each session file across cooperating clients.

## 🧪 Development and testing
```bash
cargo fmt --all -- --check
cargo test --locked -p telegram-core -p telegram-queue
cargo nextest run --locked --workspace --all-features
cargo test --locked --workspace --doc --all-features
```

Follow [the CI commands](docs/github-actions-performance.md) for Clippy and
database checks. [Python, MCP and Behave](docs/python-contract.md) require
an installed wheel and seven CLI fixtures. See the [verification report](docs/reliability-checklist.md)
for coverage scope and measured timings.

## 📚 Documentation
- `AGENTS.md` — living architecture map, reorganization plan, and codev structure.
- `CLAUDE.md` — Rust-first engineering guidelines and CLI reference.
- `docs/configuration.md` — full `.env` reference + copy-paste quick-starts (Telegram/AI/N8N/MySQL/etc.).
- `docs/operations.md` — ops runbook (N8N monitor/backup + `scripts/ops/` templates).
- `docs/testing.md` — testing playbook for bots and data flows.
- `docs/architecture.md` — 🏗️ visual textbook: C4 context/containers, components, sequences, ER schema, CI (Mermaid).
- `docs/github-actions-performance.md` — CI/CD speed playbook: what works in GitHub Actions and why.
- `codev/plans/0006-development-roadmap.md` — current priorities and roadmap.
- `codev/` — protocols, specs, plans, and reviews (SPIDER-SOLO).
