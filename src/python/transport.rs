//! Bridge the Python worker thread to one exclusively owned grammers session.
//! Return owned data so no Python object can keep the session or runner alive.

use std::time::Duration;

use grammers_client::{message::InputMessage, peer::Peer, Client};
use grammers_tl_types as tl;
use pyo3::exceptions::{PyBlockingIOError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;

use super::{ChatTarget, Message, SendResult};
use crate::{chat, ChatEntity, Error};

impl ChatTarget {
    fn entity(&self) -> PyResult<ChatEntity> {
        match (self.kind.as_str(), self.id, self.username.as_deref()) {
            ("channel", Some(id), _) => Ok(ChatEntity::Channel(id)),
            ("group", Some(id), _) => Ok(ChatEntity::Chat(id)),
            ("user", Some(id), _) => Ok(ChatEntity::UserId(id)),
            ("username", _, Some(name)) if !name.trim_start_matches('@').is_empty() => {
                Ok(ChatEntity::username(name))
            }
            _ => Err(PyValueError::new_err("Invalid Telegram chat target")),
        }
    }
}

impl From<&grammers_client::message::Message> for Message {
    fn from(message: &grammers_client::message::Message) -> Self {
        let mut reactions = std::collections::HashMap::new();
        if let tl::enums::Message::Message(raw) = &message.raw {
            if let Some(tl::enums::MessageReactions::Reactions(data)) = &raw.reactions {
                for tl::enums::ReactionCount::Count(item) in &data.results {
                    let key = match &item.reaction {
                        tl::enums::Reaction::Emoji(emoji) => emoji.emoticon.clone(),
                        tl::enums::Reaction::CustomEmoji(custom) => {
                            format!("CustomEmoji({})", custom.document_id)
                        }
                        tl::enums::Reaction::Paid => "💎".into(),
                        tl::enums::Reaction::Empty => continue,
                    };
                    reactions.insert(key, item.count);
                }
            }
        }
        Self {
            id: message.id(),
            sender_id: message.sender_id().and_then(|id| id.bot_api_dialog_id()),
            sender: chat::sender_label(message.sender()),
            date: chat::message_date(message).to_rfc3339(),
            text: message.text().into(),
            reply_to: message.reply_to_message_id(),
            views: message.view_count(),
            forwards: message.forward_count(),
            reactions,
            has_media: message.media().is_some(),
        }
    }
}

fn with_chat<T: Send>(
    py: Python<'_>,
    chat: &ChatTarget,
    operation: impl AsyncFnOnce(&Client, &Peer) -> crate::Result<T> + Send,
) -> PyResult<T> {
    let entity = chat.entity()?;
    py.detach(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let client = crate::get_client().await?;
            let result = tokio::time::timeout(Duration::from_secs(60), async {
                if !client.is_authorized().await? {
                    return Err(Error::AuthorizationRequired);
                }
                let peer = chat::resolve_chat(&client, &entity).await?;
                operation(&client, &peer).await
            })
            .await;
            client.shutdown().await?;
            result.map_err(|_| {
                Error::ConnectionError(
                    "Telegram timed out. A send may already have succeeded; check before retrying."
                        .into(),
                )
            })?
        })
    })
    .map_err(|error| match error {
        // Only session acquisition can fail with SessionLocked. A send failure
        // is never translated to a retryable exception.
        Error::SessionLocked => PyBlockingIOError::new_err(error.to_string()),
        _ => PyRuntimeError::new_err(error.to_string()),
    })
}

#[pyfunction(signature = (chat, limit=50))]
pub(super) fn fetch_messages(
    py: Python<'_>,
    chat: ChatTarget,
    limit: usize,
) -> PyResult<Vec<Message>> {
    if limit == 0 {
        return Err(PyValueError::new_err("limit must be positive"));
    }
    with_chat(py, &chat, async |client, peer| {
        let messages = chat::fetch_messages(client, peer, limit).await?;
        Ok(messages.iter().map(Message::from).collect())
    })
}

#[pyfunction(signature = (chat, text, reply_to=None, silent=false))]
pub(super) fn send_message(
    py: Python<'_>,
    chat: ChatTarget,
    text: &str,
    reply_to: Option<i32>,
    silent: bool,
) -> PyResult<SendResult> {
    let text = text.trim();
    if text.is_empty() || text.encode_utf16().count() > 4096 {
        return Err(PyValueError::new_err(
            "Text must contain 1 to 4096 UTF-16 units",
        ));
    }
    with_chat(py, &chat, async |client, peer| {
        let request = InputMessage::new()
            .text(text)
            .reply_to(reply_to)
            .silent(silent);
        let sent = client
            .send_message(chat::peer_ref(peer).await?, request)
            .await?;
        Ok(SendResult {
            message_id: sent.id(),
            date: chat::message_date(&sent).to_rfc3339(),
            chat_name: chat.name.clone(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{dice_media, message_from_raw, offline_telegram_client, tl_message};

    #[test]
    fn test_message_conversion_keeps_uncached_sender_reactions_and_media() {
        let client = offline_telegram_client();
        let mut raw = tl_message(10);
        raw.id = 73;
        raw.out = false;
        raw.message = "как дела?".into();
        raw.views = Some(8);
        raw.forwards = Some(3);
        raw.media = dice_media();
        raw.reactions = Some(
            tl::types::MessageReactions {
                min: false,
                can_see_list: false,
                reactions_as_tags: false,
                results: vec![tl::types::ReactionCount {
                    chosen_order: None,
                    reaction: tl::enums::Reaction::Paid,
                    count: 4,
                }
                .into()],
                recent_reactions: None,
                top_reactors: None,
            }
            .into(),
        );
        let message = Message::from(&message_from_raw(&client, raw));
        assert_eq!(message.id, 73);
        assert_eq!(message.sender_id, Some(1));
        assert_eq!(message.text, "как дела?");
        assert_eq!(message.date, "1970-01-01T00:00:10+00:00");
        assert_eq!(message.reactions["💎"], 4);
        assert_eq!((message.views, message.forwards), (Some(8), Some(3)));
        assert!(message.has_media);
    }

    #[test]
    fn test_targets_preserve_peer_kind() {
        for entity in [
            ChatEntity::Channel(42),
            ChatEntity::Chat(42),
            ChatEntity::UserId(42),
            ChatEntity::username("example"),
        ] {
            assert_eq!(
                ChatTarget::from(("alias", &entity))
                    .entity()
                    .expect("valid target"),
                entity
            );
        }

        let bad_kind = ChatTarget {
            kind: "unknown".into(),
            id: None,
            username: None,
            name: "Bad".into(),
            title: None,
        };
        assert!(bad_kind.entity().is_err());
        let empty_at = ChatTarget {
            kind: "username".into(),
            id: None,
            username: Some("@@@".into()),
            name: "Bad".into(),
            title: None,
        };
        assert!(empty_at.entity().is_err());
    }

    #[test]
    fn test_message_conversion_handles_emoji_custom_emoji_and_empty_reactions() {
        let client = offline_telegram_client();
        let mut raw = tl_message(20);
        raw.id = 74;
        raw.reactions = Some(
            tl::types::MessageReactions {
                min: false,
                can_see_list: false,
                reactions_as_tags: false,
                results: vec![
                    tl::types::ReactionCount {
                        chosen_order: None,
                        reaction: tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
                            emoticon: "🔥".into(),
                        }),
                        count: 2,
                    }
                    .into(),
                    tl::types::ReactionCount {
                        chosen_order: None,
                        reaction: tl::enums::Reaction::CustomEmoji(
                            tl::types::ReactionCustomEmoji { document_id: 555 },
                        ),
                        count: 3,
                    }
                    .into(),
                    tl::types::ReactionCount {
                        chosen_order: None,
                        reaction: tl::enums::Reaction::Empty,
                        count: 1,
                    }
                    .into(),
                ],
                recent_reactions: None,
                top_reactors: None,
            }
            .into(),
        );
        let msg = Message::from(&message_from_raw(&client, raw));
        assert_eq!(msg.reactions.get("🔥"), Some(&2));
        assert_eq!(msg.reactions.get("CustomEmoji(555)"), Some(&3));
        assert_eq!(msg.reactions.len(), 2);
    }
}
