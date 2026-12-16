# Python wheel, MCP and offline behavior tests

## Build and verify

Start in the repository root with the pinned Rust toolchain, uv, CPython 3.11 or newer and the usual Rust build dependencies. CI uses CPython 3.15. The following commands create a fresh environment and install the wheel built from this checkout.

```bash
scratch="$(mktemp -d)"
export UV_PROJECT_ENVIRONMENT="$scratch/venv"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

uv sync --frozen --no-install-project --dev
uv run --no-sync maturin build --locked --out "$scratch/dist"
uv pip install --python "$UV_PROJECT_ENVIRONMENT/bin/python" --no-deps --force-reinstall "$scratch"/dist/*.whl
uv run --no-sync python -I tests/wheel_contract.py
uv run --no-sync python -m pytest -q tests/test_mcp_sdk_compatibility.py
```

The frozen sync installs dependencies before the wheel. The wheel check verifies that an extension loader imported the native module from this interpreter's environment. It checks public exports, text and datetime conversions, analytics, chat resolution, session paths, and errors from both native Telegram operations against a missing session. A missing extension now fails import. Rebuild stale editable installations with `uv sync --frozen --reinstall-package my-telegram`.

Maturin selects the Cargo `python` feature and PyO3's `extension-module` mode with default features disabled. This builds the library and PyO3 extension without the Kubernetes tools. The extension still links the shared application library and its service dependencies. Test and lint packages and the pinned Maturin build tool belong to the uv development group. The source distribution includes the workspace crates, lockfiles, SQL migrations and prompts. Run `uv run --no-sync maturin sdist --out "$scratch/dist"` to generate it.

## MCP stdio

Run `uv run --no-sync telegram-reader-mcp` from the directory containing `config.yml` and `.env`. Alternatively use `python -m telegram_reader.mcp` with the wheel installed. The repository launcher `mcp_telegram_server.py` remains available and reads chat configuration beside the script. Run it from the repository root to keep session and chat configuration together.

- `list_configured_chats` and `resource://telegram/chats` expose configured aliases, types, identifiers and titles locally. A missing file yields an empty list. Malformed YAML raises a configuration error.
- `fetch_recent_messages` accepts an alias, `@username` or numeric user ID. Messages are newest first. `MCP_TELEGRAM_LIMIT` defaults to 50. `MCP_TELEGRAM_MAX_LIMIT` defaults to 200.
- `send_message` accepts the same targets, text, an optional `reply_to` ID and `silent`. A send must fit one Telegram message. Blank text and text exceeding 4096 UTF-16 units are rejected.

Fetching and sending require an authorized Rust CLI session. Use the same `TELEGRAM_SESSION_FILE` as the CLI, preferably an absolute path. Existing Telethon database files use a different format. Keep those separate and initialize the Rust session with the CLI's `init-session` command when needed. The SDK server uses the ordinary shared session lock. Only contention before an operation can trigger a retry, for up to ten seconds at the `MCP_TELEGRAM_LOCK_RETRY` interval (default 0.25 seconds). A nonpositive interval fails immediately. After acquisition the operation has a 60-second timeout and the Rust runner is shut down. A disconnected client or timeout does not establish that a send failed. Check Telegram before resubmitting.

The public Python operations `await telegram_reader.fetch_messages(chat, limit=50)` and `await telegram_reader.send_message(chat, text, reply_to=None, silent=False)` accept a chat string or a resolved `ChatTarget`. They run native work off the asyncio event loop. Messages and send results expose `to_dict()`. The wheel also exports the existing analytics and formatting functions, plus `message_limit()` for the effective CLI limit.

## Full compatibility suite

Install Bash and jq for the workflow contract tests. Build the actual executables used by the process tests in the same shell.

```bash
cargo build --locked --no-default-features \
  --bin telegram_reader --bin linear_bot --bin ai_project_consultant \
  --bin n8n_backup --bin task_assistant_bot --bin sales_bot --bin credit_expert_bot
uv run --no-sync python -m pytest --cov --cov-report=term-missing -q
uv run --no-sync behave
uv run --no-sync ruff check .
uv run --no-sync ruff format --check .
```

At baseline `f36885c`, copied autoanswer and Linear logic passed its own tests. The MCP registration test injected missing product modules, while direct startup failed to import `chat_export_utils`. Behave collection stopped at the removed `ai_project_consultant` module.

The replacement tests exercise the production CLI, the installed extension, the MCP SDK over stdio, and loopback HTTP fixtures. The consultant scenarios inspect the actual chat-completion requests for retrieved Markdown and history. The n8n scenarios inspect real temporary archives. Operational scenarios verify fail-closed startup. Rust tests cover message filtering, callbacks and command supervision. Sales and credit scenarios inspect the same prompt files compiled into the bots and exercise startup and native session analytics. Exact model-generated dialogue, real Telegram delivery, privileged server operations and live database behavior are outside this offline suite. The old Python step definitions generated their own dialogue and maintained their own in-memory bot database.

The configured Python coverage percentage covers the Ollama and prompt helpers in `integrations`. It excludes the other provider helpers, chat analysis, native bindings, MCP and Rust binaries. The separate wheel, stdio and executable tests exercise these product boundaries directly.

The [historical dialogue evaluation cases](evaluation/sales-dialogues.md) preserve both original feature files, map their assertions to the Rust checks and identify which questions need provider evaluation.
