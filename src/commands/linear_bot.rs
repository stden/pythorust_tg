//! Linear bot - Telegram bot for creating Linear issues.

use std::collections::HashSet;
use std::env;

use grammers_client::message::Message;
use grammers_client::Client;
use regex::Regex;
use tokio::signal;

use super::peer_info::sender_id;
use crate::error::{Error, Result};
use crate::linear::{CreateIssueInput, LinearClient};

/// Linear bot configuration.
#[derive(Debug, Clone)]
pub struct LinearBotConfig {
    pub command_prefix: String,
    pub team_key: Option<String>,
    pub project_id: Option<String>,
    pub default_priority: i32,
    pub allowed_sender_ids: HashSet<i64>,
}

impl Default for LinearBotConfig {
    fn default() -> Self {
        Self {
            command_prefix: "!linear".to_string(),
            team_key: None,
            project_id: None,
            default_priority: 1,
            allowed_sender_ids: HashSet::new(),
        }
    }
}

impl LinearBotConfig {
    /// Load configuration from environment variables.
    pub fn from_env() -> Self {
        let command_prefix = env::var("LINEAR_COMMAND_PREFIX")
            .unwrap_or_else(|_| "!linear".to_string())
            .trim()
            .to_string();

        let team_key = env::var("LINEAR_TEAM_KEY").ok();
        let project_id = env::var("LINEAR_PROJECT_ID").ok();

        let default_priority = env::var("LINEAR_DEFAULT_PRIORITY")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);

        let allowed_sender_ids = env::var("LINEAR_ALLOWED_SENDERS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse::<i64>().ok())
            .collect();

        Self {
            command_prefix: if command_prefix.is_empty() {
                "!linear".to_string()
            } else {
                command_prefix
            },
            team_key,
            project_id,
            default_priority,
            allowed_sender_ids,
        }
    }
}

/// Linear bot handler.
pub struct LinearBot {
    config: LinearBotConfig,
    linear: LinearClient,
    command_pattern: Regex,
}

impl LinearBot {
    /// Create new bot with config.
    pub fn new(config: LinearBotConfig) -> Result<Self> {
        Self::with_client(config, LinearClient::from_optional_key(None)?)
    }

    /// Create a bot that files issues through `linear`.
    fn with_client(config: LinearBotConfig, linear: LinearClient) -> Result<Self> {
        let pattern = format!(r"^{}\s+(.+)", regex::escape(&config.command_prefix));
        let command_pattern = Regex::new(&pattern)
            .map_err(|e| Error::InvalidArgument(format!("Invalid regex: {}", e)))?;

        Ok(Self {
            config,
            linear,
            command_pattern,
        })
    }

    /// Check if message matches command pattern.
    pub fn matches(&self, text: &str) -> Option<String> {
        self.command_pattern
            .captures(text)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_string())
    }

    /// Check if sender is allowed.
    pub fn is_sender_allowed(&self, sender_id: i64) -> bool {
        self.config.allowed_sender_ids.is_empty()
            || self.config.allowed_sender_ids.contains(&sender_id)
    }

    /// Split payload into title and description.
    fn split_payload(payload: &str) -> (String, Option<String>) {
        if let Some((title, desc)) = payload.split_once('|') {
            let desc = desc.trim();
            (
                title.trim().to_string(),
                if desc.is_empty() {
                    None
                } else {
                    Some(desc.to_string())
                },
            )
        } else {
            (payload.trim().to_string(), None)
        }
    }

    /// Merge description with reply text.
    fn merge_description(description: Option<&str>, reply_text: Option<&str>) -> Option<String> {
        let reply_text = reply_text.map(|s| s.trim()).filter(|s| !s.is_empty());
        let description = description.map(|s| s.trim()).filter(|s| !s.is_empty());

        match (description, reply_text) {
            (Some(desc), Some(reply)) => Some(format!(
                "{}\n\nИсходное сообщение из Telegram:\n{}",
                desc, reply
            )),
            (None, Some(reply)) => Some(format!("Исходное сообщение из Telegram:\n{}", reply)),
            (Some(desc), None) => Some(desc.to_string()),
            (None, None) => None,
        }
    }

    /// Handle incoming message.
    pub async fn handle_message(
        &self,
        _client: &Client,
        msg: &Message,
        reply_text: Option<&str>,
    ) -> Result<String> {
        let text = msg.text();

        // Check command pattern
        let payload = self
            .matches(text)
            .ok_or_else(|| Error::InvalidArgument("Message doesn't match command".to_string()))?;

        // Check sender
        if !self.is_sender_allowed(sender_id(msg.sender())) {
            return Err(Error::InvalidArgument("Sender not allowed".to_string()));
        }

        // Check team key
        let team_key = self
            .config
            .team_key
            .as_ref()
            .ok_or_else(|| Error::InvalidArgument("LINEAR_TEAM_KEY не задан".to_string()))?;

        let (title, description) = Self::split_payload(&payload);
        if title.is_empty() {
            return Err(Error::InvalidArgument(
                "Нужно указать заголовок задачи после команды".to_string(),
            ));
        }

        let full_description = Self::merge_description(description.as_deref(), reply_text);

        let input = CreateIssueInput {
            team_key: team_key.clone(),
            title,
            description: full_description,
            project_id: self.config.project_id.clone(),
            priority: Some(self.config.default_priority),
            assignee_id: None,
            label_ids: vec![],
        };

        let issue = self.linear.create_issue(input).await?;

        let identifier = issue.identifier.as_deref().unwrap_or("");
        let url = issue.url.as_deref().unwrap_or("");

        Ok(format!("Создана задача {} {}", identifier, url)
            .trim()
            .to_string())
    }
}

/// Run Linear bot (polling version for grammers 0.8).
pub async fn run_linear_bot(client: Client) -> Result<()> {
    let config = LinearBotConfig::from_env();
    let bot = LinearBot::new(config.clone())?;

    tracing::info!(
        "Linear bot запущен. Команда {}, команда: {}, разрешённые отправители: {}",
        config.command_prefix,
        config.team_key.as_deref().unwrap_or("не задана"),
        allowed_senders_label(&config)
    );

    // Polling implementation for grammers 0.8
    let mut last_seen_id: Option<i32> = None;

    loop {
        tokio::select! {
            _ = signal::ctrl_c() => {
                tracing::info!("Остановка бота...");
                break;
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(2)) => {
                poll_dialogs(&client, &bot, &mut last_seen_id).await;
            }
        }
    }

    Ok(())
}

/// Allowed sender ids for the startup log, or "все" when everyone is allowed.
fn allowed_senders_label(config: &LinearBotConfig) -> String {
    if config.allowed_sender_ids.is_empty() {
        return "все".to_string();
    }

    config
        .allowed_sender_ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Check the newest message of every dialog once; a failed dialog request ends the round.
async fn poll_dialogs(client: &Client, bot: &LinearBot, last_seen_id: &mut Option<i32>) {
    let mut dialogs = client.iter_dialogs();

    while let Some(dialog) = dialogs.next().await.transpose() {
        let dialog = match dialog {
            Ok(dialog) => dialog,
            Err(error) => {
                tracing::error!("Не удалось получить диалоги: {}", error);
                return;
            }
        };
        let chat = &dialog.peer;
        let reference = match crate::chat::peer_ref(chat).await {
            Ok(reference) => reference,
            Err(error) => {
                eprintln!(
                    "Не удалось получить ссылку на чат {:?}: {}",
                    chat.id(),
                    error
                );
                continue;
            }
        };
        let mut messages = client.iter_messages(reference);

        match messages.next().await {
            Ok(Some(msg)) => process_message(client, bot, &msg, last_seen_id).await,
            Ok(None) => {}
            Err(error) => {
                tracing::error!(
                    "Не удалось получить сообщения чата {:?}: {}",
                    chat.id(),
                    error
                );
            }
        }
    }
}

/// Answer `msg` if it is a new incoming command; remember the newest message seen.
async fn process_message(
    client: &Client,
    bot: &LinearBot,
    msg: &Message,
    last_seen_id: &mut Option<i32>,
) {
    let msg_id = msg.id();
    if let Some(last_id) = *last_seen_id {
        if msg_id <= last_id {
            return;
        }
    }

    if msg.outgoing() {
        *last_seen_id = Some(msg_id);
        return;
    }

    let text = msg.text();
    if bot.matches(text).is_some() {
        match bot.handle_message(client, msg, None).await {
            Ok(response) => {
                if let Err(e) = msg.reply(response).await {
                    tracing::error!("Failed to send reply: {}", e);
                }
            }
            Err(e) => {
                let error_msg = format!("Ошибка: {}", e);
                if let Err(e) = msg.reply(error_msg).await {
                    tracing::error!("Failed to send error reply: {}", e);
                }
            }
        }
    }

    *last_seen_id = Some(msg_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{LazyLock, Mutex};

    static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, original }
        }

        fn remove(key: &'static str) -> Self {
            let original = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn build_bot(config: LinearBotConfig) -> LinearBot {
        let linear = LinearClient::new("test-key").expect("linear client");
        LinearBot::with_client(config, linear).expect("bot")
    }

    #[test]
    fn test_split_payload() {
        let (title, desc) = LinearBot::split_payload("Title | Description");
        assert_eq!(title, "Title");
        assert_eq!(desc, Some("Description".to_string()));

        let (title, desc) = LinearBot::split_payload("Just title");
        assert_eq!(title, "Just title");
        assert_eq!(desc, None);

        let (title, desc) = LinearBot::split_payload("Title | ");
        assert_eq!(title, "Title");
        assert_eq!(desc, None);
    }

    #[test]
    fn test_merge_description() {
        let result = LinearBot::merge_description(Some("Desc"), Some("Reply"));
        assert!(result.unwrap().contains("Desc"));

        let result = LinearBot::merge_description(None, Some("Reply"));
        assert!(result.unwrap().contains("Исходное сообщение"));

        let result = LinearBot::merge_description(Some("Desc"), None);
        assert_eq!(result, Some("Desc".to_string()));

        let result = LinearBot::merge_description(None, None);
        assert_eq!(result, None);
    }

    #[test]
    fn config_from_env_defaults_command_prefix_when_missing() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::remove("LINEAR_COMMAND_PREFIX");

        let config = LinearBotConfig::from_env();
        assert_eq!(config.command_prefix, "!linear");
    }

    #[test]
    fn config_from_env_trims_command_prefix() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("LINEAR_COMMAND_PREFIX", "  !do  ");

        let config = LinearBotConfig::from_env();
        assert_eq!(config.command_prefix, "!do");
    }

    #[test]
    fn config_from_env_parses_default_priority() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("LINEAR_DEFAULT_PRIORITY", "3");

        let config = LinearBotConfig::from_env();
        assert_eq!(config.default_priority, 3);
    }

    #[test]
    fn config_from_env_ignores_invalid_default_priority() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("LINEAR_DEFAULT_PRIORITY", "not-a-number");

        let config = LinearBotConfig::from_env();
        assert_eq!(config.default_priority, 1);
    }

    #[test]
    fn config_from_env_parses_allowed_senders() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("LINEAR_ALLOWED_SENDERS", " 1, 2, x, , 3 ");

        let config = LinearBotConfig::from_env();
        assert!(config.allowed_sender_ids.contains(&1));
        assert!(config.allowed_sender_ids.contains(&2));
        assert!(config.allowed_sender_ids.contains(&3));
        assert_eq!(config.allowed_sender_ids.len(), 3);
    }

    #[test]
    fn matches_extracts_payload_after_prefix() {
        let bot = build_bot(LinearBotConfig {
            command_prefix: "!linear".to_string(),
            ..LinearBotConfig::default()
        });

        assert_eq!(bot.matches("!linear hello"), Some("hello".to_string()));
        assert_eq!(
            bot.matches("!linear   hi there"),
            Some("hi there".to_string())
        );
        assert_eq!(bot.matches("!linear"), None);
        assert_eq!(bot.matches("prefix !linear hi"), None);
    }

    #[test]
    fn is_sender_allowed_allows_everyone_when_list_empty() {
        let bot = build_bot(LinearBotConfig::default());
        assert!(bot.is_sender_allowed(1));
        assert!(bot.is_sender_allowed(999));
    }

    #[test]
    fn is_sender_allowed_filters_when_allowlist_set() {
        let mut allowed = std::collections::HashSet::new();
        allowed.insert(10);
        allowed.insert(20);

        let bot = build_bot(LinearBotConfig {
            allowed_sender_ids: allowed,
            ..LinearBotConfig::default()
        });

        assert!(bot.is_sender_allowed(10));
        assert!(bot.is_sender_allowed(20));
        assert!(!bot.is_sender_allowed(30));
    }

    // --- group C2 tests ---

    use crate::test_support::{
        incoming_text, message_from_raw, offline_telegram_client, run_with_deadline, tl_message,
    };
    use grammers_tl_types as tl;
    use httpmock::prelude::*;
    use std::time::Duration;

    const ISSUE_URL: &str = "https://linear.app/acme/issue/ENG-7";

    fn mocked_bot(server: &MockServer, team_key: Option<&str>) -> LinearBot {
        let linear =
            LinearClient::with_base_url("test-key", server.url("/graphql")).expect("client");
        let config = LinearBotConfig {
            team_key: team_key.map(str::to_string),
            ..LinearBotConfig::default()
        };
        LinearBot::with_client(config, linear).expect("bot")
    }

    /// Mocks for a successful issue creation: (team lookup, issue mutation).
    fn issue_created() -> serde_json::Value {
        serde_json::json!({
            "data": { "issueCreate": { "success": true, "issue": {
                "id": "issue-1", "identifier": "ENG-7", "title": "Fix login", "url": ISSUE_URL
            } } }
        })
    }

    fn mock_issue_creation(server: &MockServer) -> (httpmock::Mock<'_>, httpmock::Mock<'_>) {
        let team = server.mock(|when, then| {
            when.method(POST)
                .path("/graphql")
                .body_includes("query TeamId");
            then.status(200).json_body(serde_json::json!({
                "data": { "team": { "id": "team-1", "name": "Eng", "key": "ENG" } }
            }));
        });
        let issue = server.mock(|when, then| {
            when.method(POST)
                .path("/graphql")
                .body_includes("mutation IssueCreate");
            then.status(200).json_body(issue_created());
        });
        (team, issue)
    }

    #[test]
    fn test_config_from_env_restores_default_for_blank_prefix() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("LINEAR_COMMAND_PREFIX", "   ");

        assert_eq!(LinearBotConfig::from_env().command_prefix, "!linear");
    }

    #[test]
    fn test_allowed_senders_label_lists_ids_or_everyone() {
        let everyone = LinearBotConfig::default();
        let one = LinearBotConfig {
            allowed_sender_ids: HashSet::from([42]),
            ..LinearBotConfig::default()
        };

        assert_eq!(allowed_senders_label(&everyone), "все");
        assert_eq!(allowed_senders_label(&one), "42");
    }

    #[tokio::test]
    async fn test_handle_message_creates_issue_with_reply_context() {
        let server = MockServer::start_async().await;
        // Created first, so httpmock prefers it when the reply text is in the request.
        let with_context = server.mock(|when, then| {
            when.method(POST)
                .path("/graphql")
                .body_includes("mutation IssueCreate")
                .body_includes("Original report");
            then.status(200).json_body(issue_created());
        });
        let (team, _) = mock_issue_creation(&server);
        let client = offline_telegram_client();
        let msg = incoming_text(&client, 1, "!linear Fix login | Users get 500", 0);

        let response = mocked_bot(&server, Some("ENG"))
            .handle_message(&client, &msg, Some("Original report"))
            .await
            .expect("issue created");

        assert_eq!(response, format!("Создана задача ENG-7 {ISSUE_URL}"));
        team.assert();
        with_context.assert();
    }

    #[tokio::test]
    async fn test_handle_message_rejects_invalid_requests_before_calling_linear() {
        let server = MockServer::start_async().await;
        let (team, _) = mock_issue_creation(&server);
        let client = offline_telegram_client();
        let restricted = LinearBot {
            config: LinearBotConfig {
                team_key: Some("ENG".to_string()),
                allowed_sender_ids: HashSet::from([5]),
                ..LinearBotConfig::default()
            },
            ..mocked_bot(&server, Some("ENG"))
        };

        let cases = [
            (mocked_bot(&server, Some("ENG")), "hello", "doesn't match"),
            (restricted, "!linear Fix login", "Sender not allowed"),
            (
                mocked_bot(&server, None),
                "!linear Fix login",
                "LINEAR_TEAM_KEY",
            ),
            (
                mocked_bot(&server, Some("ENG")),
                "!linear | details",
                "заголовок",
            ),
        ];
        for (bot, text, expected) in cases {
            let err = bot
                .handle_message(&client, &incoming_text(&client, 1, text, 0), None)
                .await
                .expect_err(text);
            assert!(err.to_string().contains(expected), "{text}: {err}");
        }
        team.assert_calls(0);
    }

    #[test]
    fn test_poll_dialogs_stops_on_telegram_error() {
        let result = run_with_deadline(Duration::from_secs(10), async {
            let bot = build_bot(LinearBotConfig::default());
            let mut last_seen_id = None;
            poll_dialogs(&offline_telegram_client(), &bot, &mut last_seen_id).await;
            last_seen_id
        });

        assert_eq!(result, Some(None), "polling must give up on errors");
    }

    #[tokio::test]
    async fn test_process_message_skips_seen_messages() {
        let server = MockServer::start_async().await;
        let (team, _) = mock_issue_creation(&server);
        let client = offline_telegram_client();
        let mut last_seen_id = Some(5);

        let msg = incoming_text(&client, 5, "!linear Fix login", 0);
        process_message(
            &client,
            &mocked_bot(&server, Some("ENG")),
            &msg,
            &mut last_seen_id,
        )
        .await;

        assert_eq!(last_seen_id, Some(5));
        team.assert_calls(0);
    }

    #[tokio::test]
    async fn test_process_message_only_remembers_outgoing_and_plain_messages() {
        let server = MockServer::start_async().await;
        let (team, _) = mock_issue_creation(&server);
        let client = offline_telegram_client();
        let bot = mocked_bot(&server, Some("ENG"));
        let outgoing = message_from_raw(
            &client,
            tl::types::Message {
                id: 6,
                message: "!linear Fix login".to_string(),
                ..tl_message(0)
            },
        );
        let mut last_seen_id = None;

        process_message(&client, &bot, &outgoing, &mut last_seen_id).await;
        assert_eq!(last_seen_id, Some(6));

        process_message(
            &client,
            &bot,
            &incoming_text(&client, 7, "hello", 0),
            &mut last_seen_id,
        )
        .await;
        assert_eq!(last_seen_id, Some(7));
        team.assert_calls(0);
    }

    #[tokio::test]
    async fn test_process_message_handles_new_commands_even_if_reply_fails() {
        let server = MockServer::start_async().await;
        let (team, issue) = mock_issue_creation(&server);
        let client = offline_telegram_client();
        let mut last_seen_id = Some(7);

        for (id, bot) in [
            (8, mocked_bot(&server, Some("ENG"))),
            (9, mocked_bot(&server, None)),
        ] {
            let msg = incoming_text(&client, id, "!linear Fix login", 0);
            process_message(&client, &bot, &msg, &mut last_seen_id).await;
            assert_eq!(last_seen_id, Some(id));
        }
        team.assert_calls(1);
        issue.assert_calls(1);
    }
}
