//! Single-host durable work queue. Network futures never run under a DB lock.
use anyhow::{ensure, Context, Result};
use futures::{stream::FuturesUnordered, StreamExt};
use libsql::{params, Builder, Connection, TransactionBehavior::Immediate};
use prometheus::{register_int_counter_vec, register_int_gauge_vec, IntCounterVec, IntGaugeVec};
use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
type RunFuture<'a> = Pin<&'a mut (dyn Future<Output = Result<()>> + 'a)>;
type RunHandler<'a> = &'a (dyn Fn(Arc<Job>) -> BoxFuture<'a, Result<()>> + 'a);
type PrepareFuture<'a> = Pin<&'a mut (dyn Future<Output = Result<String>> + 'a)>;
type SendFn<'a> = Box<dyn FnOnce(String) -> BoxFuture<'a, Result<String, DeliveryError>> + 'a>;
use tokio::{
    sync::Mutex,
    time::{interval, timeout},
};
use uuid::Uuid;

const LEASE: i64 = 180;
const MAX_IN_FLIGHT: usize = 4;
static STAGES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "telegram_event_total",
        "Durable event and delivery transitions",
        &["stage"]
    )
    .expect("event metrics")
});
static QUEUE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "telegram_queue",
        "Pending items and age of oldest pending event",
        &["measure"]
    )
    .expect("queue metrics")
});
struct HealthGuard(prometheus::IntGauge);
impl Drop for HealthGuard {
    fn drop(&mut self) {
        self.0.set(0);
    }
}
fn count(stage: &str) {
    STAGES.with_label_values(&[stage]).inc();
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Clone)]
pub struct Queue {
    conn: Arc<Mutex<Connection>>,
    scope: String,
    drain: Duration,
    worker_timeout: Duration,
}
pub struct Job {
    queue: Queue,
    owner: String,
    id: i64,
    attempts: i64,
    pub chat: i64,
    pub message: i64,
    pub payload: String,
}
#[derive(Debug)]
pub struct Receipt {
    pub text: String,
    pub remote: String,
}
/// Only classify a failure as rejected if the provider definitely did not act.
#[derive(Debug)]
pub enum DeliveryError {
    RateLimited(Duration),
    Rejected(String),
    Unknown(String),
}

#[derive(Debug)]
pub struct RetryAfter(pub Duration);
impl std::fmt::Display for RetryAfter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limited for {:?}", self.0)
    }
}
impl std::error::Error for RetryAfter {}

#[derive(Debug)]
pub struct Permanent(pub String);
impl std::fmt::Display for Permanent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Permanent {}

impl Queue {
    pub async fn open(path: impl AsRef<Path>, scope: &str) -> Result<Self> {
        Self::open_path(path.as_ref(), scope).await
    }

    async fn open_path(path: &Path, scope: &str) -> Result<Self> {
        let db = Builder::new_local(path).build().await?;
        let conn = db.connect()?;
        conn.busy_timeout(Duration::from_secs(3))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )
        .await?;
        conn.execute_transactional_batch(include_str!("../../../migrations/sqlite/001_inbox.sql"))
            .await?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            scope: scope.into(),
            drain: Duration::from_secs(20),
            worker_timeout: Duration::from_secs(120),
        })
    }
    pub fn with_drain_timeout(mut self, deadline: Duration) -> Self {
        self.drain = deadline;
        self
    }
    pub fn with_worker_timeout(mut self, deadline: Duration) -> Self {
        self.worker_timeout = deadline;
        self
    }
    pub async fn cursor(&self, chat: i64) -> Result<Option<i64>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT position FROM positions WHERE scope=? AND chat=?",
                params![self.scope.as_str(), chat],
            )
            .await?;
        Ok(rows.next().await?.map(|row| row.get(0)).transpose()?)
    }

    /// The caller supplies contiguous oldest-first history. Live edits do not
    /// advance a history cursor. The Bot API uses its own batch acknowledgement.
    pub async fn ingest(
        &self,
        chat: i64,
        message: i64,
        event: &str,
        payload: &str,
        position: Option<i64>,
        skip: Option<&str>,
    ) -> Result<bool> {
        count("received");
        let conn = self.conn.lock().await;
        let tx = conn.transaction_with_behavior(Immediate).await?;
        let state = if skip.is_some() { "skipped" } else { "pending" };
        let inserted = tx
            .execute(
                "INSERT INTO jobs(scope,event,chat,message,payload,state,reason)
          VALUES(?,?,?,?,?,?,?) ON CONFLICT(scope,event) DO NOTHING",
                params![
                    self.scope.as_str(),
                    event,
                    chat,
                    message,
                    payload,
                    state,
                    skip
                ],
            )
            .await?;
        if let Some(pos) = position {
            tx.execute(
                "INSERT INTO positions(scope,chat,position) VALUES(?,?,?)
                ON CONFLICT(scope,chat) DO UPDATE SET position=max(position,excluded.position)",
                params![self.scope.as_str(), chat, pos],
            )
            .await?;
        }
        tx.commit().await?;
        count(if inserted == 0 {
            "duplicate"
        } else if skip.is_some() {
            "skipped"
        } else {
            "persisted"
        });
        Ok(inserted != 0)
    }
    async fn claim(&self, at: i64) -> Result<Option<Job>> {
        let conn = self.conn.lock().await;
        let tx = conn.transaction_with_behavior(Immediate).await?;
        let n = tx
            .execute(
                "UPDATE jobs SET state='unknown',reason='lost confirmation',owner=NULL
          WHERE scope=? AND state='sending' AND available<=?",
                params![self.scope.as_str(), at],
            )
            .await?;
        STAGES.with_label_values(&["unknown"]).inc_by(n);
        let token = Uuid::new_v4().to_string();
        let row=tx.query("UPDATE jobs SET owner=?1,state='processing',attempts=attempts+1,available=?2
          WHERE id=(SELECT j.id FROM jobs j WHERE scope=?3 AND state IN ('pending','retry','processing') AND available<=?4
          AND NOT EXISTS (SELECT 1 FROM jobs earlier WHERE earlier.scope=j.scope
            AND earlier.chat=j.chat AND earlier.id<j.id AND earlier.state NOT IN ('completed','skipped','failed'))
          ORDER BY j.id LIMIT 1) RETURNING id,chat,message,payload,attempts",
          params![token.as_str(),at+LEASE,self.scope.as_str(),at]).await?.next().await?;
        let job = if let Some(row) = row {
            Some(Job {
                queue: self.clone(),
                owner: token,
                id: row.get(0)?,
                chat: row.get(1)?,
                message: row.get(2)?,
                payload: row.get(3)?,
                attempts: row.get(4)?,
            })
        } else {
            None
        };
        tx.commit().await?;
        Ok(job)
    }
    async fn measure(&self) -> Result<()> {
        let conn = self.conn.lock().await;
        let row = conn
            .query(
                "SELECT count(*),coalesce(unixepoch()-min(created),0) FROM jobs
            WHERE scope=? AND state NOT IN ('completed','skipped','failed')",
                [self.scope.as_str()],
            )
            .await?
            .next()
            .await?
            .context("missing queue metrics row")?;
        for (i, key) in ["depth", "oldest_seconds"].into_iter().enumerate() {
            QUEUE.with_label_values(&[key]).set(row.get(i as i32)?);
        }
        Ok(())
    }

    /// Observe the transport and each worker. Stop polling immediately, then
    /// allow bounded draining. Dropped send futures leave a durable sending fence.
    pub async fn run<I, H, F, S>(&self, ingest: I, handle: H, stop: S) -> Result<()>
    where
        I: Future<Output = Result<()>>,
        H: Fn(Arc<Job>) -> F,
        F: Future<Output = Result<()>>,
        S: Future<Output = Result<()>>,
    {
        let mut ingest = std::pin::pin!(ingest);
        let mut stop = std::pin::pin!(stop);
        let dispatch = |job: Arc<Job>| -> BoxFuture<'_, Result<()>> { Box::pin(handle(job)) };
        self.run_inner(ingest.as_mut(), &dispatch, stop.as_mut())
            .await
    }

    async fn run_inner(
        &self,
        mut ingest: RunFuture<'_>,
        handle: RunHandler<'_>,
        mut stop: RunFuture<'_>,
    ) -> Result<()> {
        let mut pending = FuturesUnordered::new();
        let mut tick = interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut measure = interval(Duration::from_secs(10));
        let health = QUEUE.with_label_values(&["worker_up"]);
        let health_guard = HealthGuard(health);
        health_guard.0.set(1);
        let result = 'workers: loop {
            tokio::select! {
                biased;
                result = &mut stop => break result,
                result = &mut ingest => {
                    break result.and_then(|_| anyhow::bail!("transport stopped unexpectedly"));
                }
                Some(done) = pending.next(), if !pending.is_empty() => {
                    if let Err(err) = done { break Err(err); }
                    tick.reset_immediately();
                }
                _ = measure.tick() => {
                    if let Err(err) = self.measure().await { break Err(err); }
                }
                _ = tick.tick(), if pending.len() < MAX_IN_FLIGHT => {
                    while pending.len() < MAX_IN_FLIGHT {
                        let job = match self.claim(now()).await {
                            Ok(Some(j)) => Arc::new(j),
                            Ok(None) => break,
                            Err(err) => break 'workers Err(err),
                        };
                        let work = handle(job.clone());
                        let worker_timeout = self.worker_timeout;
                        pending.push(async move {
                            let outcome = timeout(worker_timeout, work)
                                .await.unwrap_or_else(|e| Err(e.into()));
                            job.finish(outcome, now()).await
                        });
                    }
                }
            }
        };
        drop(health_guard);
        let drain = async {
            let mut first = Ok(());
            while let Some(done) = pending.next().await {
                if first.is_ok() {
                    first = done;
                }
            }
            first
        };
        timeout(self.drain, drain)
            .await
            .context("worker drain expired; review unconfirmed actions")??;
        result
    }
}
impl Job {
    /// Returns an earlier confirmed receipt on recovery. A newly prepared action
    /// and the sending state commit together before entering the network future.
    pub async fn effect<P, S, F>(&self, kind: &str, prepare: P, send: S) -> Result<Receipt>
    where
        P: Future<Output = Result<String>>,
        S: FnOnce(String) -> F,
        F: Future<Output = Result<String, DeliveryError>>,
    {
        let mut prepare = std::pin::pin!(prepare);
        let send_fn: SendFn<'_> = Box::new(|text| Box::pin(send(text)));
        self.effect_inner(kind, prepare.as_mut(), send_fn).await
    }

    async fn effect_inner(
        &self,
        kind: &str,
        prepare: PrepareFuture<'_>,
        send: SendFn<'_>,
    ) -> Result<Receipt> {
        let previous = {
            let conn = self.queue.conn.lock().await;
            let mut rows = conn
                .query(
                    "SELECT body,remote FROM actions WHERE job=? AND kind=?",
                    params![self.id, kind],
                )
                .await?;
            rows.next().await?
        };
        let text = match previous {
            Some(row) => {
                let text = row.get(0)?;
                if let Some(remote) = row.get::<Option<String>>(1)? {
                    return Ok(Receipt { text, remote });
                }
                text
            }
            None => prepare.await?,
        };
        {
            let conn = self.queue.conn.lock().await;
            let tx = conn.transaction_with_behavior(Immediate).await?;
            self.transition(&tx, "processing", "sending").await?;
            tx.execute(
                "INSERT INTO actions(job,kind,body) VALUES(?,?,?) ON CONFLICT(job,kind) DO NOTHING",
                params![self.id, kind, text.as_str()],
            )
            .await?;
            tx.commit().await?;
        }
        let outcome = send(text.clone()).await;
        let conn = self.queue.conn.lock().await;
        let tx = conn.transaction_with_behavior(Immediate).await?;
        match outcome {
            Ok(remote) => {
                self.transition(&tx, "sending", "processing").await?;
                ensure!(
                    tx.execute(
                        "UPDATE actions SET remote=? WHERE job=? AND kind=? AND remote IS NULL",
                        params![remote.as_str(), self.id, kind]
                    )
                    .await?
                        == 1,
                    "receipt conflict"
                );
                tx.commit().await?;
                count("delivered");
                Ok(Receipt { text, remote })
            }
            Err(DeliveryError::RateLimited(wait)) => {
                self.transition(&tx, "sending", "processing").await?;
                tx.commit().await?;
                Err(RetryAfter(wait).into())
            }
            Err(DeliveryError::Rejected(reason)) => {
                self.transition(&tx, "sending", "processing").await?;
                tx.commit().await?;
                count("rejected");
                anyhow::bail!("delivery rejected: {reason}")
            }
            Err(DeliveryError::Unknown(reason)) => {
                // finish() or lease recovery converts the sending fence to unknown.
                anyhow::bail!("delivery outcome unknown: {reason}")
            }
        }
    }

    async fn transition(&self, conn: &Connection, from: &str, to: &str) -> Result<()> {
        ensure!(
            conn.execute(
                "UPDATE jobs SET state=? WHERE id=? AND owner=? AND state=?",
                params![to, self.id, self.owner.as_str(), from]
            )
            .await?
                == 1,
            "lost job lease"
        );
        Ok(())
    }

    async fn finish(&self, result: Result<()>, at: i64) -> Result<()> {
        let state = match &result {
            Ok(()) => "completed",
            Err(e) if e.is::<Permanent>() || self.attempts >= 8 => "failed",
            Err(_) => "retry",
        };
        let minimum = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<RetryAfter>())
            .map_or(0, |e| e.0.as_secs() as i64);
        let reason = result.err().map(|e| e.to_string());
        let next = at.saturating_add(minimum.max(1i64 << self.attempts.min(8)));
        let conn = self.queue.conn.lock().await;
        let row = conn
            .query(
                "UPDATE jobs SET state=CASE WHEN state='sending' THEN 'unknown' ELSE ? END,
          reason=?,available=?,owner=NULL WHERE id=? AND owner=? RETURNING state",
                params![state, reason, next, self.id, self.owner.as_str()],
            )
            .await?
            .next()
            .await?
            .context("lost job lease")?;
        let actual: String = row.get(0)?;
        count(&actual);
        if actual != "completed" {
            tracing::warn!(job=self.id,state=%actual,"processing stopped; inspect durable queue");
        }
        Ok(())
    }
}

impl Queue {
    /// Earliest timestamp accepted on first activation. A newly discovered
    /// dialog after downtime has no cursor but shares this durable boundary.
    pub async fn activated(&self) -> Result<i32> {
        let c = self.conn.lock().await;
        c.execute(
            "INSERT OR IGNORE INTO activations(scope) VALUES(?)",
            [self.scope.as_str()],
        )
        .await?;
        Ok(c.query(
            "SELECT started FROM activations WHERE scope=?",
            [self.scope.as_str()],
        )
        .await?
        .next()
        .await?
        .context("missing activation")?
        .get(0)?)
    }
}
impl Job {
    /// Persist the complete generated response before splitting it into actions.
    pub async fn prepare(&self, generate: impl Future<Output = Result<String>>) -> Result<String> {
        let mut generate = std::pin::pin!(generate);
        self.prepare_inner(generate.as_mut()).await
    }

    async fn prepare_inner(&self, generate: PrepareFuture<'_>) -> Result<String> {
        {
            let conn = self.queue.conn.lock().await;
            let mut rows = conn
                .query(
                    "SELECT response FROM jobs WHERE id=? AND owner=?",
                    params![self.id, self.owner.as_str()],
                )
                .await?;
            if let Some(text) = rows
                .next()
                .await?
                .context("lost job lease")?
                .get::<Option<String>>(0)?
            {
                return Ok(text);
            }
        }
        let response = generate.await?;
        let conn = self.queue.conn.lock().await;
        ensure!(
            conn.execute(
                "UPDATE jobs SET response=? WHERE id=? AND owner=? AND state='processing'",
                params![response.as_str(), self.id, self.owner.as_str()]
            )
            .await?
                == 1,
            "lost job lease"
        );
        Ok(response)
    }
}

impl Queue {
    /// An operator has checked the remote system. None is affirmative evidence
    /// the request was never applied. Only an unresolved action can be reopened.
    pub async fn resolve(&self, id: i64, kind: &str, receipt: Option<&str>) -> Result<()> {
        let c = self.conn.lock().await;
        let tx = c.transaction_with_behavior(Immediate).await?;
        ensure!(tx.execute("UPDATE jobs SET state='retry',owner=NULL,available=0,attempts=0,reason='operator reconciled'
            WHERE id=? AND scope=? AND state='unknown'",params![id,self.scope.as_str()]).await?==1,"no unknown job in this scope");
        ensure!(
            tx.execute(
                "UPDATE actions SET remote=? WHERE job=? AND kind=? AND remote IS NULL",
                params![receipt, id, kind]
            )
            .await?
                == 1,
            "no unresolved action of this kind"
        );
        tx.commit().await?;
        count("reconciled");
        Ok(())
    }
}
#[cfg(test)]
mod tests;
