//! AI Auto-responder command
//!
//! Equivalent to Python's autoanswer.py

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
use grammers_client::message::Message;
use tokio::signal;

const SYSTEM_INSTRUCTIONS: &str = r#"Ты - полезный ассистент, который отвечает на вопросы в Telegram-чате.
Старайся давать подробные, ясные и понятные ответы.
Отвечай нейтральным тоном, при необходимости давай примеры кода и избегай ненормативной лексики.
Если пользователь задаёт технический вопрос, постарайся дать максимально понятный и точный ответ.
Если пользователь не указал иное, отвечай на русском языке."#;

pub async fn run(model: &str) -> Result<()> {
    // Get OpenAI API key from environment
    let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| {
        Error::InvalidArgument("OPENAI_API_KEY environment variable not set".to_string())
    })?;

    let openai_config = OpenAIConfig::new().with_api_key(api_key);
    let openai_client = OpenAIClient::with_config(openai_config);

    // Acquire session lock
    let _lock = SessionLock::acquire()?;

    // Connect to Telegram
    let client = get_client().await?;

    println!("Бот запущен. Ожидаю сообщения...");
    println!("Нажмите Ctrl+C для остановки.");

    // Note: grammers 0.8 removed next_update() - need to use handle.step() pattern
    // For now, this is a placeholder implementation using polling
    // Real implementation would use client.handle.step() with proper update handling

    // Simple polling implementation - poll recent messages periodically
    let mut last_seen_id: Option<i32> = None;

    loop {
        tokio::select! {
            _ = signal::ctrl_c() => {
                println!("\nОстанавливаю бота...");
                break;
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(2)) => {
                // Poll for new messages in all dialogs
                // This is a simplified approach - real implementation would use update streaming
                poll_dialogs(&client, &openai_client, model, &mut last_seen_id).await;
            }
        }
    }

    Ok(())
}

/// Answer the newest new message of the dialogs, at most one per round.
async fn poll_dialogs(
    client: &grammers_client::Client,
    openai_client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    last_seen_id: &mut Option<i32>,
) {
    let mut dialogs = client.iter_dialogs();

    // A failed dialog request ends the round: the iterator would repeat it forever.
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

        let msg = match messages.next().await {
            Ok(Some(msg)) => msg,
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(
                    "Не удалось получить сообщения чата {:?}: {}",
                    chat.id(),
                    error
                );
                continue;
            }
        };
        let Some(user_message) = message_to_answer(&msg, last_seen_id) else {
            continue;
        };

        println!("Получено сообщение: {}", user_message);
        reply_with_ai(openai_client, model, &msg, &user_message).await;
        break; // Process one message per cycle
    }
}

/// Text to answer, or `None` for messages already seen, outgoing or empty.
///
/// Every message newer than `last_seen_id` becomes the last one seen.
fn message_to_answer(msg: &Message, last_seen_id: &mut Option<i32>) -> Option<String> {
    let msg_id = msg.id();
    if last_seen_id.is_some_and(|last_id| msg_id <= last_id) {
        return None;
    }
    *last_seen_id = Some(msg_id);

    if msg.outgoing() {
        return None;
    }
    let user_message = msg.text().trim().to_string();
    (!user_message.is_empty()).then_some(user_message)
}

/// Generate an AI answer and send it as a reply; failures are printed, not returned.
async fn reply_with_ai(
    client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    msg: &Message,
    user_message: &str,
) {
    match generate_response(client, model, user_message).await {
        Ok(response) => {
            if let Err(e) = msg.reply(response).await {
                eprintln!("Ошибка при отправке ответа: {}", e);
            }
        }
        Err(e) => {
            eprintln!("Ошибка при генерации ответа: {}", e);
        }
    }
}

fn build_chat_completion_request(model: &str, user_message: &str) -> CreateChatCompletionRequest {
    CreateChatCompletionRequest {
        model: model.to_string(),
        messages: vec![
            ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                content: ChatCompletionRequestSystemMessageContent::Text(
                    SYSTEM_INSTRUCTIONS.to_string(),
                ),
                name: None,
            }),
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: ChatCompletionRequestUserMessageContent::Text(user_message.to_string()),
                name: None,
            }),
        ],
        temperature: Some(0.7),
        ..Default::default()
    }
}

async fn generate_response(
    client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    user_message: &str,
) -> Result<String> {
    let request = build_chat_completion_request(model, user_message);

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
        .unwrap_or_else(|| "Не удалось сгенерировать ответ.".to_string());

    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WithoutOpenAiKey;
    use crate::test_support::{
        incoming_text, message_from_raw, mock_openai_client, offline_telegram_client,
        openai_completion_body, run_with_deadline, tl_message, unreachable_url,
    };

    #[test]
    fn test_poll_dialogs_stops_on_telegram_error() {
        let result = run_with_deadline(std::time::Duration::from_secs(10), async {
            let openai =
                OpenAIClient::with_config(OpenAIConfig::new().with_api_base(unreachable_url()));
            let mut last_seen_id = None;
            poll_dialogs(
                &offline_telegram_client(),
                &openai,
                "gpt-test",
                &mut last_seen_id,
            )
            .await;
            last_seen_id
        });

        assert_eq!(result, Some(None), "polling must give up on errors");
    }
    use grammers_tl_types as tl;
    use httpmock::prelude::*;

    #[test]
    fn build_chat_completion_request_includes_system_and_user_messages() {
        let request = build_chat_completion_request("gpt-4o-mini", "Hello");

        assert_eq!(request.model, "gpt-4o-mini");
        assert_eq!(request.temperature, Some(0.7));
        assert_eq!(request.messages.len(), 2);

        assert!(matches!(
            &request.messages[0],
            ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                content: ChatCompletionRequestSystemMessageContent::Text(text),
                ..
            }) if text == SYSTEM_INSTRUCTIONS
        ));
        assert!(matches!(
            &request.messages[1],
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: ChatCompletionRequestUserMessageContent::Text(text),
                ..
            }) if text == "Hello"
        ));
    }

    #[test]
    fn test_message_to_answer_returns_new_incoming_text() {
        let client = offline_telegram_client();
        let mut last_seen = Some(4);

        let text = message_to_answer(&incoming_text(&client, 5, "  How?  ", 0), &mut last_seen);

        assert_eq!(text.as_deref(), Some("How?"));
        assert_eq!(last_seen, Some(5));
    }

    #[test]
    fn test_message_to_answer_ignores_already_seen_messages() {
        let client = offline_telegram_client();
        let mut last_seen = Some(5);

        assert!(
            message_to_answer(&incoming_text(&client, 5, "again", 0), &mut last_seen).is_none()
        );
        assert!(
            message_to_answer(&incoming_text(&client, 3, "older", 0), &mut last_seen).is_none()
        );
        assert_eq!(last_seen, Some(5));
    }

    #[test]
    fn test_message_to_answer_marks_outgoing_and_empty_as_seen() {
        let client = offline_telegram_client();
        let outgoing = message_from_raw(
            &client,
            tl::types::Message {
                id: 7,
                message: "my own".to_string(),
                ..tl_message(0)
            },
        );
        let mut last_seen = None;

        assert!(message_to_answer(&outgoing, &mut last_seen).is_none());
        assert_eq!(last_seen, Some(7));
        assert!(message_to_answer(&incoming_text(&client, 8, "   ", 0), &mut last_seen).is_none());
        assert_eq!(last_seen, Some(8));
    }

    #[tokio::test]
    async fn test_generate_response_trims_first_choice() {
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"model\":\"answer-model\"")
                .body_includes("What is Rust?");
            then.status(200)
                .json_body(openai_completion_body(Some("  A language.  ")));
        });

        let reply = generate_response(
            &mock_openai_client(&server),
            "answer-model",
            "What is Rust?",
        )
        .await
        .expect("reply");

        completion.assert_calls(1);
        assert_eq!(reply, "A language.");
    }

    #[tokio::test]
    async fn test_generate_response_without_choices_uses_placeholder() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200).json_body(openai_completion_body(None));
        });

        let reply = generate_response(&mock_openai_client(&server), "m", "hi")
            .await
            .expect("placeholder");

        assert_eq!(reply, "Не удалось сгенерировать ответ.");
    }

    #[tokio::test]
    async fn test_generate_response_api_error_is_reported() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(400).json_body(serde_json::json!({
                "error": {"message": "bad request", "type": "invalid_request_error"}
            }));
        });

        let result = generate_response(&mock_openai_client(&server), "m", "hi").await;

        assert!(matches!(result, Err(Error::OpenAiError(_))));
    }

    #[tokio::test]
    async fn test_reply_with_ai_asks_openai_even_when_reply_cannot_be_sent() {
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("Ping?");
            then.status(200)
                .json_body(openai_completion_body(Some("Pong")));
        });
        let client = offline_telegram_client();

        reply_with_ai(
            &mock_openai_client(&server),
            "m",
            &incoming_text(&client, 1, "Ping?", 0),
            "Ping?",
        )
        .await;

        completion.assert_calls(1);
    }

    #[tokio::test]
    async fn test_reply_with_ai_survives_openai_failure() {
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(400).json_body(serde_json::json!({
                "error": {"message": "bad request", "type": "invalid_request_error"}
            }));
        });
        let client = offline_telegram_client();

        reply_with_ai(
            &mock_openai_client(&server),
            "m",
            &incoming_text(&client, 1, "Ping?", 0),
            "Ping?",
        )
        .await;

        completion.assert_calls(1);
    }

    #[tokio::test]
    async fn test_run_without_api_key_fails_before_connecting() {
        let _no_key = WithoutOpenAiKey::new();

        let result = run("gpt-4o-mini").await;

        assert!(
            matches!(result, Err(Error::InvalidArgument(ref msg)) if msg.contains("OPENAI_API_KEY"))
        );
    }
}
