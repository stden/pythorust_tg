//! Read-only Telegram calls shared by commands. Keep pagination lazy and
//! allow tests to supply a conversation without opening a network connection.
use grammers_client::{
    client::{DialogIter, MessageIter},
    message::Message,
    peer::{Dialog, Peer},
    Client, InvocationError,
};
use grammers_session::types::PeerRef;

#[cfg(test)]
pub(crate) mod fixture;

pub(crate) trait ChatHistory {
    fn dialog_history(&self) -> Dialogs;
    fn message_history(&self, peer: PeerRef) -> Messages;
    async fn lookup_username(&self, name: &str) -> Result<Option<Peer>, InvocationError>;
}

impl ChatHistory for Client {
    fn dialog_history(&self) -> Dialogs {
        Dialogs {
            source: self.iter_dialogs(),
            #[cfg(test)]
            rows: fixture::HISTORY
                .try_with(|h| fixture::Rows::new(h.dialogs.clone(), h.fail_dialogs))
                .ok(),
        }
    }

    fn message_history(&self, peer: PeerRef) -> Messages {
        Messages {
            source: self.iter_messages(peer),
            #[cfg(test)]
            rows: fixture::HISTORY
                .try_with(|h| {
                    let messages = h
                        .messages
                        .iter()
                        .filter(|m| m.peer_id() == peer.id)
                        .cloned()
                        .collect();
                    fixture::Rows::new(messages, h.fail_messages)
                })
                .ok(),
        }
    }

    async fn lookup_username(&self, name: &str) -> Result<Option<Peer>, InvocationError> {
        #[cfg(test)]
        if let Ok(peer) = fixture::HISTORY.try_with(|h| h.lookup(name)) {
            return Ok(peer);
        }
        self.resolve_username(name).await
    }
}

pub(crate) struct Dialogs {
    source: DialogIter,
    #[cfg(test)]
    rows: Option<fixture::Rows<Dialog>>,
}

impl Dialogs {
    pub(crate) async fn next(&mut self) -> Result<Option<Dialog>, InvocationError> {
        #[cfg(test)]
        if let Some(rows) = &mut self.rows {
            return rows.next();
        }
        self.source.next().await
    }
}

pub(crate) struct Messages {
    source: MessageIter,
    #[cfg(test)]
    rows: Option<fixture::Rows<Message>>,
}

impl Messages {
    pub(crate) async fn next(&mut self) -> Result<Option<Message>, InvocationError> {
        #[cfg(test)]
        if let Some(rows) = &mut self.rows {
            return rows.next();
        }
        self.source.next().await
    }
}
