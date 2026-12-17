//! Operations that change Telegram state. Commands decide what to send,
//! and this module performs the corresponding SDK call.
use grammers_client::{message::InputReactions, Client, InvocationError};
use grammers_session::types::PeerRef;
use grammers_tl_types::functions::messages::SendReaction;

pub(super) enum Delivery<'a> {
    Text(PeerRef, &'a str),
    Reply(&'a grammers_client::message::Message, &'a str),
    Delete(PeerRef, i32),
    Like(PeerRef, i32, &'a str),
    Reaction(&'a SendReaction),
}

impl Delivery<'_> {
    pub(super) async fn send(self, client: &Client) -> Result<(), InvocationError> {
        #[cfg(test)]
        if let Ok(result) = INTERCEPT.try_with(|handler| handler(&self)) {
            return result;
        }

        match self {
            Self::Text(peer, text) => client.send_message(peer, text).await.map(drop),
            Self::Reply(message, text) => message.reply(text).await.map(drop),
            Self::Delete(peer, id) => client.delete_messages(peer, &[id]).await.map(drop),
            Self::Like(peer, id, emoji) => {
                client
                    .send_reactions(peer, id, InputReactions::emoticon(emoji))
                    .await
            }
            Self::Reaction(request) => client.invoke(request).await.map(drop),
        }
    }
}

#[cfg(test)]
type Handler = Box<dyn Fn(&Delivery<'_>) -> Result<(), InvocationError>>;

#[cfg(test)]
tokio::task_local! {
    pub(super) static INTERCEPT: Handler;
}

#[cfg(test)]
fn reply_recorder(tx: std::sync::mpsc::Sender<(i32, String)>, fail_on: Option<i32>) -> Handler {
    Box::new(move |action: &Delivery<'_>| {
        let Delivery::Reply(msg, body) = action else {
            panic!("expected a reply")
        };
        tx.send((msg.id(), body.to_string())).unwrap();
        if fail_on == Some(msg.id()) {
            Err(InvocationError::Dropped)
        } else {
            Ok(())
        }
    })
}

/// Record each attempted reply, optionally failing delivery for one message ID.
#[cfg(test)]
pub(super) async fn capture_replies(
    fail_on: Option<i32>,
    test: impl std::future::Future<Output = ()>,
) -> Vec<(i32, String)> {
    let (tx, rx) = std::sync::mpsc::channel();
    INTERCEPT.scope(reply_recorder(tx, fail_on), test).await;
    rx.try_iter().collect()
}

#[tokio::test]
#[should_panic(expected = "expected a reply")]
async fn test_reply_capture_rejects_unthreaded_messages() {
    let data = crate::history::fixture::sample().await;
    let peer = crate::chat::peer_ref(&data.dialogs[0].peer).await.unwrap();
    capture_replies(None, async {
        Delivery::Text(peer, "unthreaded")
            .send(&data.client)
            .await
            .unwrap();
    })
    .await;
}
