//! Ollama Client for local LLM inference.

use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

const OLLAMA_URL: &str = "http://localhost:11434";

/// Ollama client for local LLM.
#[derive(Debug, Clone)]
pub struct OllamaClient {
    http: Client,
    base_url: String,
}

impl Default for OllamaClient {
    fn default() -> Self {
        Self::new()
    }
}

impl OllamaClient {
    /// Create new client with default URL.
    pub fn new() -> Self {
        Self::with_url(OLLAMA_URL)
    }

    /// Create client with custom URL.
    pub fn with_url(base_url: &str) -> Self {
        let http = super::http::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .expect("Failed to create HTTP client");

        Self {
            http,
            base_url: base_url.to_string(),
        }
    }

    /// Check if Ollama server is running.
    pub async fn is_running(&self) -> bool {
        self.http
            .get(format!("{}/api/tags", self.base_url))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// List available models.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let response = super::http::OLLAMA
            .request(self.http.get(format!("{}/api/tags", self.base_url)))
            .await?;

        let tags: TagsResponse = response
            .json()
            .await
            .map_err(|e| Error::ProviderError(format!("Invalid response: {}", e)))?;

        Ok(tags.models.into_iter().map(|m| m.name).collect())
    }

    /// Generate text.
    pub async fn generate(
        &self,
        prompt: &str,
        model: &str,
        system: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<String> {
        let request = GenerateRequest {
            model: model.to_string(),
            prompt: prompt.to_string(),
            system: system.map(|s| s.to_string()),
            stream: false,
            options: GenerateOptions {
                temperature,
                num_predict: max_tokens,
            },
        };

        let response = super::http::OLLAMA
            .request(
                self.http
                    .post(format!("{}/api/generate", self.base_url))
                    .json(&request),
            )
            .await?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::ProviderError(format!(
                "Ollama error {}: {}",
                status, text
            )));
        }

        let result: GenerateResponse = response
            .json()
            .await
            .map_err(|e| Error::ProviderError(format!("Invalid response: {}", e)))?;

        Ok(result.response)
    }

    /// Chat with model.
    pub async fn chat(
        &self,
        messages: Vec<ChatMessage>,
        model: &str,
        temperature: f32,
    ) -> Result<String> {
        let request = ChatRequest {
            model: model.to_string(),
            messages,
            stream: false,
            options: ChatOptions { temperature },
        };

        let response = super::http::OLLAMA
            .request(
                self.http
                    .post(format!("{}/api/chat", self.base_url))
                    .json(&request),
            )
            .await?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::ProviderError(format!(
                "Ollama error {}: {}",
                status, text
            )));
        }

        let result: ChatResponse = response
            .json()
            .await
            .map_err(|e| Error::ProviderError(format!("Invalid response: {}", e)))?;

        Ok(result.message.content)
    }

    /// Sales agent response.
    pub async fn sales_agent_response(
        &self,
        user_message: &str,
        context: &str,
        model: &str,
    ) -> Result<String> {
        let mut system_prompt = r#"Ты — профессиональный продавец-консультант.
Твоя задача — помочь клиенту и убедить его в ценности продукта.
Будь вежливым, но настойчивым. Отвечай кратко (1-3 предложения).
Используй техники продаж: SPIN, AIDA.
Если клиент возражает — обрабатывай возражения.
Если клиент согласен — закрывай сделку."#
            .to_string();

        if !context.is_empty() {
            system_prompt.push_str(&format!("\n\nКонтекст: {}", context));
        }

        self.generate(user_message, model, Some(&system_prompt), 0.8, 500)
            .await
    }

    /// Pull (download) a model.
    pub async fn pull_model(&self, model: &str) -> Result<bool> {
        tracing::info!("Downloading {}...", model);

        let request = PullRequest {
            name: model.to_string(),
        };

        let response = self
            .http
            .post(format!("{}/api/pull", self.base_url))
            .json(&request)
            .timeout(Duration::from_secs(3600))
            .send()
            .await
            .map_err(|e| Error::ConnectionError(format!("Ollama pull failed: {}", e)))?;

        Ok(response.status().is_success())
    }
}

/// Chat message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
struct TagsResponse {
    models: Vec<ModelInfo>,
}

#[derive(Debug, Deserialize)]
struct ModelInfo {
    name: String,
}

#[derive(Debug, Serialize)]
struct GenerateRequest {
    model: String,
    prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    stream: bool,
    options: GenerateOptions,
}

#[derive(Debug, Serialize)]
struct GenerateOptions {
    temperature: f32,
    num_predict: u32,
}

#[derive(Debug, Deserialize)]
struct GenerateResponse {
    response: String,
}

#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
    options: ChatOptions,
}

#[derive(Debug, Serialize)]
struct ChatOptions {
    temperature: f32,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    message: ChatMessage,
}

#[derive(Debug, Serialize)]
struct PullRequest {
    name: String,
}

/// Recommended models.
pub const RECOMMENDED_MODELS: &[(&str, &str)] = &[
    ("qwen2.5:3b", "1.5GB, быстрая"),
    ("llama3.1:8b", "4.5GB, качественная"),
    ("deepseek-coder:6.7b", "для кода"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::unreachable_url;
    use httpmock::prelude::*;
    use serde_json::json;

    fn client(server: &MockServer) -> OllamaClient {
        let base = server.base_url();
        OllamaClient::with_url(&base)
    }

    #[tokio::test]
    async fn test_invalid_endpoint_reports_transport_errors() {
        let client = OllamaClient::with_url("invalid");
        assert!(!client.is_running().await);
        for err in [
            client.list_models().await.unwrap_err(),
            client
                .generate("hi", "model", None, 0.0, 10)
                .await
                .unwrap_err(),
            client.chat(vec![], "model", 0.0).await.unwrap_err(),
        ] {
            assert!(err.to_string().contains("Ollama request failed"), "{err}");
        }
        let err = client.pull_model("model").await.unwrap_err();
        assert!(err.to_string().contains("Ollama pull failed"));
    }

    #[tokio::test]
    async fn test_chat_rejects_missing_assistant_content() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/api/chat");
            then.status(200)
                .json_body(json!({"message":{"role":"assistant"}}));
        });
        let err = client(&server)
            .chat(vec![], "model", 0.0)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid response"));
    }

    #[tokio::test]
    async fn list_models_returns_names() {
        let server = MockServer::start_async().await;

        let tags_mock = server.mock(|when, then| {
            when.method(GET).path("/api/tags");
            then.status(200).json_body(json!({
                "models": [
                    { "name": "llama3" },
                    { "name": "mistral" }
                ]
            }));
        });

        let models = client(&server).list_models().await.unwrap();

        assert_eq!(models, vec!["llama3".to_string(), "mistral".to_string()]);
        tags_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn generate_reports_error_on_http_failure() {
        let server = MockServer::start_async().await;

        let gen_mock = server.mock(|when, then| {
            when.method(POST).path("/api/generate");
            then.status(500).body("boom");
        });

        let err = client(&server)
            .generate("hi", "llama3", None, 0.2, 64)
            .await
            .unwrap_err();

        let msg = format!("{err}");
        assert!(msg.contains("Ollama error 500"));
        assert!(msg.contains("boom"));
        gen_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn chat_returns_assistant_message() {
        let server = MockServer::start_async().await;

        let chat_mock = server.mock(|when, then| {
            when.method(POST).path("/api/chat");
            then.status(200).json_body(json!({
                "message": {
                    "role": "assistant",
                    "content": "Hello!"
                }
            }));
        });

        let reply = client(&server)
            .chat(
                vec![ChatMessage {
                    role: "user".into(),
                    content: "Hi".into(),
                }],
                "llama3",
                0.3,
            )
            .await
            .unwrap();

        assert_eq!(reply, "Hello!");
        chat_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn sales_agent_response_passes_context_into_system_prompt() {
        let server = MockServer::start_async().await;

        let generate_mock = server.mock(|when, then| {
            when.method(POST).path("/api/generate").is_true(|req| {
                let body: serde_json::Value = serde_json::from_slice(req.body().as_ref()).unwrap();
                let system = body.get("system").and_then(|v| v.as_str()).unwrap_or("");
                system.contains("Контекст: early adopters") && system.contains("SPIN")
            });
            then.status(200).json_body(json!({ "response": "Offer" }));
        });

        let response = client(&server)
            .sales_agent_response("Need info", "early adopters", "llama3")
            .await
            .unwrap();

        assert_eq!(response, "Offer");
        generate_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn is_running_respects_http_status() {
        let healthy = MockServer::start_async().await;
        healthy.mock(|when, then| {
            when.method(GET).path("/api/tags");
            then.status(200);
        });

        let failing = MockServer::start_async().await;
        failing.mock(|when, then| {
            when.method(GET).path("/api/tags");
            then.status(503);
        });

        assert!(client(&healthy).is_running().await);
        assert!(!client(&failing).is_running().await);
    }

    #[test]
    fn chat_message_creation() {
        let msg = ChatMessage {
            role: "user".to_string(),
            content: "Hello".to_string(),
        };

        assert_eq!(msg.role, "user");
        assert_eq!(msg.content, "Hello");
    }

    #[test]
    fn chat_message_clone() {
        let msg = ChatMessage {
            role: "assistant".to_string(),
            content: "Hi there".to_string(),
        };

        let cloned = msg.clone();
        assert_eq!(cloned.role, "assistant");
        assert_eq!(cloned.content, "Hi there");
    }

    #[test]
    fn chat_message_debug() {
        let msg = ChatMessage {
            role: "system".to_string(),
            content: "You are helpful".to_string(),
        };

        let debug_str = format!("{:?}", msg);
        assert!(debug_str.contains("ChatMessage"));
        assert!(debug_str.contains("system"));
    }

    #[test]
    fn chat_message_serialize() {
        let msg = ChatMessage {
            role: "user".to_string(),
            content: "Test".to_string(),
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"role\":\"user\""));
        assert!(json.contains("\"content\":\"Test\""));
    }

    #[test]
    fn chat_message_deserialize() {
        let json = r#"{"role":"assistant","content":"Reply"}"#;
        let msg: ChatMessage = serde_json::from_str(json).unwrap();

        assert_eq!(msg.role, "assistant");
        assert_eq!(msg.content, "Reply");
    }

    #[test]
    fn ollama_client_default() {
        let client = OllamaClient::default();
        // Should have default URL
        assert_eq!(client.base_url, OLLAMA_URL);
    }

    #[test]
    fn ollama_client_with_url() {
        let client = OllamaClient::with_url("http://custom:1234");
        assert_eq!(client.base_url, "http://custom:1234");
    }

    #[test]
    fn ollama_client_debug() {
        let client = OllamaClient::new();
        let debug_str = format!("{:?}", client);
        assert!(debug_str.contains("OllamaClient"));
    }

    #[test]
    fn ollama_client_clone() {
        let client = OllamaClient::with_url("http://test:5000");
        let cloned = client.clone();
        assert_eq!(cloned.base_url, "http://test:5000");
    }

    #[test]
    fn recommended_models_not_empty() {
        assert!(!RECOMMENDED_MODELS.is_empty());
    }

    #[test]
    fn recommended_models_have_descriptions() {
        for (name, description) in RECOMMENDED_MODELS {
            assert!(!name.is_empty());
            assert!(!description.is_empty());
        }
    }

    #[test]
    fn ollama_url_constant() {
        assert_eq!(OLLAMA_URL, "http://localhost:11434");
    }

    #[tokio::test]
    async fn pull_model_handles_success() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/api/pull");
            then.status(200);
        });

        let result = client(&server).pull_model("test-model").await.unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn pull_model_handles_failure() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/api/pull");
            then.status(500);
        });

        let result = client(&server).pull_model("bad-model").await.unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn chat_handles_error_status() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/api/chat");
            then.status(400).body("Bad request");
        });

        let err = client(&server)
            .chat(
                vec![ChatMessage {
                    role: "user".into(),
                    content: "Hi".into(),
                }],
                "model",
                0.5,
            )
            .await
            .unwrap_err();

        let msg = format!("{err}");
        assert!(msg.contains("400"));
    }

    #[tokio::test]
    async fn generate_returns_response() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/api/generate");
            then.status(200)
                .json_body(json!({ "response": "Hello world" }));
        });

        let response = client(&server)
            .generate("Test prompt", "llama3", None, 0.7, 100)
            .await
            .unwrap();

        assert_eq!(response, "Hello world");
    }

    #[tokio::test]
    async fn generate_with_system_prompt() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/api/generate").is_true(|req| {
                let body = String::from_utf8_lossy(req.body().as_ref());
                body.contains("\"system\":")
            });
            then.status(200)
                .json_body(json!({ "response": "System response" }));
        });

        let response = client(&server)
            .generate("Prompt", "model", Some("You are helpful"), 0.5, 50)
            .await
            .unwrap();

        assert_eq!(response, "System response");
    }

    #[tokio::test]
    async fn list_models_handles_error() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(GET).path("/api/tags");
            then.status(500).body("Server down");
        });

        let err = client(&server).list_models().await.unwrap_err();
        // The HTTP request succeeds but parsing the non-JSON body fails
        assert!(err.to_string().contains("Invalid response"));
    }

    #[tokio::test]
    async fn sales_agent_response_without_context() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/api/generate").is_true(|req| {
                let body = String::from_utf8_lossy(req.body().as_ref());
                // System prompt should contain SPIN but not the context marker when empty.
                body.contains("SPIN") && !body.contains("Контекст:")
            });
            then.status(200)
                .json_body(json!({ "response": "Sales pitch" }));
        });

        let response = client(&server)
            .sales_agent_response("Tell me more", "", "llama3")
            .await
            .unwrap();

        assert_eq!(response, "Sales pitch");
    }

    #[tokio::test]
    async fn generate_invalid_json_response() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/api/generate");
            then.status(200).body("not json");
        });

        let err = client(&server)
            .generate("Test", "model", None, 0.5, 50)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Invalid response"));
    }

    #[test]
    fn recommended_models_contains_expected_models() {
        let model_names: Vec<&str> = RECOMMENDED_MODELS.iter().map(|(n, _)| *n).collect();
        assert!(model_names.iter().any(|m| m.contains("qwen")));
        assert!(model_names.iter().any(|m| m.contains("llama")));
        assert!(model_names.iter().any(|m| m.contains("deepseek")));
    }

    #[test]
    fn recommended_models_count() {
        assert_eq!(RECOMMENDED_MODELS.len(), 3);
    }

    #[tokio::test]
    async fn test_requests_to_unreachable_server_return_errors() {
        let client = OllamaClient::with_url(&unreachable_url());
        let messages = vec![ChatMessage {
            role: "user".to_string(),
            content: "hi".to_string(),
        }];

        let list_err = client.list_models().await.unwrap_err();
        let generate_err = client
            .generate("hi", "llama3", None, 0.1, 10)
            .await
            .unwrap_err();
        let chat_err = client.chat(messages, "llama3", 0.1).await.unwrap_err();
        let pull_err = client.pull_model("llama3").await.unwrap_err();

        assert!(list_err.to_string().contains("Ollama request failed"));
        assert!(generate_err.to_string().contains("Ollama request failed"));
        assert!(chat_err.to_string().contains("Ollama request failed"));
        assert!(pull_err.to_string().contains("Ollama pull failed"));
    }

    #[tokio::test]
    async fn test_chat_invalid_json_response_returns_error() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/api/chat");
            then.status(200).body("{\"message\": 42}");
        });
        let client = OllamaClient::with_url(&server.base_url());
        let messages = vec![ChatMessage {
            role: "user".to_string(),
            content: "hi".to_string(),
        }];

        let err = client.chat(messages, "llama3", 0.1).await.unwrap_err();

        assert!(err.to_string().contains("Invalid response"));
    }
}
