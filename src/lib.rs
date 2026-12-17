//! Telegram Chat Reader & Auto-responder Library
//!
//! This library provides tools to:
//! - Read and export Telegram chat messages to markdown files
//! - Track message reactions and engagement metrics
//! - Automatically respond to messages using AI (OpenAI integration)
//! - Manage multiple chat configurations and sessions
//! - Store messages in vector database for semantic search
//! - Build relationship graphs in Neo4j for analysis
//! - A/B testing and bot analytics
//! - N8N monitoring and backup
//! - Python bindings via PyO3 for MCP server integration

pub mod analysis;
pub mod analytics;
pub mod chat;
pub mod config;
pub mod date_utils;
pub mod env_file;
pub mod error;
pub mod export;
pub mod file_utils;
mod history;
pub mod integrations;
pub mod lightrag;
pub mod linear;
pub mod metrics;
pub mod n8n;
pub mod prompts;
pub mod python;
pub mod rate_limit;
pub mod reactions;
pub mod retry;
pub mod secrets;
pub mod session;
pub mod text_utils;
pub mod timecode;

// Re-export common types
pub use config::{ChatEntity, Config, KNOWN_SENDERS};
pub use error::{Error, Result};
pub use integrations::{ClaudeClient, GeminiClient, OllamaClient, OpenAIClient, YandexTTSClient};
pub use prompts::{load_prompt, Prompt};
pub use session::{check_session_exists, get_client, SessionLock};

// Re-export dependencies for binaries that need them
pub use grammers_client;
pub use mysql_async;

// Commands module uses re-exported types, so it must be declared after the re-exports
pub mod commands;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_public_modules_accessible() {
        // Verify all public modules are accessible
        let _ = config::SESSION_NAME;
        let _ = error::Error::SessionLocked;
        let _ = prompts::Prompt::Calculator;
    }

    #[test]
    fn test_config_re_exports() {
        let entity = ChatEntity::channel(12345);
        assert!(matches!(entity, ChatEntity::Channel(12345)));

        let _ = Config::new();
        let _ = &*KNOWN_SENDERS;
    }

    #[test]
    fn test_error_re_exports() {
        let err = Error::Unknown("test".to_string());
        assert!(err.to_string().contains("Unknown"));

        fn returns_result() -> Result<i32> {
            Ok(42)
        }
        assert_eq!(returns_result().unwrap(), 42);
    }

    #[test]
    fn test_prompt_re_exports() {
        let prompt = Prompt::Calculator;
        assert_eq!(prompt.filename(), "calculator.md");

        // load_prompt is re-exported
        let _ = load_prompt;
    }

    #[test]
    fn test_session_re_exports() {
        // These are re-exported from session module
        let _ = check_session_exists;
        let _ = get_client;
        let _ = SessionLock::acquire; // Method exists
    }

    #[test]
    fn test_client_re_exports_are_the_expected_types() {
        use std::any::TypeId;
        assert_eq!(
            TypeId::of::<OpenAIClient>(),
            TypeId::of::<integrations::OpenAIClient>()
        );
        assert_eq!(
            TypeId::of::<GeminiClient>(),
            TypeId::of::<integrations::GeminiClient>()
        );
        assert_eq!(
            TypeId::of::<OllamaClient>(),
            TypeId::of::<integrations::OllamaClient>()
        );
        assert_eq!(
            TypeId::of::<ClaudeClient>(),
            TypeId::of::<integrations::ClaudeClient>()
        );
        assert_eq!(
            TypeId::of::<YandexTTSClient>(),
            TypeId::of::<integrations::YandexTTSClient>()
        );
        assert_eq!(
            TypeId::of::<grammers_client::Client>(),
            TypeId::of::<::grammers_client::Client>()
        );
        assert_eq!(
            TypeId::of::<mysql_async::Pool>(),
            TypeId::of::<::mysql_async::Pool>()
        );
    }
}
