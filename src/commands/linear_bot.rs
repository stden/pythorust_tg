//! Linear bot - Telegram bot for creating Linear issues.

use super::delivery::Delivery;
use crate::chat::get_sender_id;
use crate::history::ChatHistory;
use std::collections::HashSet;
use std::env;

use grammers_client::message::Message;
use grammers_client::Client;
use regex::Regex;
use tokio::signal;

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
        let sender_id = get_sender_id(msg.sender());
        if !self.is_sender_allowed(sender_id) {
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

    async fn poll_commands(&self, client: &Client, last_seen_id: &mut Option<i32>) {
        let mut dialogs = client.dialog_history();
        while let Some(dialog) = dialogs.next().await.transpose() {
            let Ok(dialog) = dialog else { continue };
            let reference = match crate::chat::peer_ref(&dialog.peer).await {
                Ok(reference) => reference,
                Err(error) => {
                    eprintln!(
                        "Не удалось получить ссылку на чат {:?}: {}",
                        dialog.peer.id(),
                        error
                    );
                    continue;
                }
            };
            let mut messages = client.message_history(reference);
            let Ok(Some(msg)) = messages.next().await else {
                continue;
            };
            let id = msg.id();
            if last_seen_id.is_some_and(|last| id <= last) {
                continue;
            }
            if !msg.outgoing() && self.matches(msg.text()).is_some() {
                let (body, failure) = match self.handle_message(client, &msg, None).await {
                    Ok(response) => (response, "Failed to send reply"),
                    Err(e) => (format!("Ошибка: {}", e), "Failed to send error reply"),
                };
                if let Err(e) = Delivery::Reply(&msg, &body).send(client).await {
                    tracing::error!("{}: {}", failure, e);
                }
            }
            *last_seen_id = Some(id);
        }
    }
}

/// Run Linear bot (polling version for grammers 0.8).
pub async fn run_linear_bot(client: Client) -> Result<()> {
    run_until(client, signal::ctrl_c()).await
}

async fn run_until(client: Client, shutdown: impl std::future::Future) -> Result<()> {
    tokio::pin!(shutdown);
    let config = LinearBotConfig::from_env();
    let bot = LinearBot::new(config.clone())?;

    let allowed_str = if config.allowed_sender_ids.is_empty() {
        "все".to_string()
    } else {
        config
            .allowed_sender_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };

    tracing::info!(
        "Linear bot запущен. Команда {}, команда: {}, разрешённые отправители: {}",
        config.command_prefix,
        config.team_key.as_deref().unwrap_or("не задана"),
        allowed_str
    );

    // Polling implementation for grammers 0.8
    let mut last_seen_id: Option<i32> = None;

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("Остановка бота...");
                break;
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(2)) => {
                bot.poll_commands(&client, &mut last_seen_id).await;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{commands::delivery::capture_replies, history::fixture, test_support::isolated};
    use grammers_client::peer::Peer;
    use httpmock::prelude::*;
    use serde_json::json;

    fn build_bot(config: LinearBotConfig) -> LinearBot {
        let client = LinearClient::with_base_url("test-key", "invalid url").unwrap();
        LinearBot::with_client(config, client).unwrap()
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
        if !isolated(&[("LINEAR_COMMAND_PREFIX", None)]) {
            return;
        }

        let config = LinearBotConfig::from_env();
        assert_eq!(config.command_prefix, "!linear");
    }

    #[test]
    fn config_from_env_trims_command_prefix() {
        if !isolated(&[("LINEAR_COMMAND_PREFIX", Some("  !do  "))]) {
            return;
        }

        let config = LinearBotConfig::from_env();
        assert_eq!(config.command_prefix, "!do");
    }

    #[test]
    fn config_from_env_parses_default_priority() {
        if !isolated(&[("LINEAR_DEFAULT_PRIORITY", Some("3"))]) {
            return;
        }

        let config = LinearBotConfig::from_env();
        assert_eq!(config.default_priority, 3);
    }

    #[test]
    fn config_from_env_ignores_invalid_default_priority() {
        if !isolated(&[("LINEAR_DEFAULT_PRIORITY", Some("not-a-number"))]) {
            return;
        }

        let config = LinearBotConfig::from_env();
        assert_eq!(config.default_priority, 1);
    }

    #[test]
    fn config_from_env_parses_allowed_senders() {
        if !isolated(&[("LINEAR_ALLOWED_SENDERS", Some(" 1, 2, x, , 3 "))]) {
            return;
        }

        let config = LinearBotConfig::from_env();
        assert!(config.allowed_sender_ids.contains(&1));
        assert!(config.allowed_sender_ids.contains(&2));
        assert!(config.allowed_sender_ids.contains(&3));
        assert_eq!(config.allowed_sender_ids.len(), 3);
    }

    #[test]
    fn test_oversized_command_prefix_reports_pattern_error() {
        let client = LinearClient::with_base_url("test-key", "invalid url").unwrap();
        let config = LinearBotConfig {
            // A literal this long exceeds the regex compiler's program size limit.
            command_prefix: "!".repeat(512 * 1024),
            ..Default::default()
        };
        assert!(matches!(
            LinearBot::with_client(config, client),
            Err(Error::InvalidArgument(s)) if s.contains("Invalid regex")
        ));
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
        assert_eq!(bot.matches("!linear "), None);
        assert_eq!(bot.matches("prefix !linear hi"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn is_sender_allowed_allows_everyone_when_list_empty() {
        if !isolated(&[
            ("LINEAR_ALLOWED_SENDERS", None),
            ("LINEAR_COMMAND_PREFIX", None),
            ("LINEAR_API_KEY", Some("test")),
            ("LINEAR_API_URL", Some("invalid url")),
        ]) {
            return;
        }
        let bot = build_bot(LinearBotConfig::from_env());
        assert!(bot.is_sender_allowed(1));
        assert!(bot.is_sender_allowed(999));
        let logs = crate::test_support::capture_logs();
        let stop = tokio::time::sleep(std::time::Duration::ZERO);
        run_until(fixture::disconnected_client(), stop)
            .await
            .unwrap();
        assert!(logs.text().contains("разрешённые отправители: все"));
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

    #[tokio::test]
    async fn test_handle_message_rejects_invalid_commands_without_creating_issues() {
        let mut history = fixture::sample().await;
        let client = &history.client;
        let msg = &history.messages[0];
        let mut bot = build_bot(LinearBotConfig::default());
        let err = bot
            .handle_message(client, &history.messages[2], None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidArgument(s) if s.contains("doesn't match")));
        let err = bot.handle_message(client, msg, None).await.unwrap_err();
        assert!(matches!(err, Error::InvalidArgument(s) if s.contains("LINEAR_TEAM_KEY")));

        bot.config.team_key = Some("DEV".into());
        bot.config.allowed_sender_ids.insert(42);
        let err = bot.handle_message(client, msg, None).await.unwrap_err();
        assert!(matches!(err, Error::InvalidArgument(s) if s.contains("not allowed")));
        bot.config.allowed_sender_ids.insert(11);
        history.message_mut(6).message = "!linear | description only".into();
        let err = bot
            .handle_message(&history.client, &history.messages[0], None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidArgument(s) if s.contains("заголовок")));
    }

    async fn poll_twice(
        bot: &LinearBot,
        history: fixture::Conversation,
        fail_on: Option<i32>,
    ) -> Vec<(i32, String)> {
        let client = history.client.clone();
        // A transient error before the dialogs must not suppress or duplicate replies.
        fixture::with_failed_dialogs(
            history,
            capture_replies(fail_on, async {
                let mut last = None;
                for _ in 0..2 {
                    Box::pin(bot.poll_commands(&client, &mut last)).await;
                }
                assert_eq!(last, Some(7));
            }),
        )
        .await
    }

    #[tokio::test]
    async fn test_handle_message_includes_reply_in_issue_and_returns_confirmation() -> Result<()> {
        let history = fixture::sample().await;
        let server = MockServer::start_async().await;
        let team = server.mock(|when, then| {
            when.method(POST)
                .path("/graphql")
                .header("Authorization", "test-key")
                .json_body_includes(r#"{"variables":{"key":"DEV"}}"#);
            then.status(200)
                .json_body(json!({"data":{"team":{"id":"team-1","key":"DEV"}}}));
        });
        let create = server.mock(|when, then| {
            let input = json!({
                "teamId": "team-1", "projectId": "project-1", "priority": 2,
                "title": "Release",
                "description": "Ship the update\n\nИсходное сообщение из Telegram:\nReview please"
            });
            when.method(POST)
                .path("/graphql")
                .json_body_includes(json!({"variables":{"input":input}}).to_string());
            let issue = json!({
                "id": "issue-1", "title": "Release", "identifier": "DEV-7",
                "url": "https://example.test/DEV-7"
            });
            then.status(200).json_body(json!({
                "data":{"issueCreate":{"success":true,"issue":issue}}
            }));
        });
        let config = LinearBotConfig {
            team_key: Some("DEV".into()),
            project_id: Some("project-1".into()),
            default_priority: 2,
            allowed_sender_ids: HashSet::from([11]),
            ..Default::default()
        };
        let client = LinearClient::with_base_url("test-key", server.url("/graphql"))?;
        let bot = LinearBot::with_client(config, client)?;
        let reply = bot
            .handle_message(
                &history.client,
                &history.messages[0],
                Some(history.messages[2].text()),
            )
            .await?;
        assert_eq!(reply, "Создана задача DEV-7 https://example.test/DEV-7");
        let unquoted = server.mock(|when, then| {
            when.method(POST)
                .path("/graphql")
                .json_body_includes(r#"{"variables":{"input":{"description":"Ship the update"}}}"#);
            then.status(200).json_body(json!({"data":{"issueCreate":{
                "success":true, "issue":{"id":"issue-2","identifier":"DEV-8","title":"Release"}
            }}}));
        });
        let replies = poll_twice(&bot, history, None).await;
        assert_eq!(replies, [(6, "Создана задача DEV-8".to_string())]);
        team.assert_calls(1);
        create.assert_calls(1);
        unquoted.assert_calls(1);
        Ok(())
    }

    #[tokio::test]
    async fn test_poll_commands_reports_unauthorized_sender_once_and_ignores_outgoing() {
        let mut history = fixture::sample().await;
        // The channel's latest message is now an outgoing command.
        let raw = history.message_mut(7);
        raw.out = true;
        raw.message = "!linear Our own message".into();
        let client = history.client.clone();
        history.dialogs.insert(0, fixture::uncached_dialog(&client));
        let bot = build_bot(LinearBotConfig {
            allowed_sender_ids: HashSet::from([42]),
            ..Default::default()
        });
        let logs = crate::test_support::capture_logs();
        let replies = poll_twice(&bot, history, Some(6)).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, 6);
        assert!(replies[0].1.starts_with("Ошибка:"));
        assert!(replies[0].1.contains("not allowed"));
        assert!(logs.text().contains("Failed to send error reply"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_bot_stops_cleanly_without_matching_commands() {
        if !isolated(&[
            ("LINEAR_COMMAND_PREFIX", Some("!different")),
            ("LINEAR_API_KEY", Some("test-key")),
            ("LINEAR_API_URL", Some("invalid url")),
            ("LINEAR_ALLOWED_SENDERS", Some("11,22")),
        ]) {
            return;
        }
        let mut history = fixture::sample().await;
        history.messages.retain(|m| m.id() > 3);
        let client = history.client.clone();
        let logs = crate::test_support::capture_logs();
        let stop = tokio::time::sleep(std::time::Duration::from_secs(5));
        fixture::with_history(history, run_until(client, stop))
            .await
            .unwrap();
        let output = logs.text();
        assert!(output.contains("Команда !different"));
        assert!(output.contains("11, 22") || output.contains("22, 11"));
        assert!(output.contains("Остановка бота"));
    }

    #[tokio::test]
    async fn test_bot_requires_api_key_and_defaults_blank_command_prefix() {
        if !isolated(&[
            ("LINEAR_COMMAND_PREFIX", Some("  ")),
            ("LINEAR_API_KEY", None),
        ]) {
            return;
        }
        assert_eq!(LinearBotConfig::from_env().command_prefix, "!linear");
        let err = run_linear_bot(fixture::disconnected_client())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidArgument(s) if s.contains("LINEAR_API_KEY")));
    }

    #[tokio::test]
    async fn test_sender_id_handles_users_groups_channels_and_missing_peers() {
        let history = fixture::sample().await;
        let ids = history
            .dialogs
            .iter()
            .map(|d| get_sender_id(Some(&d.peer)))
            .collect::<Vec<_>>();
        assert_eq!(ids, [11, 22, 33]);
        assert_eq!(get_sender_id(None), 0);
        let group = Peer::from_raw(&history.client, fixture::basic_group().into());
        assert_eq!(get_sender_id(Some(&group)), 22);
        let empty = Peer::from_raw(
            &history.client,
            grammers_tl_types::types::ChatEmpty { id: 22 }.into(),
        );
        assert_eq!(get_sender_id(Some(&empty)), 0);
    }
}
