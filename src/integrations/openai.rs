//! OpenAI API Client for voice AI salesman and other AI tasks.

use std::env;
use std::path::Path;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

const OPENAI_API_URL: &str = "https://api.openai.com/v1";

fn openai_base_url() -> String {
    env::var("OPENAI_BASE_URL").unwrap_or_else(|_| OPENAI_API_URL.to_string())
}

/// OpenAI client.
#[derive(Debug, Clone)]
pub struct OpenAIClient {
    http: Client,
    api_key: String,
    base_url: String,
}

impl OpenAIClient {
    /// Create client from environment variable.
    pub fn from_env() -> Result<Self> {
        let api_key = env::var("OPENAI_API_KEY")
            .map_err(|_| Error::InvalidArgument("OPENAI_API_KEY не установлен".to_string()))?;
        Self::new(api_key)
    }

    /// Create client with API key.
    pub fn new<S: Into<String>>(api_key: S) -> Result<Self> {
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(Error::InvalidArgument("OPENAI_API_KEY пустой".to_string()));
        }

        let http = super::http::builder()
            .user_agent("telegram_reader/0.1.0")
            .build()
            .map_err(|e| Error::ConnectionError(format!("HTTP client error: {}", e)))?;

        Ok(Self {
            http,
            api_key,
            base_url: openai_base_url(),
        })
    }

    /// Use a compatible endpoint with the same connection pool and policy.
    pub fn with_base_url(mut self, url: String) -> Self {
        self.base_url = url;
        self
    }

    /// Chat completion.
    pub async fn chat_completion(
        &self,
        messages: Vec<ChatMessage>,
        model: &str,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<String> {
        self.complete(messages, model, temperature, max_tokens, true)
            .await
    }

    /// The durable queue owns the retry budget. Never stack HTTP retries here.
    pub async fn queued_completion(
        &self,
        messages: Vec<ChatMessage>,
        model: &str,
        temperature: f32,
        max_tokens: u32,
    ) -> anyhow::Result<String> {
        self.complete(messages, model, temperature, max_tokens, false)
            .await
            .map_err(super::http::worker_error)
    }
    async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        model: &str,
        temperature: f32,
        max_tokens: u32,
        retry: bool,
    ) -> Result<String> {
        let request = ChatRequest {
            model: model.to_string(),
            messages,
            temperature,
            max_tokens,
        };

        let response = super::http::OPENAI
            .execute(
                "OpenAI",
                self.http
                    .post(format!("{}/chat/completions", self.base_url))
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .json(&request),
                retry,
            )
            .await?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| Error::ProviderError(format!("Failed to read response: {}", e)))?;

        if !status.is_success() {
            let message = format!("OpenAI error {status}: {text}");
            return Err(if super::http::permanent(status) {
                Error::ProviderRejected(message)
            } else {
                Error::ProviderError(message)
            });
        }

        let chat_response: ChatResponse = serde_json::from_str(&text)
            .map_err(|e| Error::ProviderError(format!("Invalid response: {}", e)))?;

        chat_response
            .choices
            .first()
            .and_then(|c| c.message.content.clone())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| Error::ProviderError("Empty response from OpenAI".to_string()))
    }

    /// Sales agent (uses a prompt from file).
    pub async fn sales_agent_response(&self, user_message: &str, context: &str) -> Result<String> {
        let mut system_prompt = crate::Prompt::SalesAgent
            .load()
            .unwrap_or_else(|_| "Ты продавец-консультант.".to_string());

        if !context.is_empty() {
            system_prompt.push_str(&format!("\n\nКонтекст: {}", context));
        }

        let messages = vec![
            ChatMessage {
                role: "system".to_string(),
                content: Some(system_prompt),
            },
            ChatMessage {
                role: "user".to_string(),
                content: Some(user_message.to_string()),
            },
        ];

        self.chat_completion(messages, "gpt-4o-mini", 0.8, 1000)
            .await
    }

    /// Transcribe audio using Whisper.
    pub async fn transcribe_audio(&self, audio_path: &Path, language: &str) -> Result<String> {
        let file_bytes = tokio::fs::read(audio_path)
            .await
            .map_err(|e| Error::ProviderError(format!("Failed to read audio file: {}", e)))?;

        let file_name = audio_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio.ogg");

        let form = reqwest::multipart::Form::new()
            .text("model", "whisper-1")
            .text("language", language.to_string())
            .part(
                "file",
                reqwest::multipart::Part::bytes(file_bytes).file_name(file_name.to_string()),
            );

        let response = super::http::OPENAI
            .send(
                "Whisper",
                self.http
                    .post(format!("{}/audio/transcriptions", self.base_url))
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .multipart(form),
            )
            .await?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| Error::ProviderError(format!("Failed to read response: {}", e)))?;

        if !status.is_success() {
            return Err(Error::ProviderError(format!(
                "Whisper error {}: {}",
                status, text
            )));
        }

        let transcription: TranscriptionResponse = serde_json::from_str(&text)
            .map_err(|e| Error::ProviderError(format!("Invalid transcription response: {}", e)))?;

        Ok(transcription.text)
    }

    /// Text to speech.
    pub async fn text_to_speech(&self, text: &str, output_path: &Path, voice: &str) -> Result<()> {
        let request = TTSRequest {
            model: "tts-1".to_string(),
            voice: voice.to_string(),
            input: text.to_string(),
        };

        let response = super::http::OPENAI
            .send(
                "TTS",
                self.http
                    .post(format!("{}/audio/speech", self.base_url))
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .json(&request),
            )
            .await?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::ProviderError(format!(
                "TTS error {}: {}",
                status, text
            )));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| Error::ProviderError(format!("Failed to read audio: {}", e)))?;

        tokio::fs::write(output_path, &bytes)
            .await
            .map_err(|e| Error::ProviderError(format!("Failed to write file: {}", e)))?;

        Ok(())
    }
}

/// Chat message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    temperature: f32,
    max_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    text: String,
}

#[derive(Debug, Serialize)]
struct TTSRequest {
    model: String,
    voice: String,
    input: String,
}

/// Available TTS voices.
pub const TTS_VOICES: &[&str] = &["alloy", "echo", "fable", "onyx", "nova", "shimmer"];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::unreachable_url;
    use httpmock::prelude::*;
    use serde_json::json;
    use std::sync::{LazyLock, Mutex};
    use tempfile::tempdir;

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
        let err = OpenAIClient::new("   ").unwrap_err();
        assert!(format!("{}", err).contains("пустой"));
    }

    #[test]
    fn openai_client_uses_base_url_from_env() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("OPENAI_BASE_URL", "https://openai.example.test/v1");

        let client = OpenAIClient::new("test_key").unwrap();

        assert_eq!(client.base_url, "https://openai.example.test/v1");
    }

    fn client(server: &MockServer) -> OpenAIClient {
        let mut client = OpenAIClient::new("test_key").expect("client");
        client.base_url = server.base_url();
        client
    }

    #[tokio::test]
    async fn chat_completion_returns_first_choice_content() {
        let server = MockServer::start_async().await;

        let completion_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .header("Authorization", "Bearer test_key");
            then.status(200).json_body(json!({
                "choices": [
                    { "message": { "role": "assistant", "content": "Hello!" } }
                ]
            }));
        });

        let reply = client(&server)
            .chat_completion(
                vec![ChatMessage {
                    role: "user".to_string(),
                    content: Some("Hi".to_string()),
                }],
                "gpt-4o-mini",
                0.2,
                32,
            )
            .await
            .unwrap();

        assert_eq!(reply, "Hello!");
        completion_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn chat_completion_returns_error_on_non_success_status() {
        let server = MockServer::start_async().await;

        let completion_mock = server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(429).body("rate limited");
        });

        let err = client(&server)
            .chat_completion(vec![], "gpt-4o-mini", 0.2, 32)
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("OpenAI error 429"));
        assert!(msg.contains("rate limited"));
        completion_mock.assert_calls(3);
    }

    #[tokio::test]
    async fn chat_completion_returns_error_on_invalid_json() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200).body("not json");
        });

        let err = client(&server)
            .chat_completion(vec![], "gpt-4o-mini", 0.2, 32)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Invalid response"));
    }

    #[tokio::test]
    async fn chat_completion_returns_error_on_empty_choices() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200).json_body(json!({ "choices": [] }));
        });

        let err = client(&server)
            .chat_completion(vec![], "gpt-4o-mini", 0.2, 32)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Empty response from OpenAI"));
    }

    #[tokio::test]
    async fn chat_completion_returns_error_on_missing_message_content() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200).json_body(json!({
                "choices": [
                    { "message": { "role": "assistant", "content": null } }
                ]
            }));
        });

        let err = client(&server)
            .chat_completion(vec![], "gpt-4o-mini", 0.2, 32)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Empty response from OpenAI"));
    }

    #[tokio::test]
    async fn sales_agent_response_includes_context_in_request_body() {
        let server = MockServer::start_async().await;

        let completion_mock = server.mock(|when, then| {
            when.method(POST).path("/chat/completions").is_true(|req| {
                let body = String::from_utf8_lossy(req.body().as_ref());
                body.contains("early adopters")
            });
            then.status(200).json_body(json!({
                "choices": [
                    { "message": { "role": "assistant", "content": "Ok" } }
                ]
            }));
        });

        let reply = client(&server)
            .sales_agent_response("Need info", "early adopters")
            .await
            .unwrap();

        assert_eq!(reply, "Ok");
        completion_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn transcribe_audio_returns_text() {
        let server = MockServer::start_async().await;

        let transcription_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/audio/transcriptions")
                .header("Authorization", "Bearer test_key");
            then.status(200).json_body(json!({ "text": "hello" }));
        });

        let dir = tempdir().expect("tempdir");
        let audio_path = dir.path().join("audio.ogg");
        std::fs::write(&audio_path, b"audio-bytes").expect("write audio");

        let text = client(&server)
            .transcribe_audio(&audio_path, "ru")
            .await
            .unwrap();

        assert_eq!(text, "hello");
        transcription_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn text_to_speech_writes_bytes_to_output_file() {
        let server = MockServer::start_async().await;

        let tts_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/audio/speech")
                .header("Authorization", "Bearer test_key");
            then.status(200).body("abc");
        });

        let dir = tempdir().expect("tempdir");
        let out_path = dir.path().join("out.mp3");

        client(&server)
            .text_to_speech("hi", &out_path, "alloy")
            .await
            .unwrap();

        let bytes = std::fs::read(&out_path).expect("read out");
        assert_eq!(bytes, b"abc");
        tts_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn text_to_speech_returns_error_on_non_success_status() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/audio/speech");
            then.status(400).body("bad request");
        });

        let dir = tempdir().expect("tempdir");
        let out_path = dir.path().join("out.mp3");

        let err = client(&server)
            .text_to_speech("hi", &out_path, "alloy")
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("TTS error 400"));
        assert!(msg.contains("bad request"));
    }

    #[test]
    fn tts_voices_not_empty() {
        assert!(!TTS_VOICES.is_empty());
    }

    #[test]
    fn tts_voices_contains_known_voices() {
        assert!(TTS_VOICES.contains(&"alloy"));
        assert!(TTS_VOICES.contains(&"echo"));
        assert!(TTS_VOICES.contains(&"fable"));
        assert!(TTS_VOICES.contains(&"onyx"));
        assert!(TTS_VOICES.contains(&"nova"));
        assert!(TTS_VOICES.contains(&"shimmer"));
    }

    #[test]
    fn tts_voices_count() {
        assert_eq!(TTS_VOICES.len(), 6);
    }

    #[test]
    fn chat_message_creation() {
        let msg = ChatMessage {
            role: "user".to_string(),
            content: Some("Hello".to_string()),
        };

        assert_eq!(msg.role, "user");
        assert_eq!(msg.content, Some("Hello".to_string()));
    }

    #[test]
    fn chat_message_clone() {
        let msg = ChatMessage {
            role: "assistant".to_string(),
            content: Some("Hi there".to_string()),
        };

        let cloned = msg.clone();
        assert_eq!(cloned.role, "assistant");
        assert_eq!(cloned.content, Some("Hi there".to_string()));
    }

    #[test]
    fn chat_message_debug() {
        let msg = ChatMessage {
            role: "system".to_string(),
            content: Some("You are helpful".to_string()),
        };

        let debug_str = format!("{:?}", msg);
        assert!(debug_str.contains("ChatMessage"));
        assert!(debug_str.contains("system"));
    }

    #[test]
    fn chat_message_serialize() {
        let msg = ChatMessage {
            role: "user".to_string(),
            content: Some("Test".to_string()),
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"role\":\"user\""));
        assert!(json.contains("\"content\":\"Test\""));
    }

    #[test]
    fn chat_message_serialize_none_content() {
        let msg = ChatMessage {
            role: "user".to_string(),
            content: None,
        };

        let json = serde_json::to_string(&msg).unwrap();
        // content should be skipped when None
        assert!(json.contains("\"role\":\"user\""));
        assert!(!json.contains("\"content\""));
    }

    #[test]
    fn chat_message_deserialize() {
        let json = r#"{"role":"assistant","content":"Reply"}"#;
        let msg: ChatMessage = serde_json::from_str(json).unwrap();

        assert_eq!(msg.role, "assistant");
        assert_eq!(msg.content, Some("Reply".to_string()));
    }

    #[test]
    fn chat_message_deserialize_without_content() {
        let json = r#"{"role":"user"}"#;
        let msg: ChatMessage = serde_json::from_str(json).unwrap();

        assert_eq!(msg.role, "user");
        assert_eq!(msg.content, None);
    }

    #[test]
    fn openai_client_debug() {
        let client = OpenAIClient::new("test_key").unwrap();
        let debug_str = format!("{:?}", client);

        assert!(debug_str.contains("OpenAIClient"));
    }

    #[test]
    fn openai_client_clone() {
        let client = OpenAIClient::new("key123").unwrap();
        let cloned = client.clone();

        assert_eq!(cloned.api_key, "key123");
    }

    #[test]
    fn openai_api_url_constant() {
        assert_eq!(OPENAI_API_URL, "https://api.openai.com/v1");
    }

    #[test]
    fn openai_client_stores_api_key() {
        let client = OpenAIClient::new("my_secret_key").unwrap();
        assert_eq!(client.api_key, "my_secret_key");
    }

    #[test]
    fn openai_client_stores_base_url() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("OPENAI_BASE_URL", "https://api.openai.com/v1");
        let client = OpenAIClient::new("key").unwrap();
        assert_eq!(client.base_url, "https://api.openai.com/v1");
    }

    #[tokio::test]
    async fn transcribe_audio_returns_error_on_failure() {
        let server = MockServer::start_async().await;

        server.mock(|when, then| {
            when.method(POST).path("/audio/transcriptions");
            then.status(500).body("server error");
        });

        let dir = tempdir().expect("tempdir");
        let audio_path = dir.path().join("audio.ogg");
        std::fs::write(&audio_path, b"audio-bytes").expect("write audio");

        let err = client(&server)
            .transcribe_audio(&audio_path, "ru")
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("Whisper error 500"));
    }

    #[test]
    fn test_from_env_requires_api_key() {
        let _no_key = crate::test_support::WithoutOpenAiKey::new();

        let err = OpenAIClient::from_env().unwrap_err();

        assert!(err.to_string().contains("OPENAI_API_KEY не установлен"));
    }

    #[tokio::test]
    async fn test_requests_to_unreachable_api_return_errors() {
        let tmp = tempdir().expect("tempdir");
        let audio = tmp.path().join("voice.ogg");
        std::fs::write(&audio, b"OggS").expect("write audio");
        let mut client = OpenAIClient::new("test_key").expect("client");
        client.base_url = unreachable_url();

        let chat_err = client
            .chat_completion(Vec::new(), "gpt-4o-mini", 0.1, 10)
            .await
            .unwrap_err();
        let whisper_err = client.transcribe_audio(&audio, "ru").await.unwrap_err();
        let tts_err = client
            .text_to_speech("hi", &tmp.path().join("out.mp3"), "alloy")
            .await
            .unwrap_err();

        assert!(chat_err.to_string().contains("OpenAI request failed"));
        assert!(whisper_err.to_string().contains("Whisper request failed"));
        assert!(tts_err.to_string().contains("TTS request failed"));
    }

    #[tokio::test]
    async fn test_sales_agent_response_sends_system_prompt_with_context() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .header("authorization", "Bearer test_key")
                .is_true(|req| {
                    let body: serde_json::Value =
                        serde_json::from_slice(req.body_ref()).expect("json body");
                    body["model"] == "gpt-4o-mini"
                        && body["max_tokens"] == 1000
                        && body["messages"][0]["role"] == "system"
                        && body["messages"][0]["content"]
                            .as_str()
                            .is_some_and(|s| s.ends_with("\n\nКонтекст: VIP client"))
                        && body["messages"][1]["role"] == "user"
                        && body["messages"][1]["content"] == "Сколько стоит?"
                });
            then.status(200).json_body(json!({
                "choices": [{ "message": { "role": "assistant", "content": "100 рублей" } }]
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
    async fn test_transcribe_audio_missing_file_returns_error() {
        let tmp = tempdir().expect("tempdir");
        let server = MockServer::start_async().await;

        let err = client(&server)
            .transcribe_audio(&tmp.path().join("absent.ogg"), "ru")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to read audio file"));
    }

    #[tokio::test]
    async fn test_transcribe_audio_invalid_json_returns_error() {
        let tmp = tempdir().expect("tempdir");
        let audio = tmp.path().join("voice.ogg");
        std::fs::write(&audio, b"OggS").expect("write audio");
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/audio/transcriptions");
            then.status(200)
                .json_body(json!({ "transcript": "wrong field" }));
        });

        let err = client(&server)
            .transcribe_audio(&audio, "ru")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Invalid transcription response"));
    }

    #[tokio::test]
    async fn test_text_to_speech_unwritable_output_returns_error() {
        let tmp = tempdir().expect("tempdir");
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/audio/speech");
            then.status(200).body("mp3-bytes");
        });

        let err = client(&server)
            .text_to_speech("hi", &tmp.path().join("missing/dir/out.mp3"), "alloy")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to write file"));
    }

    #[tokio::test]
    async fn test_sales_agent_response_without_context_sends_plain_prompt() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST).path("/chat/completions").is_true(|req| {
                let body: serde_json::Value =
                    serde_json::from_slice(req.body_ref()).expect("json body");
                body["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && !s.contains("Контекст:"))
            });
            then.status(200).json_body(json!({
                "choices": [{ "message": { "role": "assistant", "content": "ok" } }]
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
    async fn test_durable_provider_respects_retry_after_without_nested_retries() {
        let server = MockServer::start_async().await;
        let send = server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(429).header("Retry-After", "300");
        });
        let err = client(&server)
            .queued_completion(vec![], "gpt-test", 0.0, 50)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::queue::RetryAfter>()
                .unwrap()
                .0
                .as_secs(),
            300
        );
        send.assert_calls(1);
    }
    #[tokio::test]
    async fn test_durable_provider_rejects_bad_auth_immediately() {
        let server = MockServer::start_async().await;
        let send = server.mock(|when, then| {
            when.method(POST);
            then.status(401);
        });
        let err = client(&server)
            .queued_completion(vec![], "gpt-test", 0.0, 50)
            .await
            .unwrap_err();
        assert!(err.is::<crate::queue::Permanent>());
        send.assert_calls(1);
    }

    #[tokio::test]
    async fn test_truncated_bodies_with_base_url_from_env_and_restore() {
        {
            let _lock = ENV_LOCK.lock().unwrap();
            let _outer = EnvGuard::set("OPENAI_BASE_URL", "https://first.openai.test/v1");
            {
                let _inner = EnvGuard::set("OPENAI_BASE_URL", "https://second.openai.test/v1");
                assert_eq!(
                    env::var("OPENAI_BASE_URL").as_deref(),
                    Ok("https://second.openai.test/v1")
                );
            }
            assert_eq!(
                env::var("OPENAI_BASE_URL").as_deref(),
                Ok("https://first.openai.test/v1")
            );
        }

        if crate::test_support::isolated(&[("OPENAI_API_KEY", Some("env-key-1"))]) {
            let from_env_client = OpenAIClient::from_env().unwrap();
            assert_eq!(from_env_client.api_key, "env-key-1");
        }

        let tmp = tempdir().expect("tempdir");
        let audio = tmp.path().join("voice.ogg");
        std::fs::write(&audio, b"OggS").expect("write audio");
        let out_mp3 = tmp.path().join("reply.mp3");
        let url = crate::test_support::spawn_truncated_http_server().await;
        let client = OpenAIClient::new("test_key").unwrap().with_base_url(url);

        assert!(client
            .chat_completion(vec![], "gpt-4o-mini", 0.0, 10)
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to read response"));
        assert!(client
            .transcribe_audio(&audio, "ru")
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to read response"));
        assert!(client
            .text_to_speech("hi", &out_mp3, "alloy")
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to read audio"));
    }
}
