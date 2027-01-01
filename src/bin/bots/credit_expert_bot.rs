//! Credit Expert Bot (Rust)
//!
//! Telegram bankruptcy consultant bot with MySQL logging.
//! Rewritten from the Python version `credit_expert_bot.py`.

use anyhow::{Context, Result};
use dotenvy::dotenv;
use regex::Regex;
use telegram_reader::integrations::OpenAIClient;
use telegram_reader::mysql_async::Pool;
use telegram_reader::{
    bot_api,
    history::{migrate, History},
};

use teloxide::prelude::*;

use tracing::info;

const BOT_NAME: &str = "credit_expert_bot";

const CREDIT_EXPERT_SYSTEM_PROMPT: &str = include_str!("../../../prompts/credit_expert_bot.md");

/// Remove emoji from text.
fn strip_emoji(text: &str) -> String {
    let emoji_regex = Regex::new(
        r"[\x{1f600}-\x{1f64f}\x{1f300}-\x{1f5ff}\x{1f680}-\x{1f6ff}\x{1f1e0}-\x{1f1ff}\x{2702}-\x{27b0}\x{24c2}-\x{1f251}\x{1f900}-\x{1f9ff}\x{1fa00}-\x{1fa6f}\x{1fa70}-\x{1faff}\x{2600}-\x{26ff}\x{2700}-\x{27bf}]+"
    ).unwrap();
    emoji_regex.replace_all(text, "").to_string()
}

/// Check if text looks like a valid name.
fn is_valid_name(name: &str) -> bool {
    let name = name.trim();
    if name.len() < 2 || name.len() > 30 {
        return false;
    }

    let name_regex = Regex::new(r"^[А-Яа-яЁёA-Za-z][А-Яа-яЁёA-Za-z\-\s]{1,30}$").unwrap();
    if !name_regex.is_match(name) {
        return false;
    }

    let non_names = [
        "привет",
        "здравствуй",
        "добрый",
        "вечер",
        "день",
        "утро",
        "да",
        "нет",
        "ок",
        "окей",
        "хорошо",
        "ладно",
        "понял",
        "спасибо",
        "пожалуйста",
        "извини",
        "простите",
    ];

    !non_names.contains(&name.to_lowercase().as_str())
}

fn build_mysql_url() -> String {
    let host = std::env::var("MYSQL_HOST").unwrap_or_else(|_| "localhost".to_string());
    let port = std::env::var("MYSQL_PORT").unwrap_or_else(|_| "3306".to_string());
    let database = std::env::var("MYSQL_DATABASE").unwrap_or_else(|_| "pythorust_tg".to_string());
    let user = std::env::var("MYSQL_USER").unwrap_or_else(|_| "pythorust_tg".to_string());
    let password = std::env::var("MYSQL_PASSWORD").unwrap_or_default();

    format!(
        "mysql://{}:{}@{}:{}/{}",
        user, password, host, port, database
    )
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let token = std::env::var("CREDIT_EXPERT_BOT_TOKEN")
        .context("CREDIT_EXPERT_BOT_TOKEN not set in environment (.env)")?;

    // Initialize MySQL pool
    let pool = Pool::new(build_mysql_url().as_str());

    // Initialize OpenAI client
    let ai = OpenAIClient::from_env()?;

    migrate(&pool).await?;
    let db = History {
        pool,
        name: BOT_NAME,
    };
    info!("Starting Credit Expert Bot...");
    let state = AppState::new(db, ai)?;
    bot_api::serve(Bot::new(token), BOT_NAME, |job, bot, account, msg| {
        let state = &state;
        async move { state.handle(&job, &bot, account, &msg).await }
    })
    .await
}

struct AppState {
    db: History,
    ai: OpenAIClient,
}
impl AppState {
    fn new(db: History, ai: OpenAIClient) -> Result<Self> {
        Ok(Self { db, ai })
    }
    async fn handle(
        &self,
        job: &telegram_reader::queue::Job,
        bot: &Bot,
        account: i64,
        msg: &Message,
    ) -> Result<()> {
        let text = msg.text().context("missing text")?.trim();
        let turn = bot_api::begin(&self.db, account, msg).await?;
        let reply = job
            .prepare(async {
                if text == "/start" {
                    return Ok(
                        "Добрый день. Я кредитный эксперт. Как могу к вам обращаться?".into(),
                    );
                }
                let history = turn.history().await?;
                let is_name_expected = history.len() <= 2;
                let current_msg = if is_name_expected && !is_valid_name(text) {
                    format!(
                        "{}\n[СИСТЕМА: Это не похоже на имя. Переспроси имя клиента вежливо.]",
                        text
                    )
                } else {
                    text.to_string()
                };

                let model = "gpt-4o-mini";
                let messages = turn
                    .messages(model, CREDIT_EXPERT_SYSTEM_PROMPT, &current_msg, history)
                    .await?;
                let raw = self.ai.queued_completion(messages, model, 0.7, 500).await?;
                let cleaned = strip_emoji(&raw);
                let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
                let reply = Regex::new(r" ([.,!?])")?
                    .replace_all(&cleaned, "$1")
                    .into_owned();
                anyhow::ensure!(!reply.is_empty(), "empty credit reply");
                Ok(reply)
            })
            .await?;
        bot_api::deliver(job, bot, msg, &turn, &[&reply], false).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn source_text_does_not_contain_personal_markers() {
        let source = include_str!("credit_expert_bot.rs");
        let banned = [
            ["Дар", "ья"].concat(),
            ["D", "aria"].concat(),
            ["D", "asha"].concat(),
        ];

        for marker in banned {
            assert!(!source.contains(&marker), "found marker: {marker}");
        }
    }
}

#[cfg(test)]
mod history_contract;
