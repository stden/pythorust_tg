//! AI Auto-responder command
//!
//! Equivalent to Python's autoanswer.py

use super::ingestion;
use crate::error::{Error, Result};
use crate::session::get_client;
use async_openai::{
    config::OpenAIConfig,
    types::chat::{
        ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestSystemMessageContent, ChatCompletionRequestUserMessage,
        ChatCompletionRequestUserMessageContent, CreateChatCompletionRequest,
    },
    Client as OpenAIClient,
};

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
    let openai = crate::integrations::http::openai_sdk(openai_config)?;
    let owner = get_client().await?;
    ingestion::serve(owner, "autoanswer", &|_, _| true, |job, client| {
        let provider = &openai;
        async move {
            let input = ingestion::Incoming::from_job(&job)?;
            let response = job
                .prepare(async {
                    generate_response(provider, model, input.text.trim())
                        .await
                        .map_err(crate::integrations::http::worker_error)
                })
                .await?;
            ingestion::deliver(&client, &job, &input, &response).await
        }
    })
    .await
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

    let response = client.chat().create(request).await.map_err(|e| match &e {
        async_openai::error::OpenAIError::ApiError(response)
            if crate::integrations::http::permanent(response.status_code) =>
        {
            Error::ProviderRejected(e.to_string())
        }
        _ => Error::OpenAiError(e.to_string()),
    })?;

    let content = response
        .choices
        .first()
        .and_then(|c| c.message.content.as_ref())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::OpenAiError("missing completion text".into()))?;

    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WithoutOpenAiKey;
    use crate::test_support::{mock_openai_client, openai_completion_body};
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
    async fn test_generate_response_without_choices_is_a_failure() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200).json_body(openai_completion_body(None));
        });

        assert!(generate_response(&mock_openai_client(&server), "m", "hi")
            .await
            .is_err());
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

        assert!(matches!(result, Err(Error::ProviderRejected(_))));
    }

    #[tokio::test]
    async fn test_run_without_api_key_fails_before_connecting() {
        let _no_key = WithoutOpenAiKey::new();

        let result = run("gpt-4o-mini").await;

        assert!(
            matches!(result, Err(Error::InvalidArgument(ref msg)) if msg.contains("OPENAI_API_KEY"))
        );
    }

    #[tokio::test]
    async fn test_generate_response_transient_server_error_returns_openai_error() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(503).body("upstream busy");
        });

        let result = generate_response(&mock_openai_client(&server), "m", "hi").await;
        assert!(matches!(result, Err(Error::OpenAiError(_))));
    }
}
