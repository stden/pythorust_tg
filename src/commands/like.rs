//! Like command - send reactions to messages from specific users
//!
//! Usage: telegram_reader like --chat "chat_alpha" --user "example_user" --emoji "❤️"

use std::time::Duration;

use grammers_client::message::InputReactions;
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::Client;
use grammers_tl_types as tl;
use rand::{Rng, RngExt};
use tokio::time::sleep;
use tracing::{info, warn};

use crate::chat::find_chat;
use crate::chat::{peer_raw_id, peer_title};
use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};

/// Configuration for the like command
#[derive(Debug, Clone)]
pub struct LikeConfig {
    /// Emoji to use for reaction (default: ❤️)
    pub emoji: String,
    /// Maximum messages to scan
    pub limit: usize,
    /// Delay between reactions in milliseconds (to avoid rate limits)
    pub delay_ms: u64,
}

impl Default for LikeConfig {
    fn default() -> Self {
        Self {
            emoji: "❤️".to_string(),
            limit: 500,
            delay_ms: 1500,
        }
    }
}

/// Result of like operation
#[derive(Debug, Default)]
pub struct LikeResult {
    pub liked_count: usize,
    pub skipped_count: usize,
    pub already_reacted_count: usize,
    pub error_count: usize,
    pub messages_scanned: usize,
}

/// Target user matcher: supports numeric IDs, @usernames and name substrings.
#[derive(Debug, Clone)]
enum SenderMatcher {
    Id(i64),
    Username(String),
    NameSubstr(String),
}

impl SenderMatcher {
    fn from_input(input: &str) -> Self {
        let trimmed = input.trim();
        if let Some(username) = trimmed.strip_prefix('@') {
            return Self::Username(username.to_lowercase());
        }

        if let Ok(id) = trimmed.parse::<i64>() {
            return Self::Id(id);
        }

        Self::NameSubstr(trimmed.to_lowercase())
    }

    fn description(&self) -> String {
        match self {
            SenderMatcher::Id(id) => format!("ID {}", id),
            SenderMatcher::Username(username) => format!("@{}", username),
            SenderMatcher::NameSubstr(substr) => substr.clone(),
        }
    }

    fn matches(&self, sender: &SenderInfo) -> bool {
        match self {
            SenderMatcher::Id(id) => sender.id.map(|sid| sid == *id).unwrap_or(false),
            SenderMatcher::Username(username) => sender
                .username
                .as_ref()
                .map(|u| u.to_lowercase() == *username)
                .unwrap_or(false),
            SenderMatcher::NameSubstr(substr) => {
                let display = sender.display_name.to_lowercase();
                let username_match = sender
                    .username
                    .as_ref()
                    .map(|u| u.to_lowercase().contains(substr))
                    .unwrap_or(false);
                display.contains(substr) || username_match
            }
        }
    }
}

/// Extracted sender info used for matching.
#[derive(Debug, Clone)]
struct SenderInfo {
    id: Option<i64>,
    username: Option<String>,
    display_name: String,
}

/// Get optional username from a Peer
fn get_peer_username(peer: &Peer) -> Option<String> {
    match peer {
        Peer::User(user) => user.username().map(|u| u.to_string()),
        Peer::Channel(channel) => channel.username().map(|u| u.to_string()),
        Peer::Group(group) => group.username().map(|u| u.to_string()),
        Peer::Community(_) => None,
    }
}

/// Build a normalized sender info struct
fn extract_sender_info(peer: &Peer) -> SenderInfo {
    SenderInfo {
        id: Some(peer_raw_id(peer)),
        username: get_peer_username(peer),
        display_name: peer_title(peer),
    }
}

/// Whether the peer's title contains `name_lower` (already lowercase); communities never match.
fn title_matches(peer: &Peer, name_lower: &str) -> bool {
    !matches!(peer, Peer::Community(_)) && peer_title(peer).to_lowercase().contains(name_lower)
}

/// Find chat by name (partial match in title)
async fn find_chat_by_name(client: &Client, name: &str) -> Result<Peer> {
    let name_lower = name.to_lowercase();
    let mut dialogs = client.iter_dialogs();

    while let Some(dialog) = dialogs
        .next()
        .await
        .map_err(|e| Error::TelegramError(e.to_string()))?
    {
        if title_matches(&dialog.peer, &name_lower) {
            info!(
                "Found chat: {} (searching for '{}')",
                peer_title(&dialog.peer),
                name
            );
            return Ok(dialog.peer);
        }
    }

    Err(Error::ChatNotFound(format!(
        "Chat containing '{}' not found",
        name
    )))
}

/// Check if a reaction matches the target emoji
fn reaction_matches_emoji(reaction: &tl::enums::Reaction, emoji: &str) -> bool {
    match reaction {
        tl::enums::Reaction::Emoji(r) => r.emoticon == emoji,
        _ => false,
    }
}

/// Detect if the current user already reacted with the target emoji
fn reactions_contain_my_emoji(reactions: &tl::types::MessageReactions, emoji: &str) -> bool {
    if let Some(list) = &reactions.recent_reactions {
        for reaction in list {
            let tl::enums::MessagePeerReaction::Reaction(reaction) = reaction;
            if reaction.my && reaction_matches_emoji(&reaction.reaction, emoji) {
                return true;
            }
        }
    }
    false
}

/// Get reactions from a message (if available)
fn message_reactions(message: &Message) -> Option<&tl::types::MessageReactions> {
    match &message.raw {
        tl::enums::Message::Message(m) => match &m.reactions {
            Some(tl::enums::MessageReactions::Reactions(r)) => Some(r),
            _ => None,
        },
        tl::enums::Message::Service(m) => match &m.reactions {
            Some(tl::enums::MessageReactions::Reactions(r)) => Some(r),
            _ => None,
        },
        _ => None,
    }
}

/// Determine whether we already placed the same emoji on this message
fn already_reacted_with_emoji(message: &Message, emoji: &str) -> bool {
    message_reactions(message)
        .map(|reactions| reactions_contain_my_emoji(reactions, emoji))
        .unwrap_or(false)
}

/// Extract flood wait seconds from an error string (best-effort)
fn parse_flood_wait_seconds(error: &str) -> Option<u64> {
    if let Some(idx) = error.find("FLOOD_WAIT_") {
        let start = idx + "FLOOD_WAIT_".len();
        let secs = error[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>();
        if let Ok(v) = secs.parse::<u64>() {
            return Some(v);
        }
    }

    if let Some(idx) = error.find("value:") {
        let start = idx + "value:".len();
        let secs = error[start..]
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>();
        if let Ok(v) = secs.parse::<u64>() {
            return Some(v);
        }
    }

    None
}

/// Human-like delay generator to avoid predictable timing
#[derive(Debug)]
struct HumanDelayStrategy {
    base_delay_ms: u64,
    current_delay_ms: u64,
    burst_len: u8,
}

impl HumanDelayStrategy {
    fn new(base_delay_ms: u64) -> Self {
        Self {
            base_delay_ms,
            current_delay_ms: base_delay_ms,
            burst_len: 0,
        }
    }

    fn drift_towards_base(&mut self) {
        if self.current_delay_ms > self.base_delay_ms {
            let diff = self.current_delay_ms - self.base_delay_ms;
            let step = (diff * 15).div_ceil(100); // ceil(diff * 0.15)
            self.current_delay_ms = self.current_delay_ms.saturating_sub(step.max(1));
        }
    }

    fn next_pause_ms(&mut self, rng: &mut impl Rng) -> u64 {
        self.drift_towards_base();
        self.burst_len = self.burst_len.saturating_add(1);

        let jitter_percent: u64 = rng.random_range(85..=130);
        let micro_offset: u64 = rng.random_range(90..=320);
        let mut pause_ms = (self.current_delay_ms.saturating_mul(jitter_percent) / 100)
            .saturating_add(micro_offset);

        // Occasionally insert a longer break to mimic a human taking a pause.
        if self.burst_len >= rng.random_range(3..=7) {
            let long_pause = rng.random_range(1200..=4500);
            pause_ms = pause_ms.saturating_add(long_pause);
            self.burst_len = 0;
        }

        pause_ms
    }

    fn register_flood_wait(&mut self) {
        self.current_delay_ms = (self.current_delay_ms.saturating_mul(2)).min(10_000);
        self.burst_len = 0;
    }
}

/// Like all messages from a specific user in a chat
pub async fn like_user_messages(
    chat_name: &str,
    user_name: &str,
    config: LikeConfig,
) -> Result<LikeResult> {
    let target = SenderMatcher::from_input(user_name);

    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    // Find chat
    let chat = match find_chat(&client, chat_name).await {
        Ok(peer) => peer,
        Err(_) => {
            warn!(
                "Chat '{}' not found via config/username lookup, trying dialog title search",
                chat_name
            );
            find_chat_by_name(&client, chat_name).await?
        }
    };

    like_in_chat(&client, &chat, &target, &config).await
}

/// What to do with a scanned message.
#[derive(Debug, PartialEq)]
enum Verdict {
    /// No sender, or not the target sender.
    Skip,
    AlreadyReacted,
    React,
}

/// Verdict for `message`, whose sender is `sender` (`message.sender()`).
fn like_verdict(
    sender: Option<&Peer>,
    message: &Message,
    target: &SenderMatcher,
    emoji: &str,
) -> Verdict {
    let Some(sender) = sender else {
        return Verdict::Skip;
    };
    if !target.matches(&extract_sender_info(sender)) {
        return Verdict::Skip;
    }
    if already_reacted_with_emoji(message, emoji) {
        return Verdict::AlreadyReacted;
    }
    Verdict::React
}

/// First 50 characters of a message on one line.
fn text_preview(text: &str) -> String {
    text.chars().take(50).collect::<String>().replace('\n', " ")
}

/// Scan the newest `config.limit` messages of `chat` and react to the target sender's ones.
async fn like_in_chat(
    client: &Client,
    chat: &Peer,
    target: &SenderMatcher,
    config: &LikeConfig,
) -> Result<LikeResult> {
    let mut rng = rand::rng();
    let mut delay_strategy = HumanDelayStrategy::new(config.delay_ms);
    let mut result = LikeResult::default();

    info!(
        "Scanning messages in chat, looking for sender '{}'",
        target.description()
    );

    // Iterate messages
    let mut iter = client.iter_messages(crate::chat::peer_ref(chat).await?);

    while let Some(msg) = iter.next().await.transpose() {
        let msg = msg.map_err(|e| Error::TelegramError(e.to_string()))?;
        result.messages_scanned += 1;

        if result.messages_scanned > config.limit {
            break;
        }

        match like_verdict(msg.sender(), &msg, target, &config.emoji) {
            Verdict::Skip => {
                result.skipped_count += 1;
                continue;
            }
            Verdict::AlreadyReacted => {
                result.already_reacted_count += 1;
                continue;
            }
            Verdict::React => {}
        }

        // Try to send reaction
        match client
            .send_reactions(
                crate::chat::peer_ref(chat).await?,
                msg.id(),
                InputReactions::emoticon(&config.emoji),
            )
            .await
        {
            Ok(()) => {
                result.liked_count += 1;
                println!(
                    "{} Лайк на сообщение {}: {}...",
                    config.emoji,
                    msg.id(),
                    text_preview(msg.text())
                );

                // Delay to avoid rate limits
                let delay_ms = delay_strategy.next_pause_ms(&mut rng);
                sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(e) => {
                let err_str = e.to_string();
                if let Some(wait_secs) = parse_flood_wait_seconds(&err_str) {
                    let wait = wait_secs + 1;
                    warn!("Rate limit hit, waiting {}s: {}", wait, err_str);
                    sleep(Duration::from_secs(wait)).await;
                    // Increase delay to reduce future flood waits and reset burst counter
                    delay_strategy.register_flood_wait();
                    continue;
                }
                warn!("Error on message {}: {}", msg.id(), err_str);
                result.error_count += 1;
            }
        }
    }

    Ok(result)
}

/// Main entry point for the like command
pub async fn run(chat: &str, user: &str, emoji: Option<&str>, limit: usize) -> Result<()> {
    let config = LikeConfig {
        emoji: emoji.unwrap_or("❤️").to_string(),
        limit,
        ..Default::default()
    };

    let matcher = SenderMatcher::from_input(user);
    println!("🔍 Ищу чат '{}'...", chat);
    println!("👤 Ищу сообщения от '{}'...", matcher.description());
    println!("💝 Буду ставить реакцию: {}", config.emoji);
    println!();

    let result = like_user_messages(chat, user, config).await?;

    print!("{}", like_summary(&result));

    Ok(())
}

/// Final report printed by [`run`].
fn like_summary(result: &LikeResult) -> String {
    format!(
        "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n\
         📊 Результат:\n\
         \x20  Просканировано сообщений: {}\n\
         \x20  Поставлено лайков: {}\n\
         \x20  Пропущено по фильтру отправителя: {}\n\
         \x20  Уже была наша реакция: {}\n\
         \x20  Ошибок: {}\n",
        result.messages_scanned,
        result.liked_count,
        result.skipped_count,
        result.already_reacted_count,
        result.error_count
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, SeedableRng};

    #[test]
    fn test_default_config() {
        let config = LikeConfig::default();
        assert_eq!(config.emoji, "❤️");
        assert_eq!(config.limit, 500);
        assert_eq!(config.delay_ms, 1500);
    }

    #[test]
    fn test_custom_config() {
        let config = LikeConfig {
            emoji: "🔥".to_string(),
            limit: 100,
            delay_ms: 1000,
        };
        assert_eq!(config.emoji, "🔥");
        assert_eq!(config.limit, 100);
        assert_eq!(config.delay_ms, 1000);
    }

    #[test]
    fn test_like_result_default() {
        let result = LikeResult::default();
        assert_eq!(result.liked_count, 0);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.already_reacted_count, 0);
        assert_eq!(result.error_count, 0);
        assert_eq!(result.messages_scanned, 0);
    }

    #[test]
    fn test_like_result_accumulation() {
        let result = LikeResult {
            liked_count: 50,
            messages_scanned: 500,
            error_count: 2,
            already_reacted_count: 3,
            ..Default::default()
        };

        assert_eq!(result.liked_count, 50);
        assert_eq!(result.messages_scanned, 500);
        assert_eq!(result.error_count, 2);
        assert_eq!(result.already_reacted_count, 3);
    }

    #[test]
    fn test_config_clone() {
        let config = LikeConfig::default();
        let cloned = config.clone();
        assert_eq!(config.emoji, cloned.emoji);
        assert_eq!(config.limit, cloned.limit);
    }

    #[test]
    fn test_various_emojis() {
        let emojis = vec!["❤️", "👍", "🔥", "😍", "👏", "🎉", "💯", "⭐"];
        for emoji in emojis {
            let config = LikeConfig {
                emoji: emoji.to_string(),
                ..Default::default()
            };
            assert_eq!(config.emoji, emoji);
        }
    }

    fn sender_info(id: Option<i64>, username: Option<&str>, display_name: &str) -> SenderInfo {
        SenderInfo {
            id,
            username: username.map(|u| u.to_string()),
            display_name: display_name.to_string(),
        }
    }

    #[test]
    fn matcher_by_id() {
        let matcher = SenderMatcher::from_input("12345");
        let sender = sender_info(Some(12345), Some("user"), "User Name");
        assert!(matcher.matches(&sender));

        let other = sender_info(Some(678), Some("user"), "User Name");
        assert!(!matcher.matches(&other));
    }

    #[test]
    fn matcher_by_username() {
        let matcher = SenderMatcher::from_input("@sample_handle");
        let sender = sender_info(Some(1), Some("sample_handle"), "example_sender");
        assert!(matcher.matches(&sender));

        let other = sender_info(Some(1), Some("not_match"), "example_sender");
        assert!(!matcher.matches(&other));
    }

    #[test]
    fn matcher_by_name_substring() {
        let matcher = SenderMatcher::from_input("example");
        let sender = sender_info(Some(1), Some("personexample"), "example_sender");
        assert!(matcher.matches(&sender));

        let other = sender_info(Some(1), Some("sample_handle"), "sample_client");
        assert!(!matcher.matches(&other));
    }

    fn make_peer_reaction(my: bool, emoji: &str) -> tl::enums::MessagePeerReaction {
        tl::enums::MessagePeerReaction::Reaction(tl::types::MessagePeerReaction {
            big: false,
            unread: false,
            my,
            peer_id: tl::enums::Peer::User(tl::types::PeerUser { user_id: 42 }),
            date: 0,
            reaction: tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
                emoticon: emoji.to_string(),
            }),
        })
    }

    #[test]
    fn detect_existing_reaction() {
        let reactions = tl::types::MessageReactions {
            min: false,
            can_see_list: true,
            reactions_as_tags: false,
            results: Vec::new(),
            recent_reactions: Some(vec![make_peer_reaction(true, "❤️")]),
            top_reactors: None,
        };

        assert!(reactions_contain_my_emoji(&reactions, "❤️"));
        assert!(!reactions_contain_my_emoji(&reactions, "🔥"));
    }

    #[test]
    fn detect_only_my_reaction_counts() {
        let reactions = tl::types::MessageReactions {
            min: false,
            can_see_list: true,
            reactions_as_tags: false,
            results: Vec::new(),
            recent_reactions: Some(vec![
                make_peer_reaction(false, "❤️"),
                make_peer_reaction(true, "🔥"),
            ]),
            top_reactors: None,
        };

        assert!(reactions_contain_my_emoji(&reactions, "🔥"));
        assert!(!reactions_contain_my_emoji(&reactions, "❤️"));
    }

    #[test]
    fn test_human_delay_jitter_range() {
        let mut rng = StdRng::seed_from_u64(42);
        let mut strategy = HumanDelayStrategy::new(1500);

        let delay1 = strategy.next_pause_ms(&mut rng);
        let delay2 = strategy.next_pause_ms(&mut rng);

        let min_delay = (1500 * 85) / 100 + 90; // jitter + micro offset
        let max_delay = (1500 * 130) / 100 + 320 + 4500; // jitter + micro offset + long pause

        assert!(delay1 >= min_delay && delay1 <= max_delay);
        assert!(delay2 >= min_delay && delay2 <= max_delay);
        assert_ne!(delay1, delay2);
    }

    #[test]
    fn test_human_delay_handles_flood_wait() {
        let mut rng = StdRng::seed_from_u64(7);
        let mut strategy = HumanDelayStrategy::new(1000);

        strategy.register_flood_wait();
        assert_eq!(strategy.current_delay_ms, 2000);

        let delay = strategy.next_pause_ms(&mut rng);
        assert_eq!(strategy.current_delay_ms, 1850);
        let min_delay = (1850 * 85) / 100 + 90;
        let max_delay = (1850 * 130) / 100 + 320;
        assert!(delay >= min_delay && delay <= max_delay);

        // Drift back toward base after several pauses
        for _ in 0..5 {
            strategy.next_pause_ms(&mut rng);
        }
        assert!(strategy.current_delay_ms < 2000);
        assert!(strategy.current_delay_ms >= 1000);
    }

    #[test]
    fn parse_flood_wait_seconds_parses_flood_wait_prefix() {
        assert_eq!(parse_flood_wait_seconds("FLOOD_WAIT_15"), Some(15));
        assert_eq!(
            parse_flood_wait_seconds("RPCError: FLOOD_WAIT_120 (cause)"),
            Some(120)
        );
    }

    #[test]
    fn parse_flood_wait_seconds_parses_value_prefix() {
        assert_eq!(
            parse_flood_wait_seconds("rpc error value: 42 exceeded"),
            Some(42)
        );
        assert_eq!(parse_flood_wait_seconds("value: 7 seconds"), Some(7));
    }

    #[test]
    fn parse_flood_wait_seconds_returns_none_on_invalid() {
        assert_eq!(parse_flood_wait_seconds("FLOOD_WAIT_"), None);
        assert_eq!(parse_flood_wait_seconds("value: none"), None);
        assert_eq!(parse_flood_wait_seconds("no wait info"), None);
    }

    #[test]
    fn reaction_matches_emoji_only_for_emoji_reactions() {
        let emoji = tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
            emoticon: "🔥".to_string(),
        });
        let custom =
            tl::enums::Reaction::CustomEmoji(tl::types::ReactionCustomEmoji { document_id: 123 });
        let paid = tl::enums::Reaction::Paid;

        assert!(reaction_matches_emoji(&emoji, "🔥"));
        assert!(!reaction_matches_emoji(&emoji, "❤️"));
        assert!(!reaction_matches_emoji(&custom, "🔥"));
        assert!(!reaction_matches_emoji(&paid, "🔥"));
    }

    #[test]
    fn sender_matcher_description_formats_variants() {
        let id = SenderMatcher::from_input("123");
        let username = SenderMatcher::from_input("@UserName");
        let name = SenderMatcher::from_input("example_sender");

        assert_eq!(id.description(), "ID 123");
        assert_eq!(username.description(), "@username");
        assert_eq!(name.description(), "example_sender");
    }

    // --- group C2 tests ---

    use crate::test_support::{
        chat_peer, message_from_raw, offline_telegram_client, tl_channel, tl_chat, tl_community,
        tl_megagroup, tl_message, tl_user, user_peer,
    };

    fn my_reactions(emoji: &str) -> tl::enums::MessageReactions {
        tl::types::MessageReactions {
            min: false,
            can_see_list: true,
            reactions_as_tags: false,
            results: Vec::new(),
            recent_reactions: Some(vec![make_peer_reaction(true, emoji)]),
            top_reactors: None,
        }
        .into()
    }

    fn message_with_reactions(
        client: &Client,
        reactions: Option<tl::enums::MessageReactions>,
    ) -> Message {
        message_from_raw(
            client,
            tl::types::Message {
                reactions,
                ..tl_message(0)
            },
        )
    }

    fn ann() -> tl::types::User {
        tl::types::User {
            first_name: Some("Ann".to_string()),
            username: Some("Ann_K".to_string()),
            ..tl_user(7)
        }
    }

    #[test]
    fn test_get_peer_username_for_every_peer_kind() {
        let client = offline_telegram_client();
        let channel = tl::types::Channel {
            username: Some("news".to_string()),
            ..tl_channel(1, "News")
        };
        let group = tl::types::Channel {
            username: Some("devs".to_string()),
            ..tl_megagroup(2, "Devs")
        };

        let usernames = [
            get_peer_username(&user_peer(&client, ann())),
            get_peer_username(&chat_peer(&client, channel)),
            get_peer_username(&chat_peer(&client, group)),
            get_peer_username(&chat_peer(&client, tl_chat(3, "Family"))),
            get_peer_username(&chat_peer(&client, tl_community(4, "Hub"))),
        ];

        assert_eq!(
            usernames,
            [
                Some("Ann_K".to_string()),
                Some("news".to_string()),
                Some("devs".to_string()),
                None,
                None
            ]
        );
    }

    #[test]
    fn test_extract_sender_info_collects_id_username_and_name() {
        let client = offline_telegram_client();

        let info = extract_sender_info(&user_peer(&client, ann()));

        assert_eq!(info.id, Some(7));
        assert_eq!(info.username.as_deref(), Some("Ann_K"));
        assert_eq!(info.display_name, "Ann");
    }

    #[test]
    fn test_already_reacted_with_emoji_reads_regular_and_service_messages() {
        let client = offline_telegram_client();
        let service = message_from_raw(
            &client,
            tl::types::MessageService {
                out: false,
                mentioned: false,
                media_unread: false,
                reactions_are_possible: true,
                silent: false,
                post: false,
                legacy: false,
                id: 2,
                from_id: None,
                peer_id: tl::types::PeerUser { user_id: 1 }.into(),
                saved_peer_id: None,
                reply_to: None,
                date: 0,
                action: tl::enums::MessageAction::Empty,
                reactions: Some(my_reactions("🔥")),
                ttl_period: None,
            },
        );
        let mut plain_service = service.clone();
        if let tl::enums::Message::Service(raw) = &mut plain_service.raw {
            raw.reactions = None;
        }
        let liked = message_with_reactions(&client, Some(my_reactions("❤️")));

        assert!(already_reacted_with_emoji(&liked, "❤️"));
        assert!(!already_reacted_with_emoji(&liked, "🔥"));
        assert!(already_reacted_with_emoji(&service, "🔥"));
        assert!(!already_reacted_with_emoji(&plain_service, "🔥"));
    }

    #[test]
    fn test_already_reacted_with_emoji_false_without_reactions() {
        let client = offline_telegram_client();
        let plain = message_with_reactions(&client, None);
        let empty = message_from_raw(
            &client,
            tl::types::MessageEmpty {
                id: 3,
                peer_id: None,
            },
        );

        assert!(!already_reacted_with_emoji(&plain, "❤️"));
        assert!(!already_reacted_with_emoji(&empty, "❤️"));
    }

    #[test]
    fn test_reactions_contain_my_emoji_false_without_recent_list() {
        let reactions = tl::types::MessageReactions {
            min: false,
            can_see_list: false,
            reactions_as_tags: false,
            results: Vec::new(),
            recent_reactions: None,
            top_reactors: None,
        };

        assert!(!reactions_contain_my_emoji(&reactions, "❤️"));
    }

    #[test]
    fn test_like_verdict_for_each_case() {
        let client = offline_telegram_client();
        let target = SenderMatcher::from_input("@ann_k");
        let ann = user_peer(&client, ann());
        let other = user_peer(&client, tl_user(8));
        let fresh = message_with_reactions(&client, None);
        let liked = message_with_reactions(&client, Some(my_reactions("❤️")));

        assert_eq!(like_verdict(None, &fresh, &target, "❤️"), Verdict::Skip);
        assert_eq!(
            like_verdict(Some(&other), &fresh, &target, "❤️"),
            Verdict::Skip
        );
        assert_eq!(
            like_verdict(Some(&ann), &liked, &target, "❤️"),
            Verdict::AlreadyReacted
        );
        assert_eq!(
            like_verdict(Some(&ann), &fresh, &target, "❤️"),
            Verdict::React
        );
    }

    #[test]
    fn test_title_matches_substring_ignoring_case() {
        let client = offline_telegram_client();

        assert!(title_matches(
            &chat_peer(&client, tl_chat(1, "Rust Club")),
            "rust"
        ));
        assert!(!title_matches(
            &chat_peer(&client, tl_chat(1, "Rust Club")),
            "go"
        ));
    }

    #[test]
    fn test_title_matches_skips_communities() {
        let client = offline_telegram_client();

        assert!(!title_matches(
            &chat_peer(&client, tl_community(2, "Rust Hub")),
            "rust"
        ));
    }

    #[test]
    fn test_text_preview_keeps_fifty_characters_on_one_line() {
        let text = format!("Привет\nмир {}", "я".repeat(60));

        let preview = text_preview(&text);

        assert_eq!(preview.chars().count(), 50);
        assert!(preview.starts_with("Привет мир яя"));
    }

    #[tokio::test]
    async fn test_like_in_chat_reports_telegram_errors() {
        let client = offline_telegram_client();
        let chat = chat_peer(&client, tl_channel(1, "News"));

        let err = like_in_chat(
            &client,
            &chat,
            &SenderMatcher::from_input("ann"),
            &LikeConfig::default(),
        )
        .await
        .expect_err("offline client cannot read messages");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_find_chat_by_name_reports_telegram_errors() {
        let err = find_chat_by_name(&offline_telegram_client(), "News")
            .await
            .expect_err("offline client cannot list dialogs");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }

    #[test]
    fn test_like_summary_lists_every_counter() {
        let result = LikeResult {
            liked_count: 3,
            skipped_count: 4,
            already_reacted_count: 2,
            error_count: 1,
            messages_scanned: 10,
        };

        assert_eq!(
            like_summary(&result),
            "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n📊 Результат:\n   \
             Просканировано сообщений: 10\n   Поставлено лайков: 3\n   \
             Пропущено по фильтру отправителя: 4\n   Уже была наша реакция: 2\n   \
             Ошибок: 1\n"
        );
    }
}
