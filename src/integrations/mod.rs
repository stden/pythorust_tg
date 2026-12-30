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
pub mod http;
pub mod ollama;
pub mod openai;
pub mod yandex_tts;

pub use claude::ClaudeClient;
pub use gemini::GeminiClient;
pub use ollama::OllamaClient;
pub use openai::OpenAIClient;
pub use yandex_tts::YandexTTSClient;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::isolated;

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
