//! MTProto updates are wakeups. The durable cursor only moves with ordered
//! history, including after reconnects, dropped notifications and restarts.
use crate::{
    domain::MessageKey,
    queue::{DeliveryError, Job, Queue},
    runtime,
    session::TelegramClient,
};
use anyhow::{Context, Result};
use grammers_client::{
    message::{InputMessage, Message},
    update::Update,
    Client,
};
use grammers_mtsender::UpdatesConfiguration;
use grammers_session::types::{PeerAuth, PeerId, PeerRef};
use serde::{Deserialize, Serialize};
use std::{future::Future, sync::Arc, time::Duration};

#[derive(Serialize, Deserialize)]
pub(super) struct Incoming {
    pub text: String,
    pub sender: i64,
    auth: i64,
}
impl Incoming {
    pub fn from_job(job: &Job) -> Result<Self> {
        Ok(serde_json::from_str(&job.payload)?)
    }
    pub async fn reply(
        &self,
        client: &Client,
        job: &Job,
        text: String,
    ) -> Result<String, DeliveryError> {
        let id = PeerId::from_bot_api_dialog_id(job.chat)
            .ok_or_else(|| DeliveryError::Rejected("invalid peer".into()))?;
        let peer = PeerRef {
            id,
            auth: PeerAuth::from_hash(self.auth),
        };
        let body = InputMessage::new()
            .text(text)
            .reply_to(Some(job.message as i32));
        client
            .send_message(peer, body)
            .await
            .map(|sent| sent.id().to_string())
            .map_err(|err| match err {
                grammers_client::InvocationError::Rpc(_) => {
                    DeliveryError::Rejected(err.to_string())
                }
                _ => DeliveryError::Unknown(err.to_string()),
            })
    }
}
type Filter<'a> = dyn Fn(&str, i64) -> bool + Sync + 'a;
fn sender(msg: &Message) -> i64 {
    msg.sender_id()
        .and_then(|id| id.bot_api_dialog_id())
        .unwrap_or_default()
}
fn skip(msg: &Message, filter: &Filter<'_>) -> Option<&'static str> {
    if msg.outgoing() {
        Some("outgoing")
    } else if msg.action().is_some() {
        Some("service")
    } else if msg.text().trim().is_empty() {
        Some("unsupported")
    } else if !filter(msg.text(), sender(msg)) {
        Some("filtered")
    } else {
        None
    }
}
async fn history(
    client: &Client,
    q: &Queue,
    account: i64,
    started: i32,
    peer: PeerRef,
    filter: &Filter<'_>,
) -> Result<()> {
    let chat = peer
        .id
        .bot_api_dialog_id()
        .context("missing dialog identity")?;
    let after = match q.cursor(chat).await? {
        Some(id) => id as i32,
        None => {
            // Deliberately do not reply to a user's entire account history.
            // Remember this cut even for dormant or initially empty dialogs.
            let baseline = client
                .iter_messages(peer)
                .offset_date(started)
                .limit(1)
                .next()
                .await?
                .map_or(0, |m| m.id());
            let key = MessageKey::new(account, chat, baseline.into());
            q.ingest(
                chat,
                key.message,
                &key.event("activation").0,
                "",
                Some(key.message),
                Some("activation"),
            )
            .await?;
            baseline
        }
    };
    let mut history = client.iter_messages(peer).offset_id(after).reverse(true);
    record_history(q, account, peer, filter, async || history.next().await).await
}

async fn record_history(
    q: &Queue,
    account: i64,
    peer: PeerRef,
    filter: &Filter<'_>,
    mut next: impl AsyncFnMut() -> Result<Option<Message>, grammers_client::InvocationError>,
) -> Result<()> {
    let chat = peer
        .id
        .bot_api_dialog_id()
        .context("missing dialog identity")?;
    let after = q.cursor(chat).await?.unwrap_or_default();
    while let Some(msg) = next().await? {
        if i64::from(msg.id()) <= after {
            continue;
        }
        let key = MessageKey::new(account, chat, msg.id().into());
        let reason = skip(&msg, filter);
        let payload = if reason.is_none() {
            serde_json::to_string(&Incoming {
                text: msg.text().to_owned(),
                sender: sender(&msg),
                auth: peer.auth.hash(),
            })?
        } else {
            String::new()
        };
        q.ingest(
            chat,
            key.message,
            &key.event("new").0,
            &payload,
            Some(key.message),
            reason,
        )
        .await?;
    }
    Ok(())
}
async fn reconcile(
    client: &Client,
    q: &Queue,
    account: i64,
    started: i32,
    filter: &Filter<'_>,
) -> Result<()> {
    let mut dialogs = client.iter_dialogs();
    while let Some(dialog) = dialogs.next().await? {
        if matches!(dialog.peer, grammers_client::peer::Peer::Community(_)) {
            continue;
        }
        let peer = match crate::chat::peer_ref(&dialog.peer).await {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(%err,"peer unavailable; retry next scan");
                continue;
            }
        };
        if let Err(err) = history(client, q, account, started, peer, filter).await {
            if err.is::<grammers_client::InvocationError>() {
                tracing::warn!(%err,"history unavailable; cursor retained");
            } else {
                return Err(err);
            }
        }
    }
    Ok(())
}
pub(super) async fn serve<H, F>(
    mut owner: TelegramClient,
    service: &str,
    filter: &Filter<'_>,
    handle: H,
) -> crate::Result<()>
where
    H: Fn(Arc<Job>, Client) -> F,
    F: Future<Output = Result<()>>,
{
    let result = async {
        let account = owner
            .get_me()
            .await?
            .id()
            .bot_api_dialog_id()
            .context("missing account id")?;
        let q = runtime::open_queue(service, account).await?;
        let started = q.activated().await?;
        let rx = owner.take_updates().context("updates already taken")?;
        let mut updates = owner
            .stream_updates(rx, UpdatesConfiguration { catch_up: true })
            .await
            .map_err(anyhow::Error::from_boxed)?;
        let ingest = async {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let update = tokio::select! {
                    _ = tick.tick() => None,
                    update = updates.next() => Some(update?),
                };
                match update {
                    None => reconcile(&owner, &q, account, started, filter).await?,
                    Some(Update::NewMessage(msg)) => {
                        if let Some(peer) =
                            msg.peer_ref().await.map_err(anyhow::Error::from_boxed)?
                        {
                            history(&owner, &q, account, started, peer, filter).await?;
                        }
                    }
                    Some(Update::MessageEdited(msg)) => {
                        if let Some(chat) = msg.peer_id().bot_api_dialog_id() {
                            let key = MessageKey::new(account, chat, msg.id().into());
                            let revision = format!(
                                "edit:{:?}:{}",
                                msg.edit_date(),
                                crate::analysis::models::content_hash(msg.text())
                            );
                            q.ingest(
                                chat,
                                key.message,
                                &key.event(&revision).0,
                                "",
                                None,
                                Some("edit"),
                            )
                            .await?;
                        }
                    }
                    _ => continue,
                }
                updates
                    .sync_update_state()
                    .await
                    .map_err(anyhow::Error::from_boxed)?;
            }
        };
        q.run(
            ingest,
            |job| handle(job, owner.client.clone()),
            runtime::shutdown(),
        )
        .await
    }
    .await;
    owner.shutdown().await?;
    result.map_err(|e| crate::Error::TelegramError(format!("{service}: {e:#}")))
}
pub(super) async fn deliver(
    client: &Client,
    job: &Job,
    incoming: &Incoming,
    body: &str,
) -> Result<()> {
    anyhow::ensure!(!body.trim().is_empty(), "empty reply");
    for (i, chunk) in crate::text::telegram_chunks(body).enumerate() {
        job.effect(
            &format!("reply:{i}"),
            async { Ok(chunk.to_string()) },
            |s| incoming.reply(client, job, s),
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        incoming_text, message_from_raw, offline_telegram_client, tl_message,
    };
    #[tokio::test]
    async fn test_offline_history_failure_does_not_checkpoint() -> Result<()> {
        let q = Queue::open(":memory:", "mt").await?;
        let client = offline_telegram_client();
        assert!(tokio::time::timeout(
            Duration::from_secs(5),
            reconcile(&client, &q, 1, 1, &|_, _| true)
        )
        .await?
        .is_err());
        assert_eq!(q.cursor(42).await?, None);
        Ok(())
    }
    #[tokio::test]
    async fn test_incoming_filter_runs_on_real_grammers_messages() -> Result<()> {
        let client = offline_telegram_client();
        let msg = incoming_text(&client, 5, "  hello ", 0);
        assert_eq!(skip(&msg, &|_, _| true), None);
        assert_eq!(skip(&msg, &|_, _| false), Some("filtered"));
        let empty = incoming_text(&client, 6, "  ", 0);
        assert_eq!(skip(&empty, &|_, _| true), Some("unsupported"));
        let outgoing = message_from_raw(
            &client,
            grammers_tl_types::types::Message {
                id: 7,
                message: "hello".into(),
                ..tl_message(0)
            },
        );
        assert_eq!(skip(&outgoing, &|_, _| true), Some("outgoing"));
        Ok(())
    }

    #[tokio::test]
    async fn test_ordered_history_resumes_after_interrupted_page() -> Result<()> {
        use grammers_client::InvocationError;
        let client = offline_telegram_client();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("jobs.sqlite3");
        let q = Queue::open(&path, "mt").await?;
        let peer = PeerId::from_bot_api_dialog_id(123)
            .unwrap()
            .to_ambient_ref();
        let mut first = vec![
            Ok(Some(incoming_text(&client, 90, "one", 0))),
            Ok(Some(incoming_text(&client, 91, "two", 0))),
            Err(InvocationError::Dropped("interrupted history")),
        ]
        .into_iter();
        let result =
            record_history(&q, 1, peer, &|_, _| true, async || first.next().unwrap()).await;
        assert!(result.is_err());
        assert_eq!(q.cursor(123).await?, Some(91));
        drop(q);
        let q = Queue::open(&path, "mt").await?;
        let mut replay = [91, 92, 93].into_iter();
        record_history(&q, 1, peer, &|_, _| true, async || {
            Ok(replay
                .next()
                .map(|id| incoming_text(&client, id, "catch-up", 0)))
        })
        .await?;
        assert_eq!(q.cursor(123).await?, Some(93));
        let done = tokio::sync::Notify::new();
        let ids = std::sync::Mutex::new(Vec::new());
        q.run(
            std::future::pending(),
            |j| {
                let (done, ids) = (&done, &ids);
                async move {
                    ids.lock().unwrap().push(j.message);
                    if j.message == 93 {
                        done.notify_one();
                    }
                    Ok(())
                }
            },
            async {
                tokio::time::timeout(Duration::from_secs(3), done.notified()).await?;
                Ok(())
            },
        )
        .await?;
        assert_eq!(ids.into_inner().unwrap(), [90, 91, 92, 93]);
        Ok(())
    }

    #[tokio::test]
    async fn test_ingestion_service_skip_and_delivery_errors() -> Result<()> {
        let client = offline_telegram_client();
        let service = message_from_raw(
            &client,
            grammers_tl_types::types::MessageService {
                out: false,
                mentioned: false,
                media_unread: false,
                reactions_are_possible: false,
                silent: false,
                post: false,
                legacy: false,
                id: 99,
                from_id: None,
                peer_id: grammers_tl_types::types::PeerUser { user_id: 1 }.into(),
                saved_peer_id: None,
                reply_to: None,
                date: 0,
                action: grammers_tl_types::enums::MessageAction::Empty,
                reactions: None,
                ttl_period: None,
            },
        );
        assert_eq!(skip(&service, &|_, _| true), Some("service"));

        let q = Queue::open(":memory:", "ing-skip").await?;
        let peer = PeerId::from_bot_api_dialog_id(123)
            .unwrap()
            .to_ambient_ref();
        let mut iter = [Ok(Some(service))].into_iter();
        record_history(&q, 1, peer, &|_, _| true, async || {
            iter.next().unwrap_or(Ok(None))
        })
        .await?;
        assert_eq!(q.cursor(123).await?, Some(99));

        q.ingest(123, 200, "ev:bad", "{bad-json", None, None)
            .await?;
        q.ingest(0, 201, "ev:bad-peer", "", None, None).await?;
        let valid_payload = serde_json::to_string(&Incoming {
            text: "hi".into(),
            sender: 1,
            auth: 0,
        })?;
        q.ingest(123, 202, "ev:ok", &valid_payload, None, None)
            .await?;

        let done = tokio::sync::Notify::new();
        let seen = std::sync::Mutex::new(Vec::new());
        q.run(
            std::future::pending(),
            |job| {
                let (client, done, seen) = (&client, &done, &seen);
                async move {
                    match job.message {
                        200 => assert!(Incoming::from_job(&job).is_err()),
                        201 => {
                            let inc = Incoming {
                                text: "hi".into(),
                                sender: 1,
                                auth: 0,
                            };
                            assert!(matches!(
                                inc.reply(client, &job, "hi".into()).await,
                                Err(DeliveryError::Rejected(_))
                            ));
                        }
                        202 => {
                            let inc = Incoming::from_job(&job)?;
                            assert!(deliver(client, &job, &inc, "   ").await.is_err());
                            assert!(inc.reply(client, &job, "hi".into()).await.is_err());
                            done.notify_one();
                        }
                        _ => {}
                    }
                    seen.lock().unwrap().push(job.message);
                    Ok(())
                }
            },
            async {
                tokio::time::timeout(Duration::from_secs(3), done.notified()).await?;
                Ok(())
            },
        )
        .await?;
        assert_eq!(seen.into_inner().unwrap().len(), 3);
        Ok(())
    }
}
