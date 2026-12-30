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

pub use telegram_core::{domain, text};
pub mod analysis;
pub mod analytics;
pub mod bot_api;
pub mod chat;
pub mod config;
pub mod date_utils;
pub mod env_file;
pub mod error;
pub mod export;
pub mod file_utils;
pub mod history;
pub mod integrations;
pub mod lightrag;
pub mod linear;
pub mod metrics;
pub mod n8n;
pub mod operations;
pub use telegram_queue as queue;
pub mod prompts;
#[cfg(feature = "python")]
pub mod python;
pub mod rate_limit;
pub mod reactions;
pub mod retry;
pub mod runtime;
pub mod secrets;
pub mod session;
pub mod text_limits;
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
pub(crate) mod test_support;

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

    // The compiler checks each re-export: the test does not compile if a name
    // does not resolve to the expected type.
    #[test]
    fn test_integration_clients_re_exported() {
        let _: Option<OpenAIClient> = None;
        let _: Option<GeminiClient> = None;
        let _: Option<OllamaClient> = None;
        let _: Option<ClaudeClient> = None;
        let _: Option<YandexTTSClient> = None;
    }

    #[test]
    fn test_grammers_client_re_export() {
        // Binaries reach grammers through the crate root.
        let _: Option<crate::grammers_client::Client> = None;
    }

    #[test]
    fn test_mysql_async_re_export() {
        // Binaries reach mysql_async through the crate root.
        let _: Option<crate::mysql_async::Pool> = None;
    }
}
