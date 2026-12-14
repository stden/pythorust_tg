//! Chat digest/summary generator
//!
//! Generates AI-powered summaries of chat discussions for stories/reports

use crate::error::{Error, Result};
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
use grammers_client::message::Message;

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
    let mut iter = client.iter_messages(crate::chat::peer_ref(&chat).await?);

    while let Some(msg_result) = iter.next().await.transpose() {
        if messages.len() >= config.max_messages {
            break;
        }

        if let Ok(msg) = msg_result {
            let msg_time: DateTime<Utc> = crate::chat::message_date(&msg);
            if msg_time < cutoff {
                break;
            }

            messages.extend(digest_entry(&msg, msg_time));
        }
    }

    summarize(&openai_client, &config, messages).await
}

/// Digest input for a message; `None` when it has no text.
fn digest_entry(msg: &Message, timestamp: DateTime<Utc>) -> Option<MessageData> {
    let text = msg.text().trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(MessageData {
        sender: crate::chat::sender_label(msg.sender()),
        text,
        timestamp,
        reactions: crate::reactions::count_reactions(msg),
    })
}

/// Digest of messages collected newest first, followed by a statistics line.
async fn summarize(
    client: &OpenAIClient<OpenAIConfig>,
    config: &DigestConfig,
    mut messages: Vec<MessageData>,
) -> Result<String> {
    if messages.is_empty() {
        return Ok("📭 Нет сообщений за указанный период".to_string());
    }

    // Reverse to chronological order
    messages.reverse();

    // Prepare chat content for AI
    let chat_content = prepare_chat_content(&messages);

    // Generate digest with AI
    let digest = generate_digest(client, &config.model, &chat_content, config.hours).await?;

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
    use crate::test_support::WithoutOpenAiKey;
    use crate::test_support::{
        incoming_text, mock_openai_client, offline_telegram_client, openai_completion_body,
    };
    use chrono::TimeZone;
    use httpmock::prelude::*;

    fn message(sender: &str, text: &str, hour: u32) -> MessageData {
        MessageData {
            sender: sender.to_string(),
            text: text.to_string(),
            timestamp: Utc
                .with_ymd_and_hms(2024, 3, 5, hour, 0, 0)
                .single()
                .expect("valid date"),
            reactions: 0,
        }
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

    #[test]
    fn test_digest_config_default_values() {
        let config = DigestConfig::default();

        assert_eq!(config.hours, 24);
        assert_eq!(config.max_messages, 500);
        assert_eq!(config.model, "gpt-4o-mini");
        assert!(matches!(config.format, DigestFormat::Markdown));
    }

    #[test]
    fn test_prepare_chat_content_truncates_long_text_by_chars() {
        let long = "й".repeat(600);
        let content = prepare_chat_content(&[message("@ann", &long, 9)]);

        assert_eq!(content, format!("09:00 @ann: {}\n", "й".repeat(500)));
    }

    #[test]
    fn test_digest_entry_skips_blank_text() {
        let client = offline_telegram_client();
        let timestamp = Utc::now();

        assert!(digest_entry(&incoming_text(&client, 1, " \n ", 0), timestamp).is_none());

        let entry = digest_entry(&incoming_text(&client, 2, " Hi all ", 0), timestamp)
            .expect("text message");
        assert_eq!(entry.sender, "Unknown");
        assert_eq!(entry.text, "Hi all");
        assert_eq!(entry.timestamp, timestamp);
        assert_eq!(entry.reactions, 0);
    }

    #[tokio::test]
    async fn test_summarize_without_messages_skips_ai() {
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.any_request();
            then.status(500);
        });

        let digest = summarize(
            &mock_openai_client(&server),
            &DigestConfig::default(),
            Vec::new(),
        )
        .await
        .expect("empty digest");

        assert_eq!(digest, "📭 Нет сообщений за указанный период");
        completion.assert_calls(0);
    }

    #[tokio::test]
    async fn test_summarize_sends_chronological_chat_and_appends_stats() {
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"model\":\"digest-model\"")
                .body_includes("за последние 6 часов")
                .body_includes("09:00 @ann: first\\n10:00 @bob: second\\n11:00 @ann: third");
            then.status(200)
                .json_body(openai_completion_body(Some("  ## Digest  ")));
        });
        let config = DigestConfig {
            hours: 6,
            model: "digest-model".to_string(),
            ..Default::default()
        };
        // Collected newest first, as Telegram returns them.
        let messages = vec![
            message("@ann", "third", 11),
            message("@bob", "second", 10),
            message("@ann", "first", 9),
        ];

        let digest = summarize(&mock_openai_client(&server), &config, messages)
            .await
            .expect("digest");

        completion.assert_calls(1);
        assert_eq!(
            digest,
            "## Digest\n\n---\n*Проанализировано 3 сообщений от 2 участников*"
        );
    }

    #[tokio::test]
    async fn test_generate_digest_without_choices_uses_placeholder() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200).json_body(openai_completion_body(None));
        });

        let digest = generate_digest(&mock_openai_client(&server), "m", "chat", 24)
            .await
            .expect("placeholder digest");

        assert_eq!(digest, "Не удалось сгенерировать дайджест");
    }

    #[tokio::test]
    async fn test_generate_digest_api_error_is_reported() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(400).json_body(serde_json::json!({
                "error": {"message": "bad request", "type": "invalid_request_error"}
            }));
        });

        let result = generate_digest(&mock_openai_client(&server), "m", "chat", 24).await;

        assert!(matches!(result, Err(Error::OpenAiError(_))));
    }

    #[tokio::test]
    async fn test_run_without_api_key_fails_before_connecting() {
        let _no_key = WithoutOpenAiKey::new();

        let result = run("any", DigestConfig::default()).await;

        assert!(
            matches!(result, Err(Error::InvalidArgument(ref msg)) if msg == "OPENAI_API_KEY not set")
        );
    }
}
