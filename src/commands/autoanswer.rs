//! AI Auto-responder command
//!
//! Equivalent to Python's autoanswer.py

use super::delivery::Delivery;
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
    run_until(&client, &openai_client, model, signal::ctrl_c()).await
}

async fn run_until(
    client: &grammers_client::Client,
    openai_client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    shutdown: impl std::future::Future,
) -> Result<()> {
    tokio::pin!(shutdown);
    println!("Бот запущен. Ожидаю сообщения...");
    println!("Нажмите Ctrl+C для остановки.");

    // Note: grammers 0.8 removed next_update() - need to use handle.step() pattern
    // For now, this is a placeholder implementation using polling
    // Real implementation would use client.handle.step() with proper update handling

    // Simple polling implementation - poll recent messages periodically
    let mut last_seen_id: Option<i32> = None;

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                println!("\nОстанавливаю бота...");
                break;
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(2)) => {
                poll_reply(client, openai_client, model, &mut last_seen_id).await;
            }
        }
    }

    Ok(())
}

// Handle at most one incoming text per polling cycle.
async fn poll_reply(
    client: &grammers_client::Client,
    openai_client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    last_seen_id: &mut Option<i32>,
) {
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
        if last_seen_id.is_some_and(|last| msg.id() <= last) {
            continue;
        }
        *last_seen_id = Some(msg.id());
        let text = msg.text().trim();
        if msg.outgoing() || text.is_empty() {
            continue;
        }
        println!("Получено сообщение: {}", text);
        match generate_response(openai_client, model, text).await {
            Ok(response) => {
                if let Err(e) = Delivery::Reply(&msg, &response).send(client).await {
                    eprintln!("Ошибка при отправке ответа: {}", e);
                }
            }
            Err(e) => eprintln!("Ошибка при генерации ответа: {}", e),
        }
        break;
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
    use crate::{commands::delivery::capture_replies, history::fixture, test_support::isolated};
    use httpmock::prelude::*;
    use serde_json::json;

    fn openai(server: &MockServer) -> OpenAIClient<OpenAIConfig> {
        OpenAIClient::with_config(
            OpenAIConfig::new()
                .with_api_base(server.base_url())
                .with_api_key("test-key")
                .with_org_id("")
                .with_project_id(""),
        )
    }

    #[tokio::test]
    async fn test_run_requires_api_key() {
        if isolated(&[("OPENAI_API_KEY", None)]) {
            assert!(
                matches!(run("test").await, Err(Error::InvalidArgument(s)) if s.contains("OPENAI_API_KEY"))
            );
        }
    }

    #[tokio::test]
    async fn test_run_requires_telegram_session() {
        if isolated(&[
            ("OPENAI_API_KEY", Some("test")),
            ("TELEGRAM_LOCK_FILE", None),
        ]) {
            assert!(matches!(run("test").await, Err(Error::SessionNotFound(_))));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_cancelling_the_bot_releases_the_session_lock() -> Result<()> {
        if let Some(output) = crate::test_support::isolated_output(&[
            ("OPENAI_API_KEY", Some("test")),
            ("OPENAI_BASE_URL", Some("http://127.0.0.1:0")),
        ]) {
            assert!(String::from_utf8_lossy(&output.stdout).contains("Бот запущен"));
            return Ok(());
        }
        drop(crate::session::create_session().await?);
        let mut history = fixture::sample().await;
        history.dialogs.clear();
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fixture::with_history(history, run("test")),
        )
        .await;
        assert!(cancelled.is_err());
        let _lock = SessionLock::acquire()?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn test_polling_stops_cleanly_without_requesting_answers_to_own_messages() -> Result<()> {
        let server = MockServer::start();
        let requests = server.mock(|when, then| {
            when.method(POST);
            then.status(400);
        });
        let mut history = fixture::sample().await;
        history.messages.retain(|msg| msg.outgoing());
        let client = history.client.clone();
        let ai = openai(&server);
        let stop = tokio::time::sleep(std::time::Duration::from_secs(5));
        fixture::with_history(history, run_until(&client, &ai, "test", stop)).await?;
        requests.assert_calls(0);
        Ok(())
    }

    #[tokio::test]
    async fn test_poll_reply_trims_answer_and_skips_messages_already_seen() {
        let mut history = fixture::sample().await;
        let client = history.client.clone();
        history.dialogs.insert(0, fixture::uncached_dialog(&client));
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .header("Authorization", "Bearer test-key")
                .json_body_includes(
                    json!({
                        "model": "test",
                        "messages": [
                            {"role": "system", "content": SYSTEM_INSTRUCTIONS},
                            {"role": "user", "content": history.messages[0].text()}
                        ]
                    })
                    .to_string(),
                );
            then.status(200).json_body(json!({
                "id": "test-1", "model": "test", "created": 1, "object": "chat.completion",
                "choices": [{"index": 0, "message": {"role":"assistant", "content":"  Answer  "}}]
            }));
        });
        let empty = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("Release notes");
            then.status(200).json_body(json!({
                "id": "test-2", "model": "test", "created": 2, "object": "chat.completion",
                "choices": []
            }));
        });
        let ai = openai(&server);
        // A failed reply to message 6 must not block processing of message 7.
        let replies = fixture::with_history(
            history,
            capture_replies(Some(6), async {
                let mut last = None;
                poll_reply(&client, &ai, "test", &mut last).await;
                assert_eq!(last, Some(6));
                poll_reply(&client, &ai, "test", &mut last).await;
                assert_eq!(last, Some(7));
                poll_reply(&client, &ai, "test", &mut last).await;
            }),
        )
        .await;
        assert_eq!(
            replies,
            [
                (6, "Answer".to_string()),
                (7, "Не удалось сгенерировать ответ.".to_string())
            ]
        );
        completion.assert_calls(1);
        empty.assert_calls(1);
    }

    #[tokio::test]
    async fn test_poll_reply_skips_outgoing_and_media_only_messages_and_handles_api_errors() {
        let mut history = fixture::sample().await;
        history.dialogs.swap(0, 1);
        history.messages.retain(|m| matches!(m.id(), 2 | 5 | 7));
        let client = history.client.clone();
        let server = MockServer::start_async().await;
        let rejected = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("Release notes");
            then.status(400).json_body(
                json!({"error":{"message":"bad request","type":"invalid_request_error"}}),
            );
        });
        let ai = openai(&server);
        let replies = fixture::with_history(
            history,
            capture_replies(None, async {
                let mut last = None;
                poll_reply(&client, &ai, "test", &mut last).await;
                assert_eq!(last, Some(7));
                poll_reply(&client, &ai, "test", &mut last).await;
            }),
        )
        .await;
        assert!(replies.is_empty());
        rejected.assert_calls(1);
    }

    #[test]
    fn build_chat_completion_request_includes_system_and_user_messages() {
        let request = build_chat_completion_request("gpt-4o-mini", "Hello");

        assert_eq!(request.model, "gpt-4o-mini");
        assert_eq!(request.temperature, Some(0.7));
        assert_eq!(
            serde_json::to_value(request.messages).unwrap(),
            json!([
                {"role":"system", "content":SYSTEM_INSTRUCTIONS},
                {"role":"user", "content":"Hello"}
            ])
        );
    }
}
