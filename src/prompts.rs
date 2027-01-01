//! System prompt loader from files.
//!
//! Prompts are stored in the project root `prompts/` directory.

use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// Available prompts.
#[derive(Debug, Clone, Copy)]
pub enum Prompt {
    /// Sales agent (SPIN, AIDA).
    SalesAgent,
    /// Calculator: numbers only.
    Calculator,
    /// Friendly AI assistant.
    FriendlyAI,
    /// Chat moderator.
    Moderator,
    /// Digest generator.
    Digest,
    /// CRM data parser.
    CrmParser,
}

impl Prompt {
    /// Prompt filename (Markdown).
    pub fn filename(&self) -> &'static str {
        match self {
            Prompt::SalesAgent => "sales_agent.md",
            Prompt::Calculator => "calculator.md",
            Prompt::FriendlyAI => "friendly_ai.md",
            Prompt::Moderator => "moderator.md",
            Prompt::Digest => "digest.md",
            Prompt::CrmParser => "crm_parser.md",
        }
    }

    /// Load the prompt from a file.
    pub fn load(&self) -> Result<String> {
        load_prompt(self.filename())
    }
}

/// Load a prompt by filename.
pub fn load_prompt(filename: &str) -> Result<String> {
    let path = prompts_dir().join(filename);
    std::fs::read_to_string(&path).map_err(|e| {
        Error::InvalidArgument(format!("Не удалось загрузить промпт {}: {}", filename, e))
    })
}

/// Path to the prompts directory.
pub fn prompts_dir() -> PathBuf {
    // Look for prompts/ relative to the current directory or parent directories.
    prompts_dir_from(Path::new(""))
}

/// First existing `prompts/` under `base` or its two parents, else `base/prompts`.
fn prompts_dir_from(base: &Path) -> PathBuf {
    ["prompts", "../prompts", "../../prompts"]
        .map(|dir| base.join(dir))
        .into_iter()
        .find(|path| path.exists())
        .unwrap_or_else(|| base.join("prompts"))
}

/// List all available prompts.
pub fn list_prompts() -> Vec<Prompt> {
    vec![
        Prompt::SalesAgent,
        Prompt::Calculator,
        Prompt::FriendlyAI,
        Prompt::Moderator,
        Prompt::Digest,
        Prompt::CrmParser,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prompt_filenames() {
        assert_eq!(Prompt::SalesAgent.filename(), "sales_agent.md");
        assert_eq!(Prompt::Moderator.filename(), "moderator.md");
    }

    #[test]
    fn test_list_prompts() {
        let prompts = list_prompts();
        assert_eq!(prompts.len(), 6);
    }

    #[test]
    fn test_all_prompt_filenames_are_md() {
        for prompt in list_prompts() {
            assert!(
                prompt.filename().ends_with(".md"),
                "Prompt {:?} should have .md extension",
                prompt
            );
        }
    }

    #[test]
    fn test_calculator_filename() {
        assert_eq!(Prompt::Calculator.filename(), "calculator.md");
    }

    #[test]
    fn test_friendly_ai_filename() {
        assert_eq!(Prompt::FriendlyAI.filename(), "friendly_ai.md");
    }

    #[test]
    fn test_digest_filename() {
        assert_eq!(Prompt::Digest.filename(), "digest.md");
    }

    #[test]
    fn test_crm_parser_filename() {
        assert_eq!(Prompt::CrmParser.filename(), "crm_parser.md");
    }

    #[test]
    fn test_prompts_dir_returns_path() {
        let dir = prompts_dir();
        // Should return some path, even if fallback
        assert!(!dir.as_os_str().is_empty());
    }

    #[test]
    fn test_prompts_dir_fallback_and_nearest_directory_precedence() -> Result<()> {
        if !crate::test_support::isolated(&[]) {
            return Ok(());
        }
        std::fs::create_dir_all("project/src/bin")?;
        std::env::set_current_dir("project/src/bin")?;
        assert_eq!(prompts_dir(), PathBuf::from("prompts"));
        assert!(Prompt::Calculator.load().is_err());
        for dir in ["../../prompts", "../prompts", "prompts"] {
            std::fs::create_dir(dir)?;
            std::fs::write(PathBuf::from(dir).join("calculator.md"), dir)?;
            assert_eq!(Prompt::Calculator.load()?, dir);
        }
        Ok(())
    }

    #[test]
    fn test_prompts_dir_from_prefers_nearest_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().join("a").join("b");
        std::fs::create_dir_all(base.join("prompts")).expect("create prompts");
        std::fs::create_dir_all(temp.path().join("prompts")).expect("create outer prompts");

        assert_eq!(prompts_dir_from(&base), base.join("prompts"));
    }

    #[test]
    fn test_prompts_dir_from_searches_two_parents() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().join("a").join("b");
        std::fs::create_dir_all(&base).expect("create base");
        std::fs::create_dir_all(temp.path().join("prompts")).expect("create prompts");

        assert_eq!(prompts_dir_from(&base), base.join("../../prompts"));
    }

    #[test]
    fn test_prompts_dir_from_falls_back_when_missing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().join("a").join("b");
        std::fs::create_dir_all(&base).expect("create base");

        assert_eq!(prompts_dir_from(&base), base.join("prompts"));
    }

    #[test]
    fn test_prompts_dir_relative_to_current_directory() {
        // Without a base the candidates stay relative, as before.
        assert!(prompts_dir().is_relative());
    }

    #[test]
    fn test_load_prompt_nonexistent_file() {
        let result = load_prompt("nonexistent_file_12345.md");
        assert!(result.is_err());
    }

    #[test]
    fn test_prompt_clone() {
        let prompt = Prompt::SalesAgent;
        let cloned = prompt;
        assert_eq!(prompt.filename(), cloned.filename());
    }

    #[test]
    fn test_prompt_debug() {
        let prompt = Prompt::Calculator;
        let debug_str = format!("{:?}", prompt);
        assert!(debug_str.contains("Calculator"));
    }

    #[test]
    fn test_list_prompts_contains_all_variants() {
        let prompts = list_prompts();
        let filenames: Vec<&str> = prompts.iter().map(|p| p.filename()).collect();

        assert!(filenames.contains(&"sales_agent.md"));
        assert!(filenames.contains(&"calculator.md"));
        assert!(filenames.contains(&"friendly_ai.md"));
        assert!(filenames.contains(&"moderator.md"));
        assert!(filenames.contains(&"digest.md"));
        assert!(filenames.contains(&"crm_parser.md"));
    }
}
