# Ops runbook

This doc covers monitoring/backup and helper bots used for ops. Everything here runs on Rust — main CLI subcommands (`cargo run -- ...`) or standalone binaries (`cargo run --bin ...`).

## N8N monitor

### Rust CLI (recommended)
```bash
cargo run -- n8n-monitor
```

Env:
- `N8N_URL`, `N8N_RESTART_COMMAND`
- Optional: `N8N_API_KEY`
- Optional alerts: `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID`
- `N8N_INSECURE_TLS=1` (or `true`) turns off certificate verification for a self-signed N8N certificate. Verification is on by default; any other value keeps it on.

### systemd template
`scripts/ops/n8n_monitor.service` is a template: update `WorkingDirectory`, `EnvironmentFile`, and `ExecStart`, then install:
```bash
sudo cp scripts/ops/n8n_monitor.service /etc/systemd/system/n8n_monitor.service
sudo systemctl daemon-reload
sudo systemctl enable --now n8n_monitor.service
```

## N8N backup

### Rust CLI
```bash
cargo run -- n8n-backup backup
cargo run -- n8n-backup list
cargo run -- n8n-backup cleanup
cargo run -- n8n-backup restore --file /srv/backups/n8n/n8n_backup_YYYYMMDD_HHMMSS.tar.gz
```

Cron template:
- `scripts/ops/n8n_backup_cron.sh` is a template; set `PROJECT_DIR` inside and add to crontab.

## Task Assistant bot (Rust)
```bash
cargo run --bin task_assistant_bot
```

Env:
- `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`
- `TASK_ASSISTANT_BOT_TOKEN`
- Required allowlist: `ALLOWED_USERS` (comma-separated user ids). The bot refuses to start when it is empty or an entry is not a positive integer.
- AI answers: `OPENAI_API_KEY`, `OPENAI_MODEL`
- `N8N_RESTART_COMMAND` (default `systemctl restart n8n`) is split on whitespace and run without a shell; the program name is looked up on `PATH`. The backup binary is `target/release/n8n_backup` (or `target/debug/`) under `PROJECT_ROOT` (default `.`). Both values come from the operator's environment, so keep that environment trusted.

## DevOps AI bot (Rust)
```bash
cargo run --bin devops_ai_bot
```

Config:
- `devops_bot.yml` (services + commands)
- `DEVOPS_BOT_CONFIG` to override config path

Env:
- `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`
- `DEVOPS_BOT_TOKEN` (or `TASK_ASSISTANT_BOT_TOKEN` / `TELEGRAM_BOT_TOKEN` fallback)
- Required allowlist: `DEVOPS_ALLOWED_USERS` (comma-separated user ids), merged with `bot.allowed_users` in `devops_bot.yml`. The bot refuses to start when both are empty.

## Upgrade notes: session lock and bot access

- **Session lock.** The lock is `TELEGRAM_LOCK_FILE` (default `telegram_session.lock`) in the directory of the session file. The old version locked a file relative to the working directory and deleted it on release. The two versions exclude each other only when they run from the directory that holds the session file.
- **Rollout.** Stop every process that uses the Telegram session, deploy, then start them again. Do not run old and new versions against one session at the same time.
- **Leftover lock files.** The new code never deletes the lock file. A lock file that no process holds blocks nothing, so a leftover `telegram_session.lock` can stay or be removed by hand.
- **Session file.** Created at mode `0600` on Unix. An existing file with group or other access is tightened to `0600`.
- **Bot access.** Both bots now fail closed. `ALLOWED_USERS` (Task Assistant) and `DEVOPS_ALLOWED_USERS` / `bot.allowed_users` (DevOps AI) must name at least one user. An empty list used to allow everyone.
- **Message output.** Task Assistant replies are plain text, split into messages of at most 4096 UTF-16 units.
