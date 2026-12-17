# Session ownership and privileged bots

## Upgrade with all MTProto clients stopped

Stop every client using the same session, including scheduled commands and
older releases. Verify they have exited before starting the new version. Older
versions could unlink a lock held by another process, so mixed versions cannot
guarantee exclusion. Use the same procedure for a rollback.

`TELEGRAM_SESSION_FILE` takes precedence over `TELEGRAM_SESSION_NAME`. The
default is `telegram_session.session`. Use an absolute path when working
directories differ. Initialization requires an existing parent directory.
Unix clients create the session file with mode `0600` and remove group and
other access from existing session files before opening SQLite.
Each session uses a persistent sidecar beside its canonical path, for example
`/data/account.session` uses `/data/account.lock`. An explicit
`TELEGRAM_LOCK_FILE` acquires an additional compatibility lock. A shared
legacy path also serializes unrelated sessions. Leave it unset once retired.
Keep these files on a filesystem with working advisory locks. Never delete or
replace them during use. Avoid hard-link aliases and external clients that
ignore these locks.

Rust callers acquire ownership through `get_client()` or `get_client_for_init()`.
Remove manual locking around them. `load_session()` and `create_session()`
return a `LockedSession` accepted by `TelegramClient::connect`. Drop any cloned
clients and update streams and call `client.shutdown().await?` to stop and join
the network runner. On early drop, the owner requests shutdown. The runner and
any surviving clients retain the lock until the last reference is gone.

## Authorize operators before startup

Task Assistant requires `ALLOWED_USERS`. DevOps combines the YAML list
`bot.allowed_users` with `DEVOPS_ALLOWED_USERS`. Use comma-separated positive
Telegram user IDs in environment variables. Leave unused variables unset.
Each bot rejects an empty effective list or any malformed entry. Restrict
access to configuration, executables and the working directory. Use private
chats because replies in group chats are visible to other members.

## Configure local commands

Prefer an absolute program and a list of arguments in `devops_bot.yml`.

```yaml
services:
  web:
    kind: command
    timeout: 10
    status_command:
      program: /usr/bin/printf
      args: ["%s", "active"]
```

The same format works for `log_command` and `restart_command`. Existing string
commands, including `N8N_RESTART_COMMAND`, are trusted local `/bin/sh -c`
templates. They retain quoting and pipelines. Keep commands in the foreground
and in their original process group. Telegram input selects a configured
service. Rust applies the optional case-insensitive literal log filter to the
last 64 KiB of each stream.

Operational commands require Unix. Timeouts and cancellation kill the process
group and reap the child. Restart deadlines are at least 30 seconds. Task
Assistant backups allow 300 seconds.

## Reconcile a restart or backup

Point the bots and n8n monitors at one private, persistent `OPS_STATE_DIR`
(default `$HOME/.local/state/telegram-reader/ops`). It must support advisory
locks and hard links. Each service key has one lock. Use `n8n` to coordinate
DevOps, Task Assistant and both automatic restart commands. Before launch,
the runner creates a receipt and links it to a per-service `.pending` file.
Receipts store the operation, service, request digest and local command
result. A request digest identifies a Telegram callback or a new automatic
restart attempt. Keep the receipt files to reject duplicate callbacks.

A timeout, signal, cancellation or crash can leave an unknown outcome. The
pending marker blocks subsequent disruptive operations for that service.
To reconcile, stop the bots and monitors. Inspect the matching `.pending`
file, verify that the child has exited and check service logs, health or backup
artifacts. The exit code reports only the local command result. Move the
`.pending` file to an audit directory only after resolving the outcome. Keep
the `.receipt` and `.lock` files in place. Start the bots and monitors. Use a
fresh request only if the action is still needed.

## Shutdown and monitoring

SIGTERM and Ctrl+C stop polling and monitoring. Each privileged bot uses
eight workers with 16 queued updates apiece to apply backpressure.
`OPS_DRAIN_SECONDS` limits the time to finish in-flight work (default 30,
maximum 3600). If interrupted, inspect the service and backup state before
retrying. Killing a local process cannot undo a remote operation.
DevOps retries failed alerts at the next check and starts cooldown only after
successful delivery. A failed recovery notification stays due. Monitor failure
is logged with degraded readiness and stops the dispatcher.
