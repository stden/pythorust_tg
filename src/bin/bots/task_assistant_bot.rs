//! Task Assistant Telegram Bot for task automation.
//!
//! Features:
//! - N8N monitoring and management
//! - Backup creation and viewing
//! - AI consultations
//! - Server monitoring
//!
//! Usage:
//!   TASK_ASSISTANT_BOT_TOKEN=... ALLOWED_USERS=<id>[,<id>...] cargo run --bin task_assistant_bot
//!
//! Every handler checks `ALLOWED_USERS` before it does anything. The bot does not start
//! unless that variable lists at least one valid Telegram user id.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local};
use dotenvy::dotenv;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use teloxide::dispatching::UpdateFilterExt;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
use tracing::{error, info};

use telegram_reader::integrations::openai::{ChatMessage, OpenAIClient};
use telegram_reader::operator_access::OperatorAllowlist;
use telegram_reader::restart_registry::RestartRegistry;
use telegram_reader::subprocess::{run_bounded, run_bounded_in, CommandOutput, RunLimits};
use telegram_reader::text_limits::{split_utf16, truncate_chars, TELEGRAM_MESSAGE_LIMIT};

/// Environment variable with the comma-separated Telegram user ids allowed to use the bot.
const ALLOWED_USERS_ENV: &str = "ALLOWED_USERS";
/// Names under which the restart and the backup are registered, so each cannot overlap itself.
const RESTART_LOCK: &str = "n8n-restart";
const BACKUP_LOCK: &str = "n8n-backup";
/// Deadlines for the external commands. A command past its deadline is killed.
const RESTART_DEADLINE: Duration = Duration::from_secs(120);
const BACKUP_DEADLINE: Duration = Duration::from_secs(1800);
const METRIC_DEADLINE: Duration = Duration::from_secs(10);
/// Output kept per command stream, and characters kept from a failure text.
const COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
const FAILURE_TEXT_CHARS: usize = 1000;

/// Fixed shell pipelines for the server metrics. None of them takes user input.
const CPU_METRIC_CMD: &str =
    r#"top -bn1 | grep 'Cpu(s)' | sed 's/.*, *\([0-9.]*\)%* id.*/\1/' | awk '{print 100 - $1}'"#;
const MEMORY_METRIC_CMD: &str = "free | grep Mem | awk '{print ($3/$2) * 100.0}'";
const DISK_METRIC_CMD: &str = "df -h / | tail -1 | awk '{print $5}' | sed 's/%//'";

/// Check N8N health. The certificate is verified, so an N8N behind a self-signed
/// certificate reports as unavailable with the TLS error instead of being trusted.
async fn check_n8n_health() -> (String, Option<u16>, Option<String>) {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(client) => client,
        Err(e) => return ("❌ Недоступен".to_string(), None, Some(e.to_string())),
    };

    let n8n_url = env::var("N8N_URL").unwrap_or_else(|_| "http://localhost:5678".to_string());
    match client
        .get(format!("{}/healthz", n8n_url.trim_end_matches('/')))
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let status_text = if status == 200 {
                "✅ Работает".to_string()
            } else {
                "❌ Ошибка".to_string()
            };
            (status_text, Some(status), None)
        }
        Err(e) => ("❌ Недоступен".to_string(), None, Some(e.to_string())),
    }
}

fn restart_command() -> Vec<String> {
    env::var("N8N_RESTART_COMMAND")
        .unwrap_or_else(|_| "systemctl restart n8n".to_string())
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn backup_dir() -> PathBuf {
    PathBuf::from(env::var("BACKUP_DIR").unwrap_or_else(|_| "/srv/backups/n8n".to_string()))
}

/// What to show for a command that did not succeed: its stderr, or its exit status
/// when it printed nothing to stderr.
fn failure_text(output: &CommandOutput) -> String {
    let stderr = output.stderr.trim();
    if stderr.is_empty() {
        return match output.exit_code {
            Some(code) => format!("команда завершилась с кодом {code}"),
            None => "команда завершилась сигналом".to_string(),
        };
    }
    truncate_chars(stderr, FAILURE_TEXT_CHARS).to_string()
}

/// Restart N8N service. The restart command runs without a shell and under a deadline.
async fn restart_n8n_service() -> (bool, Option<String>) {
    let parts = restart_command();
    let Some((program, args)) = parts.split_first() else {
        return (false, Some("N8N_RESTART_COMMAND is empty".to_string()));
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let limits = RunLimits {
        deadline: RESTART_DEADLINE,
        max_output_bytes: COMMAND_OUTPUT_BYTES,
    };

    match run_bounded(program, &args, limits).await {
        Ok(output) if output.exit_code == Some(0) => {
            // Wait and check health
            tokio::time::sleep(Duration::from_secs(5)).await;
            let (status, _, _) = check_n8n_health().await;
            (true, Some(status))
        }
        Ok(output) => (false, Some(failure_text(&output))),
        Err(e) => (false, Some(e.to_string())),
    }
}

/// Create N8N backup using Rust binary, run from `PROJECT_ROOT`, under a deadline.
async fn create_n8n_backup() -> (bool, Option<String>) {
    let project_root = env::var("PROJECT_ROOT").unwrap_or_else(|_| ".".to_string());
    let backup_bin = format!("{}/target/release/n8n_backup", project_root);

    // Try release binary first, then debug
    let bin_path = if Path::new(&backup_bin).exists() {
        backup_bin
    } else {
        format!("{}/target/debug/n8n_backup", project_root)
    };

    let limits = RunLimits {
        deadline: BACKUP_DEADLINE,
        max_output_bytes: COMMAND_OUTPUT_BYTES,
    };
    match run_bounded_in(
        &bin_path,
        &["backup"],
        Some(Path::new(&project_root)),
        limits,
    )
    .await
    {
        Ok(output) if output.exit_code == Some(0) => (true, Some(output.stdout)),
        Ok(output) => (false, Some(failure_text(&output))),
        Err(e) => (false, Some(format!("Не удалось выполнить бэкап: {e}"))),
    }
}

/// Backup info.
struct BackupInfo {
    name: String,
    size_mb: f64,
    date: String,
}

/// List N8N backups.
async fn list_n8n_backups() -> Vec<BackupInfo> {
    let backup_dir = backup_dir();
    if !backup_dir.exists() {
        return Vec::new();
    }

    let mut backups: Vec<BackupInfo> = Vec::new();

    if let Ok(entries) = std::fs::read_dir(backup_dir) {
        let mut files: Vec<_> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.path()
                    .file_name()
                    .map(|n| n.to_string_lossy().starts_with("n8n_backup_"))
                    .unwrap_or(false)
            })
            .collect();

        // Sort by modification time (newest first)
        files.sort_by(|a, b| {
            let time_a = a.metadata().and_then(|m| m.modified()).ok();
            let time_b = b.metadata().and_then(|m| m.modified()).ok();
            time_b.cmp(&time_a)
        });

        for entry in files.into_iter().take(10) {
            if let Ok(meta) = entry.metadata() {
                let size_mb = meta.len() as f64 / (1024.0 * 1024.0);
                let mtime = meta.modified().ok().map(|t| {
                    let dt: DateTime<Local> = t.into();
                    dt.format("%d.%m.%Y %H:%M").to_string()
                });

                backups.push(BackupInfo {
                    name: entry.file_name().to_string_lossy().to_string(),
                    size_mb,
                    date: mtime.unwrap_or_else(|| "N/A".to_string()),
                });
            }
        }
    }

    backups
}

/// Server status metrics, in percent.
struct ServerStatus {
    cpu: f64,
    memory: f64,
    disk: f64,
}

/// Parses one finite number from command output.
fn parse_metric(text: &str) -> Result<f64> {
    let trimmed = text.trim();
    let value: f64 = trimmed
        .parse()
        .with_context(|| format!("not a number: {trimmed:?}"))?;
    if !value.is_finite() {
        bail!("not a finite number: {value}");
    }
    Ok(value)
}

/// Runs one fixed metric command. A failed command or an unreadable value is an error,
/// never a zero reading.
async fn read_metric(command: &str, name: &str) -> Result<f64> {
    let limits = RunLimits {
        deadline: METRIC_DEADLINE,
        max_output_bytes: COMMAND_OUTPUT_BYTES,
    };
    let output = run_bounded("sh", &["-c", command], limits)
        .await
        .with_context(|| format!("{name}: command did not run"))?;
    if output.exit_code != Some(0) {
        bail!("{name}: command failed: {}", failure_text(&output));
    }
    parse_metric(&output.stdout).with_context(|| format!("{name}: unreadable value"))
}

/// Get server status. If any metric cannot be read, the whole status is an error.
async fn get_server_status() -> Result<ServerStatus> {
    Ok(ServerStatus {
        cpu: read_metric(CPU_METRIC_CMD, "CPU").await?,
        memory: read_metric(MEMORY_METRIC_CMD, "RAM").await?,
        disk: read_metric(DISK_METRIC_CMD, "disk").await?,
    })
}

/// Traffic-light marker for a usage percentage.
fn level_emoji(percent: f64) -> &'static str {
    if percent < 70.0 {
        "🟢"
    } else if percent < 90.0 {
        "🟡"
    } else {
        "🔴"
    }
}

/// Build main keyboard.
fn main_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            "🔍 Проверить N8N",
            "check_n8n",
        )],
        vec![InlineKeyboardButton::callback(
            "🔄 Перезапустить N8N",
            "restart_n8n",
        )],
        vec![InlineKeyboardButton::callback(
            "💾 Создать бэкап",
            "create_backup",
        )],
        vec![InlineKeyboardButton::callback(
            "📋 Список бэкапов",
            "list_backups",
        )],
        vec![InlineKeyboardButton::callback(
            "🤖 ИИ-консультант",
            "ai_consultant",
        )],
        vec![InlineKeyboardButton::callback(
            "📊 Статус серверов",
            "server_status",
        )],
    ])
}

/// Application state shared by every handler.
#[derive(Clone)]
struct AppState {
    ai: Arc<OpenAIClient>,
    allowlist: Arc<OperatorAllowlist>,
    restarts: Arc<RestartRegistry>,
}

/// Sends `text` as one or more messages, each within Telegram's length limit.
async fn send_reply(bot: &Bot, chat_id: ChatId, text: &str) -> Result<()> {
    let parts = split_utf16(text, TELEGRAM_MESSAGE_LIMIT);
    if parts.is_empty() {
        bot.send_message(chat_id, "⚠️ Пустой ответ").await?;
    }
    for part in parts {
        bot.send_message(chat_id, part).await?;
    }
    Ok(())
}

/// Handle /start command.
async fn handle_start(bot: Bot, msg: Message, state: AppState) -> Result<()> {
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);

    if !state.allowlist.allows(user_id) {
        bot.send_message(msg.chat.id, "❌ Доступ запрещён").await?;
        return Ok(());
    }

    let text = "👋 Привет! Я твой помощник по автоматизации.\n\n\
                Могу помочь с:\n\
                • Мониторинг и управление N8N\n\
                • Бэкапы конфигураций\n\
                • ИИ-консультации по проектам\n\
                • Проверка статуса серверов\n\n\
                Выбери действие:";

    bot.send_message(msg.chat.id, text)
        .reply_markup(main_keyboard())
        .await?;

    Ok(())
}

/// Handle callback queries. Authorization runs before any side effect.
async fn handle_callback(bot: Bot, q: CallbackQuery, state: AppState) -> Result<()> {
    let data = q.data.as_deref().unwrap_or("");
    let user_id = q.from.id.0 as i64;

    if !state.allowlist.allows(user_id) {
        bot.answer_callback_query(q.id.clone())
            .text("❌ Доступ запрещён")
            .await?;
        return Ok(());
    }

    let chat_id = q.message.as_ref().map(|m| m.chat().id);

    match data {
        "check_n8n" => {
            bot.answer_callback_query(q.id.clone())
                .text("Проверяю N8N...")
                .await?;

            let (status, code, error) = check_n8n_health().await;
            let text = format!(
                "N8N Health Check\n\n\
                 Статус: {}\n\
                 HTTP Code: {}\n\
                 Ошибка: {}",
                status,
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "N/A".to_string()),
                error.unwrap_or_else(|| "Нет".to_string())
            );

            if let Some(id) = chat_id {
                send_reply(&bot, id, &text).await?;
            }
        }

        "restart_n8n" => {
            let Some(_ticket) = state.restarts.try_begin(RESTART_LOCK) else {
                bot.answer_callback_query(q.id.clone())
                    .text("Перезапуск уже выполняется")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Перезапускаю N8N...")
                .await?;

            let (success, info) = restart_n8n_service().await;
            let text = if success {
                format!("✅ N8N перезапущен\n\nСтатус: {}", info.unwrap_or_default())
            } else {
                format!(
                    "❌ Ошибка перезапуска\n\nОшибка: {}",
                    info.unwrap_or_default()
                )
            };

            if let Some(id) = chat_id {
                send_reply(&bot, id, &text).await?;
            }
        }

        "create_backup" => {
            let Some(_ticket) = state.restarts.try_begin(BACKUP_LOCK) else {
                bot.answer_callback_query(q.id.clone())
                    .text("Бэкап уже создаётся")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Создаю бэкап...")
                .await?;

            let (success, info) = create_n8n_backup().await;
            let text = if success {
                "✅ Бэкап создан успешно".to_string()
            } else {
                format!("❌ Ошибка: {}", info.unwrap_or_default())
            };

            if let Some(id) = chat_id {
                send_reply(&bot, id, &text).await?;
            }
        }

        "list_backups" => {
            bot.answer_callback_query(q.id.clone())
                .text("Получаю список бэкапов...")
                .await?;

            let backups = list_n8n_backups().await;
            let text = if backups.is_empty() {
                "📋 Бэкапы не найдены".to_string()
            } else {
                let mut text = "📋 Последние бэкапы N8N:\n\n".to_string();
                for backup in backups {
                    text.push_str(&format!(
                        "• {}\n  {} ({:.1} MB)\n\n",
                        backup.name, backup.date, backup.size_mb
                    ));
                }
                text
            };

            if let Some(id) = chat_id {
                send_reply(&bot, id, &text).await?;
            }
        }

        "ai_consultant" => {
            bot.answer_callback_query(q.id.clone()).await?;

            let text = "🤖 ИИ-консультант\n\n\
                        Просто напиши свой вопрос, и я помогу!\n\n\
                        Примеры:\n\
                        • Как настроить Caddy для N8N?\n\
                        • Почему приложение недоступно извне?\n\
                        • Напиши скрипт для мониторинга";

            if let Some(id) = chat_id {
                send_reply(&bot, id, text).await?;
            }
        }

        "server_status" => {
            bot.answer_callback_query(q.id.clone())
                .text("Получаю статус сервера...")
                .await?;

            let text = match get_server_status().await {
                Ok(status) => format!(
                    "📊 Статус сервера\n\n\
                     {} CPU: {:.1}%\n\
                     {} RAM: {:.1}%\n\
                     {} Disk: {:.1}%",
                    level_emoji(status.cpu),
                    status.cpu,
                    level_emoji(status.memory),
                    status.memory,
                    level_emoji(status.disk),
                    status.disk
                ),
                Err(e) => format!("❌ Ошибка: {e:#}"),
            };

            if let Some(id) = chat_id {
                send_reply(&bot, id, &text).await?;
            }
        }

        _ => {
            bot.answer_callback_query(q.id.clone())
                .text("Неизвестная команда")
                .await?;
        }
    }

    Ok(())
}

/// Handle regular messages (AI consultant).
async fn handle_message(bot: Bot, msg: Message, state: AppState) -> Result<()> {
    let text = match msg.text() {
        Some(t) if !t.starts_with('/') => t,
        _ => return Ok(()),
    };

    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);
    if !state.allowlist.allows(user_id) {
        return Ok(());
    }

    bot.send_message(msg.chat.id, "🤔 Думаю...").await?;

    let system_prompt = "Ты - технический помощник. Помогаешь с вопросами по N8N, серверам, автоматизации. Отвечай кратко и по делу, с примерами если нужно.";

    let messages = vec![
        ChatMessage {
            role: "system".to_string(),
            content: Some(system_prompt.to_string()),
        },
        ChatMessage {
            role: "user".to_string(),
            content: Some(text.to_string()),
        },
    ];

    let model = env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());

    match state.ai.chat_completion(messages, &model, 0.3, 2048).await {
        Ok(response) => send_reply(&bot, msg.chat.id, &response).await?,
        Err(e) => {
            error!("AI error: {}", e);
            bot.send_message(msg.chat.id, format!("❌ Ошибка: {}", e))
                .await?;
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let token = env::var("TASK_ASSISTANT_BOT_TOKEN").context("TASK_ASSISTANT_BOT_TOKEN not set")?;

    // Fails closed: without at least one valid user id the bot does not start.
    let allowlist = OperatorAllowlist::from_sources(
        &[],
        env::var(ALLOWED_USERS_ENV).ok().as_deref(),
        ALLOWED_USERS_ENV,
    )?;

    let ai = OpenAIClient::from_env()?;
    let state = AppState {
        ai: Arc::new(ai),
        allowlist: Arc::new(allowlist),
        restarts: Arc::new(RestartRegistry::default()),
    };

    info!("Starting Task Assistant Bot...");

    let bot = Bot::new(token);

    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .filter(|msg: Message| msg.text() == Some("/start"))
                .endpoint(handle_start),
        )
        .branch(Update::filter_callback_query().endpoint(handle_callback))
        .branch(Update::filter_message().endpoint(handle_message));

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn restart_command_uses_env_value() {
        let _guard = EnvGuard::set("N8N_RESTART_COMMAND", "echo restart-n8n");

        assert_eq!(restart_command(), vec!["echo", "restart-n8n"]);
    }

    #[test]
    fn backup_dir_uses_env_value() {
        let _guard = EnvGuard::set("BACKUP_DIR", "/tmp/custom-n8n-backups");

        assert_eq!(backup_dir(), Path::new("/tmp/custom-n8n-backups"));
    }

    #[test]
    fn test_failure_text_shows_stderr_when_present() {
        let output = CommandOutput {
            exit_code: Some(1),
            stdout: String::new(),
            stderr: "unit not found\n".to_string(),
            truncated: false,
        };
        assert_eq!(failure_text(&output), "unit not found");
    }

    #[test]
    fn test_failure_text_falls_back_to_exit_code_without_stderr() {
        let output = CommandOutput {
            exit_code: Some(2),
            stdout: String::new(),
            stderr: "  ".to_string(),
            truncated: false,
        };
        assert!(failure_text(&output).contains('2'));
    }

    #[test]
    fn test_parse_metric_accepts_number_with_surrounding_whitespace() {
        assert_eq!(parse_metric(" 42.5\n").expect("number"), 42.5);
    }

    #[test]
    fn test_parse_metric_rejects_text_and_non_finite_values() {
        assert!(parse_metric("n/a").is_err());
        assert!(parse_metric("NaN").is_err());
        assert!(parse_metric("inf").is_err());
    }

    #[tokio::test]
    async fn test_read_metric_returns_value_printed_by_command() {
        assert_eq!(read_metric("echo 12.5", "CPU").await.expect("value"), 12.5);
    }

    #[tokio::test]
    async fn test_read_metric_reports_unreadable_output_instead_of_zero() {
        let error = read_metric("echo unavailable", "RAM")
            .await
            .expect_err("unreadable output must fail");
        assert!(format!("{error:#}").contains("RAM"), "{error:#}");
    }

    #[tokio::test]
    async fn test_read_metric_reports_failed_command_with_its_exit_code() {
        let error = read_metric("exit 3", "disk")
            .await
            .expect_err("failed command must fail");
        let text = format!("{error:#}");
        assert!(text.contains("disk") && text.contains('3'), "{text}");
    }
}
