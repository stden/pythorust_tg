//! External integrations module.
//!
//! Provides clients for:
//! - OpenAI (chat, whisper, TTS)
//! - Google Gemini (chat, vision)
//! - Anthropic Claude (chat, vision)
//! - Yandex SpeechKit (TTS, STT)
//! - Ollama (local LLM)

pub mod claude;
pub mod gemini;
pub mod ollama;
pub mod openai;
pub mod yandex_tts;

pub use claude::ClaudeClient;
pub use gemini::GeminiClient;
pub use ollama::OllamaClient;
pub use openai::OpenAIClient;
pub use yandex_tts::YandexTTSClient;

fn build_http_client(builder: reqwest::ClientBuilder) -> crate::Result<reqwest::Client> {
    builder
        .build()
        .map_err(|e| crate::Error::InvalidArgument(format!("HTTP client error: {}", e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::isolated;

    #[test]
    fn test_invalid_http_client_settings_report_configuration_error() {
        let invalid = reqwest::Client::builder().user_agent("invalid\nagent");
        let err = build_http_client(invalid).unwrap_err();
        assert!(
            matches!(err, crate::Error::InvalidArgument(msg) if msg.contains("HTTP client error"))
        );
    }

    #[test]
    fn test_missing_api_keys_identify_the_required_setting() {
        if !isolated(&[
            ("ANTHROPIC_API_KEY", None),
            ("GOOGLE_API_KEY", None),
            ("OPENAI_API_KEY", None),
        ]) {
            return;
        }
        for (error, key) in [
            (ClaudeClient::from_env().unwrap_err(), "ANTHROPIC_API_KEY"),
            (GeminiClient::from_env().unwrap_err(), "GOOGLE_API_KEY"),
            (OpenAIClient::from_env().unwrap_err(), "OPENAI_API_KEY"),
        ] {
            assert!(error.to_string().contains(key));
        }
    }
}
