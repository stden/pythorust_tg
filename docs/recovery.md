# Durable consumers and recovery

## Deployment

Use one host and one poller per Telegram credential. Stop older clients and
scheduled tasks first. Follow [session and operation ownership](ownership.md)
before restarting or rolling back. The two MTProto consumers require separate
authorized sessions if run concurrently.

1. Back up MySQL, the Telegram session, the current indexes and any existing
   queue. Preserve WAL files with their database or use the SQLite backup
   API. Keep the queue on persistent local storage that supports file locking.
   Do not share it across network filesystems. It contains cleartext messages,
   peer access hashes, replies and remote receipts. Protect the entire directory.
2. Set `TELEGRAM_QUEUE_FILE` to an absolute path, for example
   `/var/lib/telegram-reader/telegram-jobs.sqlite3`. The default is
   `telegram-jobs.sqlite3` in the working directory. Reusing the same file is
   essential. Moving or losing it can lose pending jobs and deduplication state.
   The four consumers automatically apply [the SQLite schema](../migrations/sqlite/001_inbox.sql).
   Existing grammers storage already uses libsql. A separate local file keeps
   acceptance independent of MySQL and avoids making autoanswer or Linear
   require a database server.
3. For sales and credit, apply [002](../migrations/002_create_bot_tables.sql)
   and [003](../migrations/003_bot_history.sql) in order. Both binaries run
   those idempotent statements at startup and require MySQL then. Community
   needs 002. New tables assume the existing 002 schema, including the
   auto-increment message row ID. Compare existing installations before rollout.
   DDL can commit one statement at a time. Fix the cause and rerun after an
   interruption. Rollback uses the former binaries and retained tables.
   Preserve new rows for reconciliation before restoring a backup.
4. Start consumers with a supervisor that reports failure and restarts exited
   processes. Configure `TELEGRAM_DRAIN_SECONDS` between 1 and 120, default 20.
   Optional `METRICS_ADDR` enables the Prometheus endpoint. For remote
   destinations and LightRAG follow the [index migration](indexing.md).

## What is accepted

| Service | Transport and recovery |
| --- | --- |
| `autoanswer`, `linear` | grammers 0.12.0 MTProto. A stream notification starts ordered history catch-up for that dialog. Startup and periodic scans enumerate all accessible dialogs. |
| `sales_bot`, `credit_expert_bot` | teloxide 0.17.0 Bot API. The application polls up to 50 updates and advances the next request offset only after durable acceptance of each preceding update. |

The MTProto consumers record the first activation time. They seed each dialog
from the newest message before activation, then use exclusive oldest-first
history. This deliberately prevents replies to the whole pre-installation
archive. Keep the host clock synchronized. First activation and a restored
queue have different baselines. During catch-up a crash can repeat a page.
The event insert and the dialog cursor commit together. Messages older than
the durable position cannot shift it backwards. Outgoing, unsupported and
service messages are skipped. Linear also filters senders and command text.

In the installed grammers code, `UpdatesReceiver::create` loads previous
state for catch-up or initializes state. Gap repair depends on cached peers.
`UpdateStream::sync_update_state` explicitly saves the message box, which
can already include buffered updates. The SDK offers no per-event application
acknowledgement. Application history is therefore authoritative, including
after a dropped wakeup. Deleted messages, inaccessible dialogs, edits during
an outage and unavailable history may be unrecoverable. A failing history
read retains the last committed position.

The stock teloxide polling listener tracks the last update of a returned
batch before application handlers necessarily finish. Here the next
`getUpdates` request acknowledges earlier updates. A restart starts at
offset zero to ask for remaining unconfirmed updates. A crash between SQL
commit and that request causes a safe duplicate. An unreadable update
prevents advancement. Bot API retention and any other consumer sharing
the token limit recovery. The Bot API has no general history replay here.

The canonical message key includes authenticated account, signed dialog
and message ID. Each service has a separate queue scope. New-message events
deduplicate on message identity. Edits use a distinct revision key and are
recorded as skipped by conversational consumers to avoid repeated answers
or duplicate issues. Archive and index jobs replace derived content on edits.
Bot API commands other than /start and unsupported or bot-originated inputs
are recorded as skipped.

## Processing and delivery

The worker claims the oldest unfinished event per chat inside an immediate
SQLite transaction. An owner token fences stale workers. Four independent
chats can progress concurrently. A job has a 120-second work deadline and
a 180-second lease. Expired processing leases are recoverable. Retryable
failures back off exponentially for up to eight claims, respecting a longer
provider delay where available. Permanent errors and exhausted attempts
become `failed`. Later events may proceed after failure. An unknown
delivery blocks that chat pending review. Network calls run outside SQL
transactions.

The sales and credit history key includes the authenticated account, chat,
user and current session. A /start rotates only that conversation. An
incoming row and its key commit together. The 20 preceding rows are ordered
by unique insertion ID, excluding the current row. The `context_order` index
matches the equality predicates followed by the row range. Ambiguous old
rows remain available for analytics and are excluded from model context.
Only map old records with independently verified account, chat and session
IDs. The model and SHA-256 prompt digest are recorded on the incoming key.
A conservative UTF-8 byte upper bound for byte-level BPE leaves room for
framing and output. The context cap is 32,768 for gpt-4o variants and 3,000
otherwise. This can underuse a context window. Oversized mandatory inputs
fail explicitly. Display truncation is separate. Plain replies split at
scalar boundaries with a conservative 4096 UTF-16 unit limit.

Generated text is saved before sending. A provider call can repeat after a
crash **before** its answer is saved. Each chunk and Linear mutation has
one action key per job. Its request and the `sending` transition commit
together. A confirmed Telegram message ID or Linear JSON receipt allows a
retry to resume with the next step, including repairing a missing MySQL log
row without resending. Linear issue creation and the subsequent reply use
different keys. Definite rejection permits retry. A lost confirmation,
interruption or failed receipt commit leaves an uncertain outcome. Lease
recovery changes abandoned sends to `unknown`. External writes have no
end-to-end exactly-once guarantee.

## Resolving an uncertain outcome

Inspect the same queue file as the affected service. Use a read-only
SQLite client to check outstanding jobs and action keys.

```sql
SELECT j.id, j.scope, j.chat, j.message, j.state, j.attempts, j.reason,
       a.kind, a.remote
FROM jobs j LEFT JOIN actions a ON a.job = j.id
WHERE j.state IN ('failed', 'unknown', 'sending')
ORDER BY j.id;
```

Check the actual chat or Linear project and any in-flight requests first.
Leave the job blocked if evidence is inconclusive. The following examples
show mutually exclusive operator decisions. Substitute the actual values.
Only an unknown job with an unresolved action can be changed.

```sh
# Confirmed send, with the actual Telegram message ID
telegram_reader resolve-delivery --service sales_bot --account 123 --job 17 --kind reply:0 --confirmed 891
# Confirmed issue, with a receipt matching the created issue
telegram_reader resolve-delivery --service linear --account 234 --job 18 --kind issue \
  --confirmed '{"id":"actual-id","identifier":"ENG-7","title":"Actual title","url":"https://linear.app/example/issue/ENG-7"}'
# Only with positive evidence the action never took effect
telegram_reader resolve-delivery --service autoanswer --account 345 --job 19 --kind reply:0 --not-sent
```

The operator decision atomically requeues the job. A confirmed action is
reused. The last option authorizes a fresh attempt. Investigate permanent
failures separately. Keep the original data until reconciliation is complete.
There is no automatic deletion policy. Monitor free space and retain enough
history for deduplication when planning archival.

## Shutdown and monitoring

SIGTERM or Ctrl+C stops new fetches and claims and allows active work to
drain. A timeout leaves durable leases or send fences for recovery. The
MTProto owner then stops the runner. Transport failures surface to the
supervisor. Community game rounds remain in memory. An incomplete community
event can be redelivered after a drain timeout, so review external effects
first. Other CLI tools, manual sends, moderation and MCP are outside the
four-consumer queue.

The process registry records event stages in `telegram_event_total`, depth,
oldest age and worker state in `telegram_queue`, and wait and call latency
plus retries in `telegram_provider_seconds` and `telegram_provider_retries_total`
for the custom provider adapters. HTTP time is measured to response headers.
Read and request deadlines also bound body consumption. The OpenAI SDK paths
have HTTP deadlines but lack the same header-level instrumentation.
[Destination metrics](indexing.md) use stage names. Keep message and chat
IDs in traces, outside metric labels. This instrumentation does not replace
process supervision or a production load test.
