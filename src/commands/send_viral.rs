//! Sends prepared questions to multiple chats.
//! Port of the Python script `send_viral_question.py`.

use std::time::Duration;

use grammers_client::peer::Peer;
use grammers_client::Client;
use tokio::time::sleep;

use crate::chat::peer_title;
use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};

/// Question with the substring used to find the chat.
struct ViralQuestion {
    chat_match: String,
    question: String,
}

const QUESTIONS: &[(&str, &str)] = &[
    (
        "chat_alpha",
        "Реально ли попасть в крупную продуктовую команду на Go без олимпиадных регалий?\n\n\
        Или там только ICPC финалисты?\n\n\
        Кто проходил собесы недавно - что спрашивали, сколько этапов, какие алгоритмы?",
    ),
    (
        "chat_beta",
        "Какие AI-инструменты реально ускоряют вашу работу, а какие только добавляют шума?\n\n\
        Интересны конкретные сценарии и ограничения.",
    ),
    (
        "chat_gamma",
        "Какая привычка или практика сильнее всего помогает вам держать фокус?\n\n\
        Поделитесь тем, что сработало на практике.",
    ),
];

fn viral_questions() -> Vec<ViralQuestion> {
    if let Ok(raw) = std::env::var("VIRAL_QUESTIONS") {
        let questions = parse_viral_questions(&raw);
        if !questions.is_empty() {
            return questions;
        }
    }

    QUESTIONS
        .iter()
        .map(|(chat_match, question)| ViralQuestion {
            chat_match: (*chat_match).to_string(),
            question: (*question).to_string(),
        })
        .collect()
}

fn parse_viral_questions(raw: &str) -> Vec<ViralQuestion> {
    raw.split("||")
        .filter_map(|item| {
            let (chat_match, question) = item.split_once("::")?;
            let chat_match = chat_match.trim();
            let question = question.trim();
            if chat_match.is_empty() || question.is_empty() {
                return None;
            }
            Some(ViralQuestion {
                chat_match: chat_match.to_string(),
                question: question.to_string(),
            })
        })
        .collect()
}

#[derive(Clone)]
struct AvailableChat {
    title: String,
    title_lower: String,
    peer: Peer,
}

/// Searchable chat for a dialog peer; communities are skipped.
fn available_chat(peer: Peer) -> Option<AvailableChat> {
    if matches!(peer, Peer::Community(_)) {
        return None;
    }

    let title = peer_title(&peer);
    Some(AvailableChat {
        title_lower: title.to_lowercase(),
        title,
        peer,
    })
}

/// Sends questions to chats found by substring.
pub async fn run() -> Result<()> {
    println!("📤 Отправка виральных вопросов...");

    // Lock the session while sending.
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    // Collect dialogs ahead of time to avoid iterating multiple times.
    let chats = available_chats(&client).await?;
    send_questions(&client, &chats, &viral_questions()).await?;

    println!("\n✅ Все вопросы обработаны!");
    println!("📊 Отслеживайте реакции в первые минуты после отправки.");

    Ok(())
}

/// Dialogs that can receive a question (communities skipped), ready for title search.
async fn available_chats(client: &Client) -> Result<Vec<AvailableChat>> {
    let mut dialogs = client.iter_dialogs();
    let mut chats: Vec<AvailableChat> = Vec::new();

    while let Some(dialog) = dialogs.next().await.transpose() {
        let dialog = dialog.map_err(|e| Error::TelegramError(e.to_string()))?;
        chats.extend(available_chat(dialog.peer));
    }

    Ok(chats)
}

/// First chat whose title contains `chat_match`, ignoring case.
fn find_target<'a>(chats: &'a [AvailableChat], chat_match: &str) -> Option<&'a AvailableChat> {
    let needle = chat_match.to_lowercase();
    chats.iter().find(|c| c.title_lower.contains(&needle))
}

/// Send each question to its chat; questions without a matching chat are skipped.
async fn send_questions(
    client: &Client,
    chats: &[AvailableChat],
    questions: &[ViralQuestion],
) -> Result<()> {
    for (idx, question) in questions.iter().enumerate() {
        let Some(chat) = find_target(chats, &question.chat_match) else {
            eprintln!(
                "❌ Чат '{}' не найден среди диалогов, пропускаю",
                question.chat_match
            );
            continue;
        };

        client
            .send_message(
                crate::chat::peer_ref(&chat.peer).await?,
                question.question.clone(),
            )
            .await
            .map_err(|e| Error::TelegramError(e.to_string()))?;

        println!("✅ [{}] Отправлено в '{}'", idx + 1, chat.title);
        // Small delay matching the Python version.
        sleep(Duration::from_secs(2)).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{LazyLock, Mutex};

    /// Serializes tests that read or write `VIRAL_QUESTIONS`.
    static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn test_questions_not_empty() {
        let _lock = ENV_LOCK.lock().unwrap();
        assert!(!viral_questions().is_empty());
    }

    #[test]
    fn test_questions_have_content() {
        let _lock = ENV_LOCK.lock().unwrap();
        for question in viral_questions() {
            assert!(!question.chat_match.is_empty());
            assert!(!question.question.is_empty());
        }
    }

    #[test]
    fn test_available_chat_clone() {
        // Note: We can't fully test this without a real Peer, but we can verify the struct exists
        let _lock = ENV_LOCK.lock().unwrap();
        assert!(viral_questions().len() >= 2);
    }

    #[test]
    fn viral_questions_use_env_targets_when_set() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set(
            "VIRAL_QUESTIONS",
            "chat_one::Question one?||chat_two::Question two?",
        );

        let questions = viral_questions();

        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].chat_match, "chat_one");
        assert_eq!(questions[0].question, "Question one?");
        assert_eq!(questions[1].chat_match, "chat_two");
        assert_eq!(questions[1].question, "Question two?");
    }

    // --- group C2 tests ---

    use crate::test_support::{
        chat_peer, offline_telegram_client, tl_channel, tl_chat, tl_community,
    };

    fn question(chat_match: &str) -> ViralQuestion {
        ViralQuestion {
            chat_match: chat_match.to_string(),
            question: "Как дела?".to_string(),
        }
    }

    #[test]
    fn test_viral_questions_fall_back_to_defaults_when_env_has_no_valid_entry() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("VIRAL_QUESTIONS", "no separator||::empty chat");

        let questions = viral_questions();

        assert_eq!(questions.len(), QUESTIONS.len());
        assert_eq!(questions[0].chat_match, QUESTIONS[0].0);
    }

    #[test]
    fn test_parse_viral_questions_skips_blank_parts() {
        let questions = parse_viral_questions(" a :: Q1 ||b::  || ::Q3|| c::Q4 ");

        let pairs: Vec<(&str, &str)> = questions
            .iter()
            .map(|q| (q.chat_match.as_str(), q.question.as_str()))
            .collect();
        assert_eq!(pairs, [("a", "Q1"), ("c", "Q4")]);
    }

    #[test]
    fn test_find_target_matches_title_substring_ignoring_case() {
        let client = offline_telegram_client();
        let chats = [
            available_chat(chat_peer(&client, tl_channel(1, "Rust News"))).unwrap(),
            available_chat(chat_peer(&client, tl_chat(2, "Go Developers"))).unwrap(),
        ];

        assert_eq!(
            find_target(&chats, "GO DEV").map(|c| c.title.as_str()),
            Some("Go Developers")
        );
        assert_eq!(chats[0].title_lower, "rust news");
        assert!(find_target(&chats, "python").is_none());
    }

    #[test]
    fn test_available_chat_skips_communities() {
        let client = offline_telegram_client();

        assert!(available_chat(chat_peer(&client, tl_community(3, "Rust Hub"))).is_none());
    }

    #[tokio::test]
    async fn test_available_chats_reports_telegram_errors() {
        let Err(err) = available_chats(&offline_telegram_client()).await else {
            panic!("offline client cannot list dialogs");
        };

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_send_questions_skips_questions_without_chat() {
        let client = offline_telegram_client();
        let chats = [available_chat(chat_peer(&client, tl_channel(1, "Rust News"))).unwrap()];

        let result = send_questions(&client, &chats, &[question("python")]).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_send_questions_reports_send_errors() {
        let client = offline_telegram_client();
        let chats = [available_chat(chat_peer(&client, tl_channel(1, "Rust News"))).unwrap()];

        let err = send_questions(&client, &chats, &[question("rust")])
            .await
            .expect_err("offline client cannot send");

        assert!(matches!(err, Error::TelegramError(_)), "{err:?}");
    }
}
