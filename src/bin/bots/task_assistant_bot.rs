//! Task Assistant Telegram Bot for task automation.
//!
//! Features:
//! - N8N monitoring and management
//! - Backup creation and viewing
//! - AI consultations
//! - Server monitoring
//!
//! Usage:
//!   TASK_ASSISTANT_BOT_TOKEN=... cargo run --bin task_assistant_bot

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Local};
use dotenvy::dotenv;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use teloxide::dispatching::UpdateFilterExt;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use tracing::{error, info};

use telegram_reader::integrations::openai::OpenAIClient;
use telegram_reader::operations::{dispatch, Action, AllowedUsers, CommandSpec};
use telegram_reader::text::suffix_bytes;
use telegram_reader::text_limits::{split_utf16, TELEGRAM_MESSAGE_LIMIT};

/// Check N8N health.
async fn check_n8n_health(client: &reqwest::Client) -> (String, Option<u16>, Option<String>) {
    let n8n_url = std::env::var("N8N_URL").unwrap_or_else(|_| "http://localhost:5678".to_string());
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
        Err(e) => (
            "❌ Недоступен".to_string(),
            None,
            Some(e.without_url().to_string()),
        ),
    }
}

fn restart_command() -> Result<CommandSpec> {
    let command = match env::var("N8N_RESTART_COMMAND") {
        Ok(script) => CommandSpec::Shell(script),
        Err(env::VarError::NotPresent) => CommandSpec::Exec {
            program: "/usr/bin/systemctl".into(),
            args: vec!["restart".into(), "n8n".into()],
        },
        Err(e) => return Err(e).context("Invalid N8N_RESTART_COMMAND"),
    };
    command.validate().context("N8N_RESTART_COMMAND")?;
    Ok(command)
}

fn backup_dir() -> PathBuf {
    PathBuf::from(env::var("BACKUP_DIR").unwrap_or_else(|_| "/srv/backups/n8n".to_string()))
}

/// Only report a confirmed restart when the subsequent health check succeeds.
async fn restart_n8n_service(state: &AppState, callback: &str) -> Result<String> {
    let output = Action::Restart {
        service: "n8n",
        callback,
    }
    .run(&state.restart, Duration::from_secs(30))
    .await?;
    ensure!(output.code == 0, "{}", output.detail());
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (status, code, error) = check_n8n_health(&state.http).await;
    ensure!(
        code == Some(200),
        "Restart command succeeded but health check failed. Verify n8n before retrying. {}",
        error.unwrap_or(status.clone())
    );
    Ok(status)
}

async fn create_n8n_backup(callback: &str) -> Result<()> {
    let project =
        PathBuf::from(env::var("PROJECT_ROOT").unwrap_or_else(|_| ".".into())).canonicalize()?;
    let release = project.join("target/release/n8n_backup");
    let program = if release.is_file() {
        release
    } else {
        project.join("target/debug/n8n_backup")
    };
    let command = CommandSpec::Exec {
        program,
        args: vec!["backup".into()],
    };
    let output = Action::Backup {
        service: "n8n",
        callback,
        cwd: &project,
    }
    .run(&command, Duration::from_secs(300))
    .await?;
    ensure!(output.code == 0, "{}", output.detail());
    Ok(())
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

/// Server status metrics.
struct ServerStatus {
    cpu: f64,
    memory: f64,
    disk: f64,
}

/// Run a fixed local pipeline. Parsing failures must not look like healthy zeros.
async fn metric(template: &'static str) -> Result<f64> {
    let output = Action::Status
        .run(
            &CommandSpec::Shell(template.into()),
            Duration::from_secs(10),
        )
        .await?;
    ensure!(output.code == 0, "{}", output.detail());
    let value = output
        .stdout
        .trim()
        .parse::<f64>()
        .context("Invalid metric output")?;
    ensure!((0.0..=100.0).contains(&value), "Invalid metric percentage");
    Ok(value)
}

async fn get_server_status() -> Result<ServerStatus> {
    let cpu = metric(r#"LC_ALL=C top -bn1 | awk '/Cpu[(]s[)]/ {print 100 - $8; exit}'"#).await?;
    let memory = metric("LC_ALL=C free | awk '/^Mem:/ { print ($3/$2) * 100 }'").await?;
    let disk =
        metric(r#"LC_ALL=C df -P / | awk 'NR == 2 { sub(/%$/, "", $5); print $5 }'"#).await?;
    Ok(ServerStatus { cpu, memory, disk })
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

/// Application state.
#[derive(Clone)]
struct AppState {
    ai: Arc<OpenAIClient>,
    http: reqwest::Client,
    users: AllowedUsers,
    restart: CommandSpec,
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
    let user_id = msg.from.as_ref().map(|u| u.id.0);

    if msg.sender_chat.is_some() || !state.users.allows(user_id) {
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

/// Handle callback queries.
async fn handle_callback(bot: Bot, q: CallbackQuery, state: AppState) -> Result<()> {
    let data = q.data.as_deref().unwrap_or("");
    if !state.users.allows(Some(q.from.id.0)) || q.message.is_none() {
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

            let (status, code, error) = check_n8n_health(&state.http).await;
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
            bot.answer_callback_query(q.id.clone())
                .text("Перезапускаю N8N...")
                .await?;

            let text = match restart_n8n_service(&state, &q.id.0).await {
                Ok(status) => format!("✅ N8N перезапущен. Статус: {status}"),
                Err(error) => format!(
                    "❌ Ошибка перезапуска: {}",
                    suffix_bytes(&error.to_string(), 3000)
                ),
            };

            if let Some(id) = chat_id {
                send_reply(&bot, id, &text).await?;
            }
        }

        "create_backup" => {
            bot.answer_callback_query(q.id.clone())
                .text("Создаю бэкап...")
                .await?;

            let text = match create_n8n_backup(&q.id.0).await {
                Ok(()) => "✅ Бэкап создан успешно".to_string(),
                Err(error) => format!("❌ Ошибка: {}", suffix_bytes(&error.to_string(), 3000)),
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
                Ok(status) => {
                    let cpu_emoji = if status.cpu < 70.0 {
                        "🟢"
                    } else if status.cpu < 90.0 {
                        "🟡"
                    } else {
                        "🔴"
                    };
                    let mem_emoji = if status.memory < 70.0 {
                        "🟢"
                    } else if status.memory < 90.0 {
                        "🟡"
                    } else {
                        "🔴"
                    };
                    let disk_emoji = if status.disk < 70.0 {
                        "🟢"
                    } else if status.disk < 90.0 {
                        "🟡"
                    } else {
                        "🔴"
                    };

                    format!(
                        "📊 Статус сервера\n\n\
                         {} CPU: {:.1}%\n\
                         {} RAM: {:.1}%\n\
                         {} Disk: {:.1}%",
                        cpu_emoji, status.cpu, mem_emoji, status.memory, disk_emoji, status.disk
                    )
                }
                Err(e) => format!("❌ Ошибка: {}", e),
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

    let user_id = msg.from.as_ref().map(|u| u.id.0);
    if msg.sender_chat.is_some() || !state.users.allows(user_id) {
        return Ok(());
    }

    bot.send_message(msg.chat.id, "🤔 Думаю...").await?;

    let system_prompt = "Ты - технический помощник. Помогаешь с вопросами по N8N, \
                         серверам, автоматизации. Отвечай кратко и по делу, с примерами если нужно.";

    let messages = vec![
        telegram_reader::integrations::openai::ChatMessage {
            role: "system".to_string(),
            content: Some(system_prompt.to_string()),
        },
        telegram_reader::integrations::openai::ChatMessage {
            role: "user".to_string(),
            content: Some(text.to_string()),
        },
    ];

    let model = env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());

    match state.ai.chat_completion(messages, &model, 0.3, 2048).await {
        Ok(response) => {
            send_reply(&bot, msg.chat.id, &response).await?;
        }
        Err(e) => {
            error!("AI error: {}", e);
            send_reply(&bot, msg.chat.id, &format!("❌ Ошибка: {}", e)).await?;
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let users = AllowedUsers::load(&[], "ALLOWED_USERS")?;
    let token = env::var("TASK_ASSISTANT_BOT_TOKEN").context("TASK_ASSISTANT_BOT_TOKEN not set")?;
    let state = AppState {
        users,
        restart: restart_command()?,
        ai: Arc::new(OpenAIClient::from_env()?),
        http: telegram_reader::integrations::http::builder()
            .timeout(Duration::from_secs(10))
            .build()?,
    };
    info!("Starting Task Assistant Bot...");
    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .filter(|msg: Message| msg.text() == Some("/start"))
                .endpoint(handle_start),
        )
        .branch(Update::filter_callback_query().endpoint(handle_callback))
        .branch(Update::filter_message().endpoint(handle_message));
    dispatch(Bot::new(token), handler, state, std::future::pending()).await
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
        let script = "printf '%s' 'quoted argument' | cat";
        let _guard = EnvGuard::set("N8N_RESTART_COMMAND", script);
        assert!(matches!(restart_command(), Ok(CommandSpec::Shell(s)) if s == script));
    }

    #[test]
    fn backup_dir_uses_env_value() {
        let _guard = EnvGuard::set("BACKUP_DIR", "/tmp/custom-n8n-backups");

        assert_eq!(backup_dir(), PathBuf::from("/tmp/custom-n8n-backups"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_metric_does_not_report_invalid_output_as_zero() -> Result<()> {
        assert_eq!(metric("printf 51.2").await?, 51.2);
        for command in ["printf unknown", "printf 101", "exit 2"] {
            assert!(metric(command).await.is_err());
        }
        Ok(())
    }

    #[test]
    fn test_start_keyboard_offers_only_known_actions() -> Result<()> {
        let keyboard = serde_json::to_value(main_keyboard())?;
        let callbacks = keyboard["inline_keyboard"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row[0]["callback_data"].as_str().expect("callback"))
            .collect::<Vec<_>>();
        assert_eq!(
            callbacks,
            [
                "check_n8n",
                "restart_n8n",
                "create_backup",
                "list_backups",
                "ai_consultant",
                "server_status"
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_unauthorized_message_and_callback_cannot_launch_commands() -> Result<()> {
        use httpmock::prelude::*;
        use serde_json::json;
        let server = MockServer::start_async().await;
        let user = json!({"id": 13, "is_bot": false, "first_name": "Guest"});
        let message = json!({"message_id": 1, "date": 1234, "chat": {"id": 13, "type": "private"}, "from": user, "text": "/start"});
        let callback = serde_json::from_value(json!({
            "id": "test", "from": user, "chat_instance": "chat", "message": message, "data": "restart_n8n"
        }))?;
        let denial = server.mock(|when, then| {
            when.method(POST)
                .body_includes("chat_id")
                .body_includes("Доступ");
            then.status(200)
                .json_body(json!({"ok":true, "result": message}));
        });
        let answer = server.mock(|when, then| {
            when.method(POST)
                .body_includes("callback_query_id")
                .body_includes("Доступ");
            then.status(200).json_body(json!({"ok":true,"result":true}));
        });
        let bot = Bot::new("123:local").set_api_url(server.base_url().parse()?);
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("not_authorized");
        let command = CommandSpec::Exec {
            program: "/usr/bin/touch".into(),
            args: vec![marker.display().to_string()],
        };
        let users = AllowedUsers::parse(&[7], "USERS", None)?;

        let state = AppState {
            users,
            restart: command,
            ai: Arc::new(OpenAIClient::new("fake")?),
            http: reqwest::Client::new(),
        };
        handle_start(
            bot.clone(),
            serde_json::from_value(message.clone())?,
            state.clone(),
        )
        .await?;
        let mut question = message;
        question["text"] = json!("question");
        handle_message(
            bot.clone(),
            serde_json::from_value(question)?,
            state.clone(),
        )
        .await?;

        handle_callback(bot, callback, state).await?;
        denial.assert_calls(1);
        answer.assert_calls(1);
        assert!(!marker.exists());
        Ok(())
    }
}
