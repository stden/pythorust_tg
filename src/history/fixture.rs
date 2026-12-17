//! An in-memory dialog list. The sender pool is dropped before any calls are
//! made, so an accidental RPC has no network transport.
use super::*;
use grammers_client::{message::InputMessage, peer::User};
use grammers_mtsender::SenderPool;
use grammers_session::{storages::MemorySession, updates::UpdatesLike};
use grammers_tl_types::{self as tl, Deserializable};
use std::future::Future;
use std::sync::Arc;

tokio::task_local! {
    pub(crate) static HISTORY: Conversation;
}

pub(crate) struct Conversation {
    pub client: Client,
    pub dialogs: Vec<Dialog>,
    pub messages: Vec<Message>,
    pub(super) fail_dialogs: bool,
    pub(super) fail_messages: bool,
}

impl Conversation {
    pub(crate) fn message_mut(&mut self, id: i32) -> &mut tl::types::Message {
        self.messages
            .iter_mut()
            .find_map(|msg| match &mut msg.raw {
                tl::enums::Message::Message(raw) if raw.id == id => Some(raw),
                _ => None,
            })
            .expect("expected an ordinary message with the requested ID")
    }

    pub(super) fn lookup(&self, name: &str) -> Option<Peer> {
        self.dialogs
            .iter()
            .map(|d| &d.peer)
            .find(|peer| {
                peer.username() == Some(name)
                    || peer.id().bare_id().map(|v| v.to_string()).as_deref() == Some(name)
            })
            .cloned()
    }
}

pub(crate) async fn with_history<F: Future>(data: Conversation, test: F) -> F::Output {
    HISTORY.scope(data, test).await
}

/// Surface a dropped RPC at the start of each message stream, after peer lookup.
pub(crate) async fn with_failed_history<F: Future>(mut data: Conversation, test: F) -> F::Output {
    data.fail_messages = true;
    HISTORY.scope(data, test).await
}

/// A transient failure followed by the normal dialogs for clients that retry.
pub(crate) async fn with_failed_dialogs<F: Future>(mut data: Conversation, test: F) -> F::Output {
    data.fail_dialogs = true;
    HISTORY.scope(data, test).await
}

pub(super) struct Rows<T> {
    remaining: std::vec::IntoIter<T>,
    fail_first: bool,
}

impl<T> Rows<T> {
    pub(super) fn new(items: Vec<T>, fail_first: bool) -> Self {
        Self {
            remaining: items.into_iter(),
            fail_first,
        }
    }

    pub(super) fn next(&mut self) -> Result<Option<T>, InvocationError> {
        if std::mem::take(&mut self.fail_first) {
            return Err(InvocationError::Dropped);
        }
        Ok(self.remaining.next())
    }
}

pub(crate) fn disconnected_client() -> Client {
    let pool = SenderPool::new(Arc::new(MemorySession::default()), 1);
    Client::new(pool.handle)
}

fn dialog(peer: Peer, last_message: Option<Message>) -> Dialog {
    let raw = tl::types::Dialog {
        pinned: false,
        unread_mark: false,
        view_forum_as_messages: false,
        peer: peer.id().into(),
        top_message: last_message.as_ref().map_or(0, Message::id),
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count: 2,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        // A zero flags word means all notification preferences are unset.
        notify_settings: tl::types::PeerNotifySettings::from_bytes(&[0; 4])
            .unwrap()
            .into(),
        pts: None,
        draft: None,
        folder_id: None,
        ttl_period: None,
    };
    Dialog {
        raw: raw.into(),
        peer,
        last_message,
    }
}

/// A dialog whose user is absent from the peer cache and has no access hash.
pub(crate) fn uncached_dialog(client: &Client) -> Dialog {
    let user = User::from_raw(client, tl::types::UserEmpty { id: 99 }.into());
    dialog(Peer::User(user), None)
}

/// Full chat metadata for the group represented by ChatForbidden in sample().
pub(crate) fn basic_group() -> tl::types::Chat {
    tl::types::Chat {
        id: 22,
        title: "Team".into(),
        participants_count: 7,
        creator: true,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: false,
        photo: tl::enums::ChatPhoto::Empty,
        date: 0,
        version: 1,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    }
}

pub(crate) async fn sample() -> Conversation {
    sample_with_user(Some("ada"), false).await
}

pub(crate) async fn sample_with_user(username: Option<&str>, bot: bool) -> Conversation {
    sample_person(11, Some("Ada"), username, bot).await
}

pub(crate) async fn sample_person(
    id: i64,
    first_name: Option<&str>,
    username: Option<&str>,
    bot: bool,
) -> Conversation {
    let client = disconnected_client();
    // Two empty flag words and an i64 ID encode a minimal TL user.
    let mut ada = tl::types::User::from_bytes(&[0; 16]).unwrap();
    ada.id = id;
    ada.first_name = first_name.map(str::to_owned);
    ada.username = username.map(str::to_owned);
    ada.bot = bot;
    ada.bot_info_version = bot.then_some(1);
    ada.access_hash = Some(1);
    let ada: tl::enums::User = ada.into();
    let team: tl::enums::Chat = tl::types::ChatForbidden {
        id: 22,
        title: "Team".into(),
    }
    .into();
    let news: tl::enums::Chat = tl::types::ChannelForbidden {
        broadcast: true,
        megagroup: false,
        monoforum: false,
        id: 33,
        title: "News".into(),
        access_hash: 2,
        until_date: None,
    }
    .into();
    // Feed the SDK a local update to build a real peer cache for sender lookups.
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let date = chrono::Utc::now().timestamp() as i32;
    tx.send(UpdatesLike::Updates(
        tl::types::Updates {
            updates: vec![tl::types::UpdateUserStatus {
                user_id: id,
                status: tl::enums::UserStatus::Empty,
            }
            .into()],
            users: vec![ada.clone(), tl::types::UserEmpty { id: 98 }.into()],
            chats: vec![team.clone(), news.clone()],
            date,
            seq: 0,
        }
        .into(),
    ))
    .unwrap();
    drop(tx);
    let mut stream = client.stream_updates(rx, Default::default()).await.unwrap();
    let (_, _, peers) = stream.next_raw().await.unwrap();

    let user = Peer::User(User::from_raw(&client, ada));
    let group = Peer::from_raw(&client, team);
    let channel = Peer::from_raw(&client, news);
    let mut messages = Vec::new();
    for (peer, id, text, outgoing) in [
        (&user, 6, "!linear Release | Ship the update", false),
        (&user, 5, "On it", true),
        (&user, 4, "Review please", false),
        (&group, 3, "Работа с Rust и программирование", false),
        (&group, 2, "", false),
        (&group, 1, "Отлично, спасибо!", false),
        (&channel, 7, "Release notes", false),
    ] {
        let reference = peer.to_ref().await.unwrap().unwrap();
        let short = tl::types::UpdateShortSentMessage {
            id,
            date: date - 600 + id,
            out: outgoing,
            pts: 1,
            pts_count: 1,
            entities: None,
            ttl_period: None,
            media: (id == 2).then(|| {
                tl::types::MessageMediaContact {
                    phone_number: String::new(),
                    first_name: "Ada".into(),
                    last_name: String::new(),
                    vcard: String::new(),
                    user_id: 11,
                }
                .into()
            }),
        };
        let mut input = InputMessage::new().text(text);
        if id == 5 {
            input = input.reply_to(Some(4));
        }
        let mut raw = Message::from_raw_short_updates(&client, short, input, reference).raw;
        if let (false, tl::enums::Message::Message(m)) = (outgoing, &mut raw) {
            m.from_id = Some(if id == 7 { channel.id() } else { user.id() }.into());
        }
        messages.push(Message::from_raw(
            &client,
            raw,
            Some(reference),
            peers.handle(),
        ));
    }
    let dialogs = vec![
        dialog(user, Some(messages[0].clone())),
        dialog(group, None),
        dialog(channel, Some(messages[6].clone())),
    ];
    Conversation {
        client,
        dialogs,
        messages,
        fail_dialogs: false,
        fail_messages: false,
    }
}

#[tokio::test]
async fn test_history_resolution_and_missing_peers() {
    use crate::{
        chat::{find_chat, resolve_chat},
        ChatEntity, Error,
    };
    let data = sample().await;
    let client = data.client.clone();
    with_history(data, async {
        for (id, entity) in [
            (11, ChatEntity::UserId(11)),
            (22, ChatEntity::Chat(22)),
            (33, ChatEntity::Channel(33)),
        ] {
            let peer = resolve_chat(&client, &entity).await.unwrap();
            assert_eq!(peer.id().bare_id(), Some(id));
            assert_eq!(
                find_chat(&client, &id.to_string()).await.unwrap().id(),
                peer.id()
            );
        }
        for entity in [
            ChatEntity::UserId(22),
            ChatEntity::Chat(33),
            ChatEntity::Channel(11),
            ChatEntity::username("missing"),
        ] {
            assert!(matches!(
                resolve_chat(&client, &entity).await,
                Err(Error::ChatNotFound(_))
            ));
        }
        assert_eq!(
            find_chat(&client, "@ada").await.unwrap().name(),
            Some("Ada")
        );
        assert!(matches!(
            find_chat(&client, "999").await,
            Err(Error::ChatNotFound(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn test_read_errors_when_transport_is_closed() {
    let data = sample().await;
    let client = data.client;
    let peer = crate::chat::peer_ref(&data.dialogs[0].peer).await.unwrap();
    assert!(client.dialog_history().next().await.is_err());
    assert!(client.message_history(peer).next().await.is_err());
    assert!(client.lookup_username("unavailable").await.is_err());
}

#[tokio::test]
async fn test_resolve_propagates_transport_errors() {
    use crate::{
        chat::{find_chat, peer_name, resolve_chat},
        ChatEntity, Error,
    };
    let data = sample().await;
    assert_eq!(peer_name(&data.dialogs[1].peer), "Team");
    assert_eq!(peer_name(&uncached_dialog(&data.client).peer), "Unknown");
    for entity in [
        ChatEntity::channel(33),
        ChatEntity::chat(22),
        ChatEntity::user_id(11),
        ChatEntity::username("ada"),
    ] {
        assert!(matches!(
            resolve_chat(&data.client, &entity).await,
            Err(Error::TelegramError(_))
        ));
    }
    for name in ["99999", "@unavailable"] {
        assert!(matches!(
            find_chat(&data.client, name).await,
            Err(Error::TelegramError(_))
        ));
    }
}
