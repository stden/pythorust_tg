//! Peer and dialog helpers shared by several commands.

use grammers_client::peer::{Dialog, Peer};
use grammers_tl_types as tl;

/// Id of a message sender, or 0 when there is no sender.
///
/// Unlike [`crate::chat::peer_raw_id`], groups backed by a channel (supergroups) and empty
/// groups also map to 0.
pub(crate) fn sender_id(sender: Option<&Peer>) -> i64 {
    sender
        .map(|s| match s {
            Peer::User(u) => u.raw.id(),
            Peer::Group(g) => match &g.raw {
                tl::enums::Chat::Chat(c) => c.id,
                tl::enums::Chat::Forbidden(f) => f.id,
                _ => 0,
            },
            Peer::Channel(c) => c.raw.id,
            Peer::Community(c) => c.raw.id,
        })
        .unwrap_or(0)
}

/// Unread messages in a dialog; folders sum their muted and unmuted counters.
pub(crate) fn extract_unread_count(dialog: &Dialog) -> i32 {
    match &dialog.raw {
        tl::enums::Dialog::Dialog(d) => d.unread_count,
        tl::enums::Dialog::Folder(folder) => {
            folder.unread_muted_messages_count + folder.unread_unmuted_messages_count
        }
        tl::enums::Dialog::Community(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        chat_peer, offline_telegram_client, tl_channel, tl_chat, tl_community, tl_community_dialog,
        tl_dialog, tl_folder_dialog, tl_megagroup, tl_user, user_peer,
    };

    #[test]
    fn test_sender_id_maps_channel_backed_groups_and_missing_senders_to_zero() {
        let client = offline_telegram_client();
        let forbidden = tl::types::ChatForbidden {
            id: 23,
            title: "Kicked".to_string(),
        };

        let ids = [
            sender_id(Some(&user_peer(&client, tl_user(20)))),
            sender_id(Some(&chat_peer(&client, tl_channel(21, "News")))),
            sender_id(Some(&chat_peer(&client, tl_chat(22, "Family")))),
            sender_id(Some(&chat_peer(&client, forbidden))),
            sender_id(Some(&chat_peer(&client, tl_community(24, "Hub")))),
            sender_id(Some(&chat_peer(&client, tl_megagroup(25, "Devs")))),
            sender_id(None),
        ];

        assert_eq!(ids, [20, 21, 22, 23, 24, 0, 0]);
    }

    #[test]
    fn test_extract_unread_count_for_every_dialog_kind() {
        let client = offline_telegram_client();
        let dialog = |raw| Dialog {
            raw,
            peer: user_peer(&client, tl_user(1)),
            last_message: None,
        };

        assert_eq!(extract_unread_count(&dialog(tl_dialog(7))), 7);
        assert_eq!(extract_unread_count(&dialog(tl_folder_dialog(2, 3))), 5);
        assert_eq!(extract_unread_count(&dialog(tl_community_dialog(9))), 0);
    }
}
