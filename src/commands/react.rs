//! Bulk reactions helper (send the same emoji to multiple messages).
//!
//! Supports direct message ids, t.me links, ids from file, or the latest N messages.

use std::path::Path;
use std::time::Duration;

use grammers_client::peer::Peer;
use grammers_client::Client;
use grammers_tl_types as tl;
use tokio::time::sleep;
use tracing::warn;

use crate::chat::find_chat;
use crate::chat::sender_raw_id;
use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};

/// Arguments for bulk reactions.
pub struct ReactArgs {
    pub chat: String,
    pub emoji: String,
    pub ids: Vec<String>,
    pub file: Option<std::path::PathBuf>,
    pub recent: usize,
    pub user_id: Option<i64>,
    pub delay_ms: u64,
    pub dry_run: bool,
}

/// Convert a Peer to InputPeer for API calls.
fn peer_to_input(peer: &Peer) -> tl::enums::InputPeer {
    match peer {
        Peer::User(user) => {
            let (user_id, access_hash) = match &user.raw {
                tl::enums::User::User(u) => (u.id, u.access_hash.unwrap_or(0)),
                tl::enums::User::Empty(u) => (u.id, 0),
            };
            tl::enums::InputPeer::User(tl::types::InputPeerUser {
                user_id,
                access_hash,
            })
        }
        Peer::Channel(channel) => tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: channel.raw.id,
            access_hash: channel.raw.access_hash.unwrap_or(0),
        }),
        Peer::Community(community) => tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: community.raw.id,
            access_hash: community.raw.access_hash.unwrap_or(0),
        }),
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Chat(c) => {
                tl::enums::InputPeer::Chat(tl::types::InputPeerChat { chat_id: c.id })
            }
            tl::enums::Chat::Channel(c) => {
                tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: c.id,
                    access_hash: c.access_hash.unwrap_or(0),
                })
            }
            _ => tl::enums::InputPeer::Empty,
        },
    }
}

/// Extract a message id from a numeric string or t.me link.
fn parse_message_token(token: &str) -> Option<i32> {
    let cleaned = token.trim().trim_end_matches('/');
    if cleaned.is_empty() {
        return None;
    }

    // If it's purely digits, parse directly.
    if cleaned.chars().all(|c| c.is_ascii_digit()) {
        return cleaned.parse::<i32>().ok();
    }

    // Try to extract the trailing numeric segment from a URL.
    let last_segment = cleaned
        .rsplit('/')
        .next()
        .unwrap_or(cleaned)
        .split('?')
        .next()
        .unwrap_or(cleaned);
    if last_segment.chars().all(|c| c.is_ascii_digit()) {
        return last_segment.parse::<i32>().ok();
    }

    None
}

/// Collect message ids from CLI args and optional file.
fn collect_message_ids(ids: &[String], file: Option<&Path>) -> Result<Vec<i32>> {
    let mut tokens: Vec<String> = Vec::new();
    for raw in ids {
        for part in raw
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
        {
            tokens.push(part.to_string());
        }
    }

    if let Some(path) = file {
        let content =
            std::fs::read_to_string(path).map_err(|e| Error::InvalidArgument(e.to_string()))?;
        for line in content.lines() {
            for part in line
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
            {
                tokens.push(part.to_string());
            }
        }
    }

    let ids = tokens
        .iter()
        .filter_map(|token| parse_message_token(token))
        .collect();
    Ok(dedup_in_order(ids))
}

/// Drop repeated ids, keeping the first occurrence of each.
fn dedup_in_order(ids: Vec<i32>) -> Vec<i32> {
    let mut seen = std::collections::HashSet::new();
    ids.into_iter().filter(|id| seen.insert(*id)).collect()
}

/// Fetch the latest N message ids, optionally filtered by sender id.
async fn fetch_recent_ids(
    client: &Client,
    chat: &Peer,
    limit: usize,
    user_id: Option<i64>,
) -> Result<Vec<i32>> {
    let mut result = Vec::new();
    let mut iter = client.iter_messages(crate::chat::peer_ref(chat).await?);

    while let Some(msg) = iter.next().await.transpose() {
        let msg = msg.map_err(|e| Error::TelegramError(e.to_string()))?;
        if result.len() >= limit {
            break;
        }

        if let Some(expected) = user_id {
            let sender_id = sender_raw_id(&msg);
            if sender_id != expected {
                continue;
            }
        }

        result.push(msg.id());
    }

    Ok(result)
}

/// Send reaction to a single message id.
async fn send_reaction(
    client: &Client,
    peer: &tl::enums::InputPeer,
    msg_id: i32,
    emoji: &str,
) -> Result<()> {
    let request = tl::functions::messages::SendReaction {
        peer: peer.clone(),
        msg_id,
        reaction: Some(vec![tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
            emoticon: emoji.to_string(),
        })]),
        big: false,
        add_to_recent: false,
    };

    client
        .invoke(&request)
        .await
        .map_err(|e| Error::TelegramError(e.to_string()))?;

    Ok(())
}

/// Execute bulk reactions.
pub async fn run(args: ReactArgs) -> Result<()> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    let chat = find_chat(&client, &args.chat).await?;
    react_in_chat(&client, &chat, &args).await?;
    Ok(())
}

/// Reactions sent and failed by [`react_in_chat`].
#[derive(Debug, Default, PartialEq)]
struct ReactOutcome {
    sent: usize,
    errors: usize,
}

/// Whether a reaction error means Telegram wants us to slow down.
fn is_rate_limit_error(error: &str) -> bool {
    error.contains("FLOOD") || error.contains("wait")
}

/// React with `args.emoji` to the requested messages of `chat`, stopping at the first rate limit.
async fn react_in_chat(client: &Client, chat: &Peer, args: &ReactArgs) -> Result<ReactOutcome> {
    let input_peer = peer_to_input(chat);

    let mut ids = collect_message_ids(&args.ids, args.file.as_deref())?;
    if args.recent > 0 {
        let recent_ids = fetch_recent_ids(client, chat, args.recent, args.user_id).await?;
        ids.extend(recent_ids);
    }

    // Deduplicate while preserving order.
    let unique = dedup_in_order(ids);

    if unique.is_empty() {
        return Err(Error::InvalidArgument(
            "No valid message ids provided.".to_string(),
        ));
    }

    println!("Chat: {}", args.chat);
    println!("Emoji: {}", args.emoji);
    println!("Messages to react: {}", unique.len());
    if args.dry_run {
        println!("Dry run: reactions will not be sent.");
    }
    println!();

    let mut outcome = ReactOutcome::default();

    for msg_id in unique {
        println!("{} -> {}", args.emoji, msg_id);

        if args.dry_run {
            continue;
        }

        match send_reaction(client, &input_peer, msg_id, &args.emoji).await {
            Ok(()) => {
                outcome.sent += 1;
                sleep(Duration::from_millis(args.delay_ms)).await;
            }
            Err(e) => {
                outcome.errors += 1;
                let err_str = e.to_string();
                warn!("Error on {}: {}", msg_id, err_str);
                if is_rate_limit_error(&err_str) {
                    warn!("Rate limit detected, stopping early.");
                    break;
                }
            }
        }
    }

    println!();
    println!("Done.");
    println!("Sent: {}", outcome.sent);
    println!("Errors: {}", outcome.errors);

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain_number() {
        assert_eq!(parse_message_token("12345"), Some(12345));
    }

    #[test]
    fn parse_link_with_query() {
        assert_eq!(
            parse_message_token("https://t.me/channel/12345?single"),
            Some(12345)
        );
    }

    #[test]
    fn parse_link_without_query() {
        assert_eq!(parse_message_token("https://t.me/c/123/999"), Some(999));
    }

    #[test]
    fn parse_invalid() {
        assert_eq!(parse_message_token(""), None);
        assert_eq!(parse_message_token("abc"), None);
    }

    #[test]
    fn collect_ids_dedupes() {
        let ids = collect_message_ids(
            &[
                "123,124".to_string(),
                "https://t.me/c/1/123".to_string(),
                "125".to_string(),
            ],
            None,
        )
        .unwrap();
        assert_eq!(ids, vec![123, 124, 125]);
    }

    // --- group C2 tests ---

    use crate::test_support::{
        chat_peer, offline_telegram_client, tl_channel, tl_chat, tl_community, tl_megagroup,
        tl_user, user_peer,
    };

    fn args(ids: &[&str], recent: usize, dry_run: bool) -> ReactArgs {
        ReactArgs {
            chat: "News".to_string(),
            emoji: "🔥".to_string(),
            ids: ids.iter().map(|id| id.to_string()).collect(),
            file: None,
            recent,
            user_id: Some(5),
            delay_ms: 0,
            dry_run,
        }
    }

    #[test]
    fn test_peer_to_input_for_every_peer_kind() {
        let client = offline_telegram_client();
        let forbidden = tl::types::ChatForbidden {
            id: 6,
            title: "Kicked".to_string(),
        };

        let inputs = [
            peer_to_input(&user_peer(&client, tl_user(1))),
            peer_to_input(&user_peer(&client, tl::types::UserEmpty { id: 2 })),
            peer_to_input(&chat_peer(&client, tl_channel(3, "News"))),
            peer_to_input(&chat_peer(&client, tl_community(4, "Hub"))),
            peer_to_input(&chat_peer(&client, tl_chat(5, "Family"))),
            peer_to_input(&chat_peer(&client, forbidden)),
            peer_to_input(&chat_peer(&client, tl_megagroup(7, "Devs"))),
        ];

        let user = |user_id, access_hash| {
            tl::enums::InputPeer::User(tl::types::InputPeerUser {
                user_id,
                access_hash,
            })
        };
        let channel = |channel_id| {
            tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                channel_id,
                access_hash: 1,
            })
        };
        assert_eq!(
            inputs,
            [
                user(1, 1),
                user(2, 0),
                channel(3),
                channel(4),
                tl::enums::InputPeer::Chat(tl::types::InputPeerChat { chat_id: 5 }),
                tl::enums::InputPeer::Empty,
                channel(7),
            ]
        );
    }

    #[test]
    fn test_collect_message_ids_merges_file_after_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ids.txt");
        std::fs::write(&file, "7, 8\nhttps://t.me/c/1/9 nonsense\n7\n").unwrap();

        let ids = collect_message_ids(&["8 10".to_string()], Some(&file)).unwrap();

        assert_eq!(ids, vec![8, 10, 7, 9]);
    }

    #[test]
    fn test_collect_message_ids_reports_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();

        let err = collect_message_ids(&[], Some(&dir.path().join("missing.txt")))
            .expect_err("missing file");

        assert!(matches!(err, Error::InvalidArgument(_)), "{err:?}");
    }

    #[test]
    fn test_parse_message_token_rejects_non_numeric_link_tail() {
        assert_eq!(parse_message_token("https://t.me/channel/post?x=1"), None);
        assert_eq!(parse_message_token(" 42/ "), Some(42));
    }

    #[test]
    fn test_is_rate_limit_error_detects_flood_and_wait() {
        assert!(is_rate_limit_error("rpc error 420: FLOOD_WAIT_30"));
        assert!(is_rate_limit_error("please wait 5 seconds"));
        assert!(!is_rate_limit_error("MESSAGE_ID_INVALID"));
    }

    #[tokio::test]
    async fn test_react_in_chat_requires_message_ids() {
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));

        let err = react_in_chat(&client, &chat, &args(&["abc"], 0, false))
            .await
            .expect_err("no ids");

        assert!(matches!(err, Error::InvalidArgument(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_react_in_chat_dry_run_sends_nothing() {
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));

        let outcome = react_in_chat(&client, &chat, &args(&["1,2", "2"], 0, true))
            .await
            .expect("dry run");

        assert_eq!(outcome, ReactOutcome::default());
    }

    #[tokio::test]
    async fn test_react_in_chat_counts_failed_reactions() {
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));

        let outcome = react_in_chat(&client, &chat, &args(&["1", "2"], 0, false))
            .await
            .expect("errors are counted, not returned");

        assert_eq!(outcome, ReactOutcome { sent: 0, errors: 2 });
    }

    #[tokio::test]
    async fn test_react_in_chat_reports_errors_fetching_recent_messages() {
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));

        let err = react_in_chat(&client, &chat, &args(&[], 3, false))
            .await
            .expect_err("offline client cannot read messages");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }
}
