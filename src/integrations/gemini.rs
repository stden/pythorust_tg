//! Google Gemini API Client.
//!
//! Supports:
//! - Gemini 2.0/2.5/3.0 Flash and Pro
//! - Streaming responses
//! - Vision (images)

use std::env;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

const GEMINI_API_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

fn gemini_base_url() -> String {
    env::var("GEMINI_BASE_URL").unwrap_or_else(|_| GEMINI_API_URL.to_string())
}

/// Google Gemini client.
#[derive(Debug, Clone)]
pub struct GeminiClient {
    http: Client,
    api_key: String,
    base_url: String,
    model: String,
}

/// First text part of a candidate. Gemini can put an image part before the text.
fn first_text(candidate: &Candidate) -> Option<String> {
    candidate.content.parts.iter().find_map(|part| match part {
        Part::Text { text } => Some(text.clone()),
        Part::InlineData { .. } => None,
    })
}

impl GeminiClient {
    /// Create a client from the GOOGLE_API_KEY environment variable.
    pub fn from_env() -> Result<Self> {
        let api_key = env::var("GOOGLE_API_KEY")
            .map_err(|_| Error::InvalidArgument("GOOGLE_API_KEY не установлен".to_string()))?;
        Self::new(api_key, "gemini-2.0-flash")
    }

    /// Create a client with an API key and model.
    pub fn new<S: Into<String>>(api_key: S, model: &str) -> Result<Self> {
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(Error::InvalidArgument("GOOGLE_API_KEY пустой".to_string()));
        }

        let http = super::http::builder()
            .user_agent("telegram_reader/0.1.0")
            .build()
            .map_err(|e| Error::ConnectionError(format!("HTTP client error: {}", e)))?;

        Ok(Self {
            http,
            api_key,
            base_url: gemini_base_url(),
            model: model.to_string(),
        })
    }

    /// Set the model.
    pub fn with_model(mut self, model: &str) -> Self {
        self.model = model.to_string();
        self
    }

    /// Simple chat: send a message and receive a response.
    pub async fn chat(&self, message: &str) -> Result<String> {
        self.chat_with_system(message, None).await
    }

    /// Chat with a system prompt.
    pub async fn chat_with_system(&self, message: &str, system: Option<&str>) -> Result<String> {
        let mut payload = GeminiRequest {
            contents: vec![Content {
                role: "user".to_string(),
                parts: vec![Part::Text {
                    text: message.to_string(),
                }],
            }],
            generation_config: Some(GenerationConfig {
                temperature: 0.7,
                max_output_tokens: 4096,
            }),
            system_instruction: None,
        };

        if let Some(sys) = system {
            payload.system_instruction = Some(SystemInstruction {
                parts: vec![Part::Text {
                    text: sys.to_string(),
                }],
            });
        }

        let url = format!(
            "{}/models/{}:generateContent?key={}",
            self.base_url, self.model, self.api_key
        );

        let response = super::http::GEMINI
            .request(self.http.post(&url).json(&payload))
            .await?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| Error::ProviderError(format!("Failed to read response: {}", e)))?;

        if !status.is_success() {
            return Err(Error::ProviderError(format!(
                "Gemini error {}: {}",
                status, text
            )));
        }

        let gemini_response: GeminiResponse = serde_json::from_str(&text).map_err(|e| {
            Error::ProviderError(format!("Invalid Gemini response: {} - {}", e, text))
        })?;

        gemini_response
            .candidates
            .first()
            .and_then(first_text)
            .ok_or_else(|| Error::ProviderError("Empty response from Gemini".to_string()))
    }

    /// Image analysis.
    pub async fn analyze_image(
        &self,
        image_data: &[u8],
        prompt: &str,
        mime_type: &str,
    ) -> Result<String> {
        use base64::Engine;
        let image_base64 = base64::engine::general_purpose::STANDARD.encode(image_data);

        let payload = GeminiRequest {
            contents: vec![Content {
                role: "user".to_string(),
                parts: vec![
                    Part::InlineData {
                        inline_data: InlineData {
                            mime_type: mime_type.to_string(),
                            data: image_base64,
                        },
                    },
                    Part::Text {
                        text: prompt.to_string(),
                    },
                ],
            }],
            generation_config: Some(GenerationConfig {
                temperature: 0.7,
                max_output_tokens: 4096,
            }),
            system_instruction: None,
        };

        let url = format!(
            "{}/models/{}:generateContent?key={}",
            self.base_url, self.model, self.api_key
        );

        let response = super::http::GEMINI
            .request(self.http.post(&url).json(&payload))
            .await?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| Error::ProviderError(format!("Failed to read response: {}", e)))?;

        if !status.is_success() {
            return Err(Error::ProviderError(format!(
                "Gemini Vision error {}: {}",
                status, text
            )));
        }

        let gemini_response: GeminiResponse = serde_json::from_str(&text)
            .map_err(|e| Error::ProviderError(format!("Invalid response: {}", e)))?;

        gemini_response
            .candidates
            .first()
            .and_then(first_text)
            .ok_or_else(|| Error::ProviderError("Empty response from Gemini".to_string()))
    }

    /// Sales agent (uses a prompt from file).
    pub async fn sales_agent_response(&self, user_message: &str, context: &str) -> Result<String> {
        let mut system_prompt = crate::Prompt::SalesAgent
            .load()
            .unwrap_or_else(|_| "Ты продавец-консультант.".to_string());

        if !context.is_empty() {
            system_prompt.push_str(&format!("\n\nКонтекст: {}", context));
        }

        self.chat_with_system(user_message, Some(&system_prompt))
            .await
    }
}

// === Request structures ===

#[derive(Debug, Serialize)]
struct GeminiRequest {
    contents: Vec<Content>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "systemInstruction")]
    system_instruction: Option<SystemInstruction>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Content {
    role: String,
    parts: Vec<Part>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Part {
    Text { text: String },
    InlineData { inline_data: InlineData },
}

#[derive(Debug, Serialize, Deserialize)]
struct InlineData {
    #[serde(rename = "mimeType")]
    mime_type: String,
    data: String,
}

#[derive(Debug, Serialize)]
struct GenerationConfig {
    temperature: f32,
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: u32,
}

#[derive(Debug, Serialize)]
struct SystemInstruction {
    parts: Vec<Part>,
}

// === Response structures ===

#[derive(Debug, Deserialize)]
struct GeminiResponse {
    candidates: Vec<Candidate>,
}

#[derive(Debug, Deserialize)]
struct Candidate {
    content: Content,
}

/// Available Gemini models (November 2025).
pub const GEMINI_MODELS: &[&str] = &[
    "gemini-2.0-flash",
    "gemini-2.0-flash-lite",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-2.5-pro",
    "gemini-3.0-pro",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::unreachable_url;
    use httpmock::prelude::*;
    use serde_json::json;
    use std::sync::{LazyLock, Mutex};

    static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let original = env::var(key).ok();
            env::set_var(key, value);
            Self { key, original }
        }

        fn unset(key: &'static str) -> Self {
            let original = env::var(key).ok();
            env::remove_var(key);
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => env::set_var(self.key, value),
                None => env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn test_new_rejects_empty_key() {
        let err = GeminiClient::new("   ", "gemini-2.0-flash").unwrap_err();
        assert!(format!("{}", err).contains("пустой"));
    }

    #[test]
    fn gemini_client_uses_base_url_from_env() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("GEMINI_BASE_URL", "https://gemini.example.test/v1beta");

        let client = GeminiClient::new("test_key", "model").unwrap();

        assert_eq!(client.base_url, "https://gemini.example.test/v1beta");
    }

    #[test]
    fn test_with_model() {
        let client = GeminiClient::new("test_key", "gemini-2.0-flash")
            .unwrap()
            .with_model("gemini-2.5-pro");
        assert_eq!(client.model, "gemini-2.5-pro");
    }

    fn client(server: &MockServer) -> GeminiClient {
        let mut client = GeminiClient::new("test_key", "gemini-2.0-flash").expect("client");
        client.base_url = server.base_url();
        client
    }

    #[tokio::test]
    async fn chat_with_system_returns_text() {
        let server = MockServer::start_async().await;

        let chat_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent")
                .is_true(|req| {
                    let body = String::from_utf8_lossy(req.body().as_ref());
                    body.contains("SYS_PROMPT")
                });
            then.status(200).json_body(json!({
                "candidates": [
                    {
                        "content": {
                            "role": "model",
                            "parts": [
                                { "text": "Hello from Gemini" }
                            ]
                        }
                    }
                ]
            }));
        });

        let reply = client(&server)
            .chat_with_system("Hi", Some("SYS_PROMPT"))
            .await
            .unwrap();

        assert_eq!(reply, "Hello from Gemini");
        chat_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn chat_returns_error_on_non_success_status() {
        let server = MockServer::start_async().await;

        let chat_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent");
            then.status(500).body("boom");
        });

        let err = client(&server).chat("Hi").await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Gemini error 500"));
        assert!(msg.contains("boom"));
        chat_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn chat_returns_error_on_empty_candidates() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent");
            then.status(200).json_body(json!({ "candidates": [] }));
        });

        let err = client(&server).chat("Hi").await.unwrap_err();
        assert!(err.to_string().contains("Empty response from Gemini"));
    }

    #[tokio::test]
    async fn analyze_image_sends_inline_data_and_returns_text() {
        let server = MockServer::start_async().await;

        let vision_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent")
                .is_true(|req| {
                    let body = String::from_utf8_lossy(req.body().as_ref());
                    body.contains("AQID") && body.contains("mimeType") && body.contains("image/png")
                });
            then.status(200).json_body(json!({
                "candidates": [
                    {
                        "content": {
                            "role": "model",
                            "parts": [
                                { "text": "Looks good" }
                            ]
                        }
                    }
                ]
            }));
        });

        let reply = client(&server)
            .analyze_image(&[1, 2, 3], "What is this?", "image/png")
            .await
            .unwrap();

        assert_eq!(reply, "Looks good");
        vision_mock.assert_calls(1);
    }

    #[test]
    fn gemini_models_not_empty() {
        assert!(!GEMINI_MODELS.is_empty());
    }

    #[test]
    fn gemini_models_contain_expected_variants() {
        assert!(GEMINI_MODELS.iter().any(|m| m.contains("flash")));
        assert!(GEMINI_MODELS.iter().any(|m| m.contains("pro")));
    }

    #[test]
    fn gemini_api_url_constant() {
        assert_eq!(
            GEMINI_API_URL,
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn gemini_client_debug() {
        let client = GeminiClient::new("test_key", "gemini-2.0-flash").unwrap();
        let debug_str = format!("{:?}", client);

        assert!(debug_str.contains("GeminiClient"));
    }

    #[test]
    fn gemini_client_clone() {
        let client = GeminiClient::new("key123", "gemini-2.5-pro").unwrap();
        let cloned = client.clone();

        assert_eq!(cloned.model, "gemini-2.5-pro");
    }

    #[test]
    fn gemini_client_with_model_chaining() {
        let client = GeminiClient::new("key", "model1")
            .unwrap()
            .with_model("model2")
            .with_model("model3");

        assert_eq!(client.model, "model3");
    }

    #[test]
    fn gemini_client_stores_api_key() {
        let client = GeminiClient::new("my_secret_key", "gemini-2.0-flash").unwrap();
        assert_eq!(client.api_key, "my_secret_key");
    }

    #[test]
    fn gemini_client_stores_base_url() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set(
            "GEMINI_BASE_URL",
            "https://generativelanguage.googleapis.com/v1beta",
        );
        let client = GeminiClient::new("key", "model").unwrap();
        assert_eq!(
            client.base_url,
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn gemini_models_count() {
        assert_eq!(GEMINI_MODELS.len(), 6);
    }

    #[test]
    fn gemini_models_all_have_gemini_prefix() {
        for model in GEMINI_MODELS {
            assert!(model.starts_with("gemini-"));
        }
    }

    #[tokio::test]
    async fn analyze_image_returns_error_on_failure() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent");
            then.status(500).body("server error");
        });

        let err = client(&server)
            .analyze_image(&[1, 2, 3], "What is this?", "image/png")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Gemini Vision error 500"));
    }

    #[tokio::test]
    async fn analyze_image_returns_error_on_empty_candidates() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent");
            then.status(200).json_body(json!({ "candidates": [] }));
        });

        let err = client(&server)
            .analyze_image(&[1, 2, 3], "Describe", "image/jpeg")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Empty response from Gemini"));
    }

    #[tokio::test]
    async fn chat_without_system_prompt_works() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent");
            then.status(200).json_body(json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{ "text": "Hello!" }]
                    }
                }]
            }));
        });

        let reply = client(&server).chat("Hi").await.unwrap();
        assert_eq!(reply, "Hello!");
    }

    #[test]
    fn test_from_env_requires_api_key() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _key = EnvGuard::unset("GOOGLE_API_KEY");

        let result = GeminiClient::from_env();

        assert!(result.unwrap_err().to_string().contains("GOOGLE_API_KEY"));
    }

    #[test]
    fn test_from_env_uses_api_key_and_default_model() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _key = EnvGuard::set("GOOGLE_API_KEY", "env-key");

        let client = GeminiClient::from_env().expect("client");

        assert_eq!(client.api_key, "env-key");
        assert_eq!(client.model, "gemini-2.0-flash");
    }

    #[tokio::test]
    async fn test_requests_to_unreachable_api_return_errors() {
        let mut client = GeminiClient::new("test_key", "gemini-2.0-flash").expect("client");
        client.base_url = unreachable_url();

        let chat_err = client.chat("Hi").await.unwrap_err();
        let vision_err = client
            .analyze_image(b"png", "Describe", "image/png")
            .await
            .unwrap_err();

        assert!(chat_err.to_string().contains("Gemini request failed"));
        assert!(vision_err.to_string().contains("Gemini request failed"));
    }

    #[tokio::test]
    async fn test_invalid_json_responses_return_errors() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent");
            then.status(200).body("not json");
        });

        let chat_err = client(&server).chat("Hi").await.unwrap_err();
        let vision_err = client(&server)
            .analyze_image(b"png", "Describe", "image/png")
            .await
            .unwrap_err();

        assert!(chat_err.to_string().contains("Invalid Gemini response"));
        assert!(chat_err.to_string().contains("not json"));
        assert!(vision_err.to_string().contains("Invalid response"));
    }

    fn mock_parts(server: &MockServer, parts: serde_json::Value) {
        server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent");
            then.status(200).json_body(json!({
                "candidates": [{ "content": { "role": "model", "parts": parts } }]
            }));
        });
    }

    #[tokio::test]
    async fn test_text_after_leading_inline_data_part_is_returned() {
        let server = MockServer::start_async().await;
        mock_parts(
            &server,
            json!([
                { "inline_data": { "mimeType": "image/png", "data": "AAAA" } },
                { "text": "after image" }
            ]),
        );

        let chat = client(&server).chat("Hi").await;
        let vision = client(&server)
            .analyze_image(b"png", "Describe", "image/png")
            .await;

        assert_eq!(chat.ok().as_deref(), Some("after image"));
        assert_eq!(vision.ok().as_deref(), Some("after image"));
    }

    #[tokio::test]
    async fn test_inline_data_only_counts_as_empty_response() {
        let server = MockServer::start_async().await;
        mock_parts(
            &server,
            json!([{ "inline_data": { "mimeType": "image/png", "data": "AAAA" } }]),
        );

        let chat_err = client(&server).chat("Hi").await.unwrap_err();
        let vision_err = client(&server)
            .analyze_image(b"png", "Describe", "image/png")
            .await
            .unwrap_err();

        assert!(chat_err.to_string().contains("Empty response from Gemini"));
        assert!(vision_err
            .to_string()
            .contains("Empty response from Gemini"));
    }

    #[tokio::test]
    async fn test_sales_agent_response_appends_context_to_system_instruction() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent")
                .is_true(|req| {
                    let body: serde_json::Value =
                        serde_json::from_slice(req.body_ref()).expect("json body");
                    body["systemInstruction"]["parts"][0]["text"]
                        .as_str()
                        .is_some_and(|s| s.ends_with("\n\nКонтекст: VIP client"))
                        && body["contents"][0]["parts"][0]["text"] == "Сколько стоит?"
                });
            then.status(200).json_body(json!({
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "text": "100 рублей" }] }
                }]
            }));
        });

        let reply = client(&server)
            .sales_agent_response("Сколько стоит?", "VIP client")
            .await
            .unwrap();

        assert_eq!(reply, "100 рублей");
        mock.assert_calls(1);
    }

    #[tokio::test]
    async fn test_sales_agent_response_without_context_sends_plain_prompt() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/models/gemini-2.0-flash:generateContent")
                .is_true(|req| {
                    let body: serde_json::Value =
                        serde_json::from_slice(req.body_ref()).expect("json body");
                    body["systemInstruction"]["parts"][0]["text"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && !s.contains("Контекст:"))
                });
            then.status(200).json_body(json!({
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "text": "ok" }] }
                }]
            }));
        });

        let reply = client(&server)
            .sales_agent_response("Привет", "")
            .await
            .unwrap();

        assert_eq!(reply, "ok");
        mock.assert_calls(1);
    }

    #[tokio::test]
    async fn test_truncated_response_and_env_restore() {
        {
            let _lock = ENV_LOCK.lock().unwrap();
            let _outer = EnvGuard::set("GEMINI_BASE_URL", "https://first.test");
            {
                let _inner = EnvGuard::set("GEMINI_BASE_URL", "https://second.test");
                assert_eq!(
                    env::var("GEMINI_BASE_URL").as_deref(),
                    Ok("https://second.test")
                );
            }
            assert_eq!(
                env::var("GEMINI_BASE_URL").as_deref(),
                Ok("https://first.test")
            );
        }

        let url = crate::test_support::spawn_truncated_http_server().await;
        let client = GeminiClient {
            http: super::super::http::builder().build().unwrap(),
            api_key: "key".to_string(),
            base_url: url,
            model: "gemini-2.0-flash".to_string(),
        };
        assert!(client
            .chat("hi")
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to read response"));
        assert!(client
            .analyze_image(b"png", "desc", "image/png")
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to read response"));
    }
}
