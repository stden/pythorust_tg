//! Chat digest/summary generator
//!
//! Generates AI-powered summaries of chat discussions for stories/reports

use crate::error::{Error, Result};
use crate::history::ChatHistory;
use crate::session::{get_client, SessionLock};
use async_openai::{
    config::OpenAIConfig,
    types::chat::{
        ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestSystemMessageContent, ChatCompletionRequestUserMessage,
        ChatCompletionRequestUserMessageContent, CreateChatCompletionRequest,
    },
    Client as OpenAIClient,
};
use chrono::{DateTime, Duration, Utc};

const DIGEST_SYSTEM_PROMPT: &str = r#"Ты — эксперт по анализу чатов. Твоя задача — создать краткий дайджест обсуждений.

Формат вывода:
## 📊 Дайджест чата за [период]

### 🔥 Главные темы
- Тема 1: краткое описание
- Тема 2: краткое описание

### 💡 Ключевые идеи и инсайты
- Инсайт 1
- Инсайт 2

### 🔗 Полезные ссылки
- [описание](ссылка)

### 👥 Активные участники
- @username1 - вклад
- @username2 - вклад

### 📈 Статистика
- Всего сообщений: N
- Активных участников: N
- Самая обсуждаемая тема: X

Пиши кратко, по делу, с эмодзи. Максимум 500 слов."#;

/// Digest configuration
pub struct DigestConfig {
    /// Time period for digest (hours)
    pub hours: i64,
    /// Maximum messages to analyze
    pub max_messages: usize,
    /// OpenAI model to use
    pub model: String,
    /// Output format (markdown, text, html)
    pub format: DigestFormat,
}

impl Default for DigestConfig {
    fn default() -> Self {
        Self {
            hours: 24,
            max_messages: 500,
            model: "gpt-4o-mini".to_string(),
            format: DigestFormat::Markdown,
        }
    }
}

#[derive(Clone, Copy)]
pub enum DigestFormat {
    Markdown,
    Text,
    Html,
}

/// Message data for digest
struct MessageData {
    sender: String,
    text: String,
    timestamp: DateTime<Utc>,
    reactions: i32,
}

/// Generate chat digest
pub async fn run(chat_name: &str, config: DigestConfig) -> Result<String> {
    // Get OpenAI API key
    let api_key = std::env::var("OPENAI_API_KEY")
        .map_err(|_| Error::InvalidArgument("OPENAI_API_KEY not set".to_string()))?;

    let openai_config = OpenAIConfig::new().with_api_key(api_key);
    let openai_client = OpenAIClient::with_config(openai_config);

    // Acquire session lock
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    println!(
        "📊 Генерирую дайджест чата '{}' за {} часов...",
        chat_name, config.hours
    );

    // Find chat
    let chat = crate::chat::find_chat(&client, chat_name).await?;

    // Calculate time cutoff
    let cutoff = Utc::now() - Duration::hours(config.hours);

    // Collect messages
    let mut messages: Vec<MessageData> = Vec::new();
    let mut iter = client.message_history(crate::chat::peer_ref(&chat).await?);

    while let Some(msg_result) = iter.next().await.transpose() {
        if messages.len() >= config.max_messages {
            break;
        }

        if let Ok(msg) = msg_result {
            let msg_time: DateTime<Utc> = msg.date();
            if msg_time < cutoff {
                break;
            }

            let text = msg.text().trim().to_string();
            if text.is_empty() {
                continue;
            }

            let sender = if let Some(sender) = msg.sender() {
                match sender {
                    grammers_client::peer::Peer::User(u) => u
                        .username()
                        .map(|s| format!("@{}", s))
                        .unwrap_or_else(|| u.full_name()),

                    grammers_client::peer::Peer::Channel(c) => c.title().to_string(),
                    grammers_client::peer::Peer::Group(g) => {
                        g.title().unwrap_or("Group").to_string()
                    }
                }
            } else {
                "Unknown".to_string()
            };

            let reactions = crate::reactions::count_reactions(&msg);

            messages.push(MessageData {
                sender,
                text,
                timestamp: msg_time,
                reactions,
            });
        }
    }

    if messages.is_empty() {
        return Ok("📭 Нет сообщений за указанный период".to_string());
    }

    // Reverse to chronological order
    messages.reverse();

    // Prepare chat content for AI
    let chat_content = prepare_chat_content(&messages);

    // Generate digest with AI
    let digest =
        generate_digest(&openai_client, &config.model, &chat_content, config.hours).await?;

    // Add statistics
    let stats = format!(
        "\n\n---\n*Проанализировано {} сообщений от {} участников*",
        messages.len(),
        count_unique_senders(&messages)
    );

    Ok(format!("{}{}", digest, stats))
}

fn prepare_chat_content(messages: &[MessageData]) -> String {
    let mut content = String::new();

    for msg in messages {
        let reactions_str = if msg.reactions > 0 {
            format!(" [{}❤]", msg.reactions)
        } else {
            String::new()
        };

        content.push_str(&format!(
            "{} {}: {}{}\n",
            msg.timestamp.format("%H:%M"),
            msg.sender,
            msg.text.chars().take(500).collect::<String>(),
            reactions_str
        ));
    }

    content
}

fn count_unique_senders(messages: &[MessageData]) -> usize {
    let senders: std::collections::HashSet<_> = messages.iter().map(|m| &m.sender).collect();
    senders.len()
}

async fn generate_digest(
    client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    chat_content: &str,
    hours: i64,
) -> Result<String> {
    let user_prompt = format!(
        "Проанализируй этот чат за последние {} часов и создай дайджест:\n\n{}",
        hours, chat_content
    );

    let request = CreateChatCompletionRequest {
        model: model.to_string(),
        messages: vec![
            ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                content: ChatCompletionRequestSystemMessageContent::Text(
                    DIGEST_SYSTEM_PROMPT.to_string(),
                ),
                name: None,
            }),
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: ChatCompletionRequestUserMessageContent::Text(user_prompt),
                name: None,
            }),
        ],
        temperature: Some(0.7),
        max_completion_tokens: Some(1500),
        ..Default::default()
    };

    let response = client
        .chat()
        .create(request)
        .await
        .map_err(|e| Error::OpenAiError(e.to_string()))?;

    let content = response
        .choices
        .first()
        .and_then(|c| c.message.content.as_ref())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "Не удалось сгенерировать дайджест".to_string());

    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::fixture::{sample, sample_with_user, with_failed_history, with_history};
    use crate::test_support::isolated;
    use httpmock::prelude::*;
    use serde_json::json;

    #[tokio::test]
    async fn test_digest_requires_key_before_session_access() {
        if isolated(&[("OPENAI_API_KEY", None)]) {
            let result = run("22", DigestConfig::default()).await;
            assert!(
                matches!(result, Err(Error::InvalidArgument(msg)) if msg.contains("OPENAI_API_KEY"))
            );
        }
    }

    #[tokio::test]
    async fn test_digest_orders_recent_text_and_counts_distinct_senders() -> Result<()> {
        let server = MockServer::start_async().await;
        let team = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_matches("Team: Отлично, спасибо!.*Ada: Работа с Rust")
                .json_body_includes(r#"{"model":"gpt-4o-mini","max_completion_tokens":1500}"#);
            then.status(200).json_body(json!({
                "id":"digest", "object":"chat.completion", "created":1, "model":"gpt-4o-mini",
                "choices":[{"index":0, "message":{"role":"assistant","content":"  Summary  "}}]
            }));
        });
        let limited = server.mock(|when, then| {
            when.method(POST).path("/chat/completions")
                .body_matches("Unknown: On it.*@ada: !linear Release").body_excludes("Review please");
            then.status(200).json_body(json!({
                "id":"empty", "object":"chat.completion", "created":1, "model":"gpt-4o-mini", "choices":[]
            }));
        });
        let rejected = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("News: Release notes");
            then.status(400).json_body(
                json!({"error":{"message":"invalid model","type":"invalid_request_error"}}),
            );
        });
        if !isolated(&[
            ("OPENAI_API_KEY", Some("test-key")),
            ("OPENAI_BASE_URL", Some(&server.base_url())),
            ("TELEGRAM_LOCK_FILE", Some("digest.lock")),
        ]) {
            team.assert_calls(1);
            limited.assert_calls(1);
            rejected.assert_calls(1);
            return Ok(());
        }
        drop(crate::session::create_session().await?);
        std::fs::write("config.yml", "chats:\n  team: {type: group, id: 22}\n")?;
        let mut data = sample_with_user(None, false).await;
        // A post sent on behalf of the group has the group as its sender.
        let post = data.message_mut(1);
        post.from_id = Some(post.peer_id.clone());
        with_history(data, async {
            let digest = run("team", DigestConfig::default()).await?;
            assert_eq!(
                digest,
                "Summary\n\n---\n*Проанализировано 2 сообщений от 2 участников*"
            );
            let limited = DigestConfig {
                max_messages: 2,
                ..DigestConfig::default()
            };
            let digest = with_failed_history(sample().await, run("@ada", limited)).await?;
            assert!(digest.starts_with("Не удалось сгенерировать дайджест"));
            let expired = DigestConfig {
                hours: 0,
                ..DigestConfig::default()
            };
            assert!(run("team", expired).await?.contains("Нет сообщений"));
            assert!(matches!(
                run("33", DigestConfig::default()).await,
                Err(Error::OpenAiError(_))
            ));
            Ok(())
        })
        .await
    }

    #[test]
    fn test_count_unique_senders() {
        let messages = vec![
            MessageData {
                sender: "@user1".to_string(),
                text: "Hello".to_string(),
                timestamp: Utc::now(),
                reactions: 0,
            },
            MessageData {
                sender: "@user2".to_string(),
                text: "Hi".to_string(),
                timestamp: Utc::now(),
                reactions: 0,
            },
            MessageData {
                sender: "@user1".to_string(),
                text: "Bye".to_string(),
                timestamp: Utc::now(),
                reactions: 0,
            },
        ];

        assert_eq!(count_unique_senders(&messages), 2);
    }

    #[test]
    fn test_prepare_chat_content() {
        let messages = vec![MessageData {
            sender: "@test".to_string(),
            text: "Test message".to_string(),
            timestamp: Utc::now(),
            reactions: 5,
        }];

        let content = prepare_chat_content(&messages);
        assert!(content.contains("@test"));
        assert!(content.contains("Test message"));
        assert!(content.contains("[5❤]"));
    }
}
