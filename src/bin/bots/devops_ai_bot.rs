//! DevOps AI Assistant Telegram Bot with monitoring and quick commands.
//!
//! Features:
//! - Service health monitoring (HTTP, TCP, systemd)
//! - Log viewing
//! - Service restart with confirmation
//! - AI-powered DevOps questions
//!
//! Usage:
//!   DEVOPS_BOT_TOKEN=... cargo run --bin devops_ai_bot

use anyhow::{ensure, Context, Result};
use dotenvy::dotenv;
use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use teloxide::dispatching::UpdateFilterExt;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::{error, info, warn};

use telegram_reader::integrations::openai::{ChatMessage, OpenAIClient};
use telegram_reader::operations::{deadline, dispatch, Action, AllowedUsers, CommandSpec};
use telegram_reader::text::{prefix_bytes, suffix_bytes};

const DEFAULT_SYSTEM_PROMPT: &str = "Ты — DevOps/Backend ассистент. Отвечай коротко и по шагам. \
    Всегда предлагай безопасные команды, проверяй статус сервисов, помни про логи и порты. \
    Не придумывай данные, если их нет.";

/// Service configuration.
#[derive(Debug, Clone, Deserialize)]
struct ServiceConfig {
    #[serde(default)]
    name: String,
    #[serde(default = "default_kind")]
    kind: String,
    url: Option<String>,
    #[serde(default = "default_status")]
    expected_status: u16,
    #[serde(default = "default_timeout")]
    timeout: f64,
    restart_command: Option<CommandSpec>,
    log_command: Option<CommandSpec>,
    status_command: Option<CommandSpec>,
    tcp_host: Option<String>,
    tcp_port: Option<u16>,
    service_name: Option<String>,
}

fn default_kind() -> String {
    "http".to_string()
}
fn default_status() -> u16 {
    200
}
fn default_timeout() -> f64 {
    10.0
}

/// Monitor configuration.
#[derive(Debug, Clone, Deserialize, Default)]
struct MonitorConfig {
    #[serde(default)]
    enabled: bool,
    interval_seconds: Option<u64>,
    cooldown_seconds: Option<u64>,
    alert_chat_id: Option<i64>,
}

/// Bot configuration.
#[derive(Debug, Clone, Deserialize, Default)]
struct BotConfig {
    #[serde(default)]
    allowed_users: Vec<i64>,
}

/// YAML config structure.
#[derive(Debug, Clone, Deserialize, Default)]
struct Config {
    #[serde(default)]
    bot: BotConfig,
    #[serde(default)]
    monitor: MonitorConfig,
    #[serde(default)]
    services: HashMap<String, ServiceConfig>,
}

/// Service check result.
#[derive(Debug, Clone)]
struct CheckResult {
    #[allow(dead_code)]
    name: String,
    ok: bool,
    detail: String,
    latency_ms: Option<u64>,
}

/// Application state.
struct AppState {
    config: Config,
    ai: OpenAIClient,
    ai_model: String,
    allowed_users: AllowedUsers,
    http: reqwest::Client,
}

fn load_config() -> Result<Config> {
    let path = env::var("DEVOPS_BOT_CONFIG").unwrap_or_else(|_| "devops_bot.yml".to_string());
    let content =
        std::fs::read_to_string(Path::new(&path)).with_context(|| format!("Cannot read {path}"))?;
    parse_config(&content).with_context(|| format!("Invalid {path}"))
}

/// Resolve placeholders after parsing YAML so environment values containing
/// quotes, colons, pipes or newlines cannot change the structure of the file.
fn resolve_values(value: &mut serde_yaml::Value, key: &str) -> Result<()> {
    use serde_yaml::Value;
    match value {
        Value::Mapping(map) => {
            for (key, value) in map {
                resolve_values(value, key.as_str().unwrap_or_default())?;
            }
        }
        Value::Sequence(items) => {
            for item in items {
                resolve_values(item, key)?;
            }
        }
        Value::String(raw) if raw.contains("${") => {
            let expanded = expand_env_vars(raw);
            *value = if expanded.is_empty() {
                Value::Null
            } else if matches!(
                key,
                "alert_chat_id"
                    | "interval_seconds"
                    | "cooldown_seconds"
                    | "timeout"
                    | "tcp_port"
                    | "expected_status"
                    | "enabled"
                    | "allowed_users"
            ) {
                serde_yaml::from_str(&expanded).with_context(|| format!("Invalid {key}"))?
            } else {
                Value::String(expanded)
            };
        }
        _ => {}
    }
    Ok(())
}

fn parse_config(content: &str) -> Result<Config> {
    let mut raw = serde_yaml::from_str(content)?;
    resolve_values(&mut raw, "")?;
    if let Some(users) = raw.get("bot").and_then(|bot| bot.get("allowed_users")) {
        ensure!(
            users.is_sequence(),
            "bot.allowed_users must be a list of positive Telegram user IDs"
        );
    }
    let mut config: Config =
        serde_yaml::from_value(raw).context("Check bot.allowed_users and service settings")?;
    ensure!(
        config.monitor.interval_seconds.unwrap_or(300) > 0,
        "monitor.interval_seconds must be positive"
    );
    for (name, svc) in &mut config.services {
        ensure!(
            !name.is_empty() && !name.contains(':') && name.len() <= 52,
            "Invalid service name {name:?}"
        );
        if svc.name.is_empty() {
            svc.name = name.clone();
        }
        deadline(svc.timeout).with_context(|| format!("Invalid timeout for {name}"))?;
        if svc.kind == "systemd" && svc.status_command.is_none() {
            svc.status_command = Some(CommandSpec::Exec {
                program: "/usr/bin/systemctl".into(),
                args: vec![
                    "is-active".into(),
                    "--".into(),
                    svc.service_name.clone().unwrap_or_else(|| name.clone()),
                ],
            });
        }
        for command in [&svc.status_command, &svc.log_command, &svc.restart_command]
            .into_iter()
            .flatten()
        {
            command
                .validate()
                .with_context(|| format!("Invalid command for {name}"))?;
        }
    }
    Ok(config)
}

fn expand_env_vars(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            output.push_str(&rest[start..]);
            return output;
        };

        let key = &after_start[..end];
        output.push_str(&env::var(key).unwrap_or_default());
        rest = &after_start[end + 1..];
    }

    output.push_str(rest);
    output
}

/// Check HTTP service.
async fn check_http(client: &reqwest::Client, svc: &ServiceConfig) -> CheckResult {
    let url = match &svc.url {
        Some(u) => u,
        None => {
            return CheckResult {
                name: svc.name.clone(),
                ok: false,
                detail: "URL not set".to_string(),
                latency_ms: None,
            }
        }
    };

    let start = Instant::now();

    match client
        .get(url)
        .timeout(Duration::from_secs_f64(svc.timeout))
        .send()
        .await
    {
        Ok(resp) => {
            let latency_ms = start.elapsed().as_millis() as u64;
            let status = resp.status().as_u16();
            let ok = status == svc.expected_status;

            CheckResult {
                name: svc.name.clone(),
                ok,
                detail: format!("HTTP {}", status),
                latency_ms: Some(latency_ms),
            }
        }
        Err(e) => CheckResult {
            name: svc.name.clone(),
            ok: false,
            detail: e.without_url().to_string(),
            latency_ms: None,
        },
    }
}

/// Check TCP service.
async fn check_tcp(svc: &ServiceConfig) -> CheckResult {
    let host = svc.tcp_host.as_deref().unwrap_or("localhost");
    let port = match svc.tcp_port {
        Some(p) => p,
        None => {
            return CheckResult {
                name: svc.name.clone(),
                ok: false,
                detail: "TCP port not configured".to_string(),
                latency_ms: None,
            }
        }
    };

    let start = Instant::now();
    let addr = format!("{}:{}", host, port);

    match timeout(
        Duration::from_secs_f64(svc.timeout),
        TcpStream::connect(&addr),
    )
    .await
    {
        Ok(Ok(_)) => {
            let latency_ms = start.elapsed().as_millis() as u64;
            CheckResult {
                name: svc.name.clone(),
                ok: true,
                detail: format!("TCP {}:{}", host, port),
                latency_ms: Some(latency_ms),
            }
        }
        Ok(Err(e)) => CheckResult {
            name: svc.name.clone(),
            ok: false,
            detail: e.to_string(),
            latency_ms: None,
        },
        Err(_) => CheckResult {
            name: svc.name.clone(),
            ok: false,
            detail: format!("Timeout after {}s", svc.timeout),
            latency_ms: None,
        },
    }
}

/// Check service via status command.
async fn check_status_command(svc: &ServiceConfig) -> CheckResult {
    let cmd = match &svc.status_command {
        Some(c) => c,
        None => {
            return CheckResult {
                name: svc.name.clone(),
                ok: false,
                detail: "Status command not configured".to_string(),
                latency_ms: None,
            }
        }
    };

    match Action::Status
        .run(cmd, Duration::from_secs_f64(svc.timeout))
        .await
    {
        Ok(result) => {
            let output = result.detail();
            let ok = result.code == 0
                && output
                    .split_whitespace()
                    .any(|word| matches!(word, "active" | "running"));
            CheckResult {
                name: svc.name.clone(),
                ok,
                detail: prefix_bytes(&output, 1500).to_owned(),
                latency_ms: None,
            }
        }
        Err(e) => CheckResult {
            name: svc.name.clone(),
            ok: false,
            detail: e.to_string(),
            latency_ms: None,
        },
    }
}

/// Check any service based on kind.
async fn check_service(client: &reqwest::Client, svc: &ServiceConfig) -> CheckResult {
    match svc.kind.as_str() {
        "http" => check_http(client, svc).await,
        "tcp" => check_tcp(svc).await,
        "systemd" | "command" => check_status_command(svc).await,
        _ => CheckResult {
            name: svc.name.clone(),
            ok: false,
            detail: "Unknown service kind".to_string(),
            latency_ms: None,
        },
    }
}

/// Handle /start command.
async fn handle_start(bot: Bot, msg: Message) -> Result<()> {
    let text = "🤖 DevOps AI бот готов.\n\
        /status [name] — статус сервисов\n\
        /logs <name> [filter] — последние логи\n\
        /restart <name> — перезапуск (с подтверждением)\n\
        /ask <вопрос> — вопрос по DevOps\n\
        /help — показать команды";

    bot.send_message(msg.chat.id, text).await?;
    Ok(())
}

/// Handle /status command.
async fn handle_status(
    bot: Bot,
    msg: Message,
    state: Arc<AppState>,
    target: Option<String>,
) -> Result<()> {
    if let Some(ref name) = target {
        if !state.config.services.contains_key(name) {
            let available = state
                .config
                .services
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            bot.send_message(
                msg.chat.id,
                format!("❔ Сервис '{}' не найден. Доступно: {}", name, available),
            )
            .await?;
            return Ok(());
        }
    }

    let names: Vec<String> = if let Some(name) = target {
        vec![name]
    } else {
        state.config.services.keys().cloned().collect()
    };

    if names.is_empty() {
        bot.send_message(
            msg.chat.id,
            "Нет настроенных сервисов. Проверьте devops_bot.yml.",
        )
        .await?;
        return Ok(());
    }

    bot.send_message(msg.chat.id, "⏳ Проверяю...").await?;

    let mut lines = Vec::new();
    for name in names {
        if let Some(svc) = state.config.services.get(&name) {
            let result = check_service(&state.http, svc).await;
            let emoji = if result.ok { "✅" } else { "❌" };
            let latency = result
                .latency_ms
                .map(|ms| format!(" ({}ms)", ms))
                .unwrap_or_default();
            lines.push(format!("{} {}: {}{}", emoji, name, result.detail, latency));
        }
    }

    let report = lines.join("\n");
    for chunk in telegram_reader::text::telegram_chunks(&report) {
        bot.send_message(msg.chat.id, chunk).await?;
    }
    Ok(())
}

/// Handle /logs command.
async fn handle_logs(bot: Bot, msg: Message, state: Arc<AppState>, parts: Vec<&str>) -> Result<()> {
    if parts.len() < 2 {
        bot.send_message(msg.chat.id, "Использование: /logs <service> [filter]")
            .await?;
        return Ok(());
    }

    let svc_name = parts[1];
    let svc = match state.config.services.get(svc_name) {
        Some(s) => s,
        None => {
            bot.send_message(msg.chat.id, format!("Сервис '{}' не найден.", svc_name))
                .await?;
            return Ok(());
        }
    };

    let log_cmd = match &svc.log_command {
        Some(c) => c,
        None => {
            bot.send_message(msg.chat.id, "Для сервиса не настроена команда логов.")
                .await?;
            return Ok(());
        }
    };

    let filter = parts[2..].join(" ");

    bot.send_message(msg.chat.id, format!("🪵 Читаю логи {}...", svc_name))
        .await?;

    match Action::Logs(&filter)
        .run(log_cmd, Duration::from_secs_f64(svc.timeout))
        .await
    {
        Ok(result) => {
            let output = result.detail();
            bot.send_message(msg.chat.id, suffix_bytes(&output, 3500))
                .await?;
        }
        Err(e) => {
            bot.send_message(msg.chat.id, format!("❌ Ошибка: {}", e))
                .await?;
        }
    }

    Ok(())
}

/// Handle /restart command - show confirmation.
async fn handle_restart(
    bot: Bot,
    msg: Message,
    state: Arc<AppState>,
    parts: Vec<&str>,
) -> Result<()> {
    if parts.len() < 2 {
        bot.send_message(msg.chat.id, "Использование: /restart <service>")
            .await?;
        return Ok(());
    }

    let svc_name = parts[1];
    let svc = match state.config.services.get(svc_name) {
        Some(s) => s,
        None => {
            bot.send_message(msg.chat.id, format!("Сервис '{}' не найден.", svc_name))
                .await?;
            return Ok(());
        }
    };

    if svc.restart_command.is_none() {
        bot.send_message(msg.chat.id, "Для сервиса не настроена команда перезапуска.")
            .await?;
        return Ok(());
    }

    let keyboard = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("✅ Подтвердить", format!("restart:{}:yes", svc_name)),
        InlineKeyboardButton::callback("❌ Отмена", format!("restart:{}:no", svc_name)),
    ]]);

    bot.send_message(msg.chat.id, format!("Перезапустить {}?", svc_name))
        .reply_markup(keyboard)
        .await?;

    Ok(())
}

/// Handle /ask command.
async fn handle_ask(bot: Bot, msg: Message, state: Arc<AppState>, question: String) -> Result<()> {
    if question.trim().is_empty() {
        bot.send_message(msg.chat.id, "Использование: /ask <вопрос>")
            .await?;
        return Ok(());
    }

    bot.send_message(msg.chat.id, "🤔 Думаю...").await?;

    let messages = vec![
        ChatMessage {
            role: "system".to_string(),
            content: Some(DEFAULT_SYSTEM_PROMPT.to_string()),
        },
        ChatMessage {
            role: "user".to_string(),
            content: Some(question),
        },
    ];

    match state
        .ai
        .chat_completion(messages, &state.ai_model, 0.2, 500)
        .await
    {
        Ok(response) => {
            bot.send_message(msg.chat.id, response).await?;
        }
        Err(e) => {
            error!("AI error: {}", e);
            bot.send_message(msg.chat.id, format!("❌ Ошибка AI: {}", e))
                .await?;
        }
    }

    Ok(())
}

/// Handle callback queries (restart confirmation).
async fn handle_callback(bot: Bot, q: CallbackQuery, state: Arc<AppState>) -> Result<()> {
    let data = q.data.as_deref().unwrap_or("");
    if !state.allowed_users.allows(Some(q.from.id.0)) || q.message.is_none() {
        bot.answer_callback_query(q.id.clone())
            .text("⛔ Нет доступа")
            .show_alert(true)
            .await?;
        return Ok(());
    }

    if !data.starts_with("restart:") {
        return Ok(());
    }

    let parts: Vec<&str> = data.split(':').collect();
    if parts.len() != 3 || !matches!(parts[2], "yes" | "no") {
        return Ok(());
    }

    let svc_name = parts[1];
    let action = parts[2];

    let svc = match state.config.services.get(svc_name) {
        Some(s) => s,
        None => {
            bot.answer_callback_query(q.id.clone())
                .text("Сервис недоступен")
                .await?;
            return Ok(());
        }
    };

    let restart_cmd = match &svc.restart_command {
        Some(c) => c,
        None => {
            bot.answer_callback_query(q.id.clone())
                .text("Нет команды перезапуска")
                .await?;
            return Ok(());
        }
    };

    if action == "no" {
        if let Some(msg) = &q.message {
            bot.edit_message_text(
                msg.chat().id,
                msg.id(),
                format!("Перезапуск {} отменен.", svc_name),
            )
            .await?;
        }
        return Ok(());
    }

    if let Some(msg) = &q.message {
        bot.edit_message_text(
            msg.chat().id,
            msg.id(),
            format!("🔄 Перезапускаю {}...", svc_name),
        )
        .await?;
    }

    let restart = Action::Restart {
        service: svc_name,
        callback: &q.id.0,
    };
    let result = match restart
        .run(
            restart_cmd,
            Duration::from_secs_f64(30.0_f64.max(svc.timeout)),
        )
        .await
    {
        Ok(output) => format!("exit {}: {}", output.code, output.detail()),
        Err(error) => format!("❌ {error}"),
    };
    let result = prefix_bytes(&result, 1500);

    // Check status after restart
    let status_line = {
        let check = check_service(&state.http, svc).await;
        let emoji = if check.ok { "✅" } else { "❌" };
        format!("\n{} После перезапуска: {}", emoji, check.detail)
    };

    if let Some(msg) = &q.message {
        bot.edit_message_text(
            msg.chat().id,
            msg.id(),
            format!(
                "Результат перезапуска {}:\n```\n{}\n```{}",
                svc_name, result, status_line
            ),
        )
        .await?;
    }

    Ok(())
}

/// Only a delivered failure opens an incident. A failed recovery remains due.
#[derive(Default)]
struct AlertState {
    last_failure_sent: Option<Instant>,
}

impl AlertState {
    fn due(&self, healthy: bool, now: Instant, cooldown: Duration) -> bool {
        match (healthy, self.last_failure_sent) {
            (false, Some(last)) => now.saturating_duration_since(last) >= cooldown,
            (false, None) | (true, Some(_)) => true,
            (true, None) => false,
        }
    }

    async fn deliver(
        &mut self,
        healthy: bool,
        send: impl std::future::Future<Output = Result<()>>,
    ) -> Result<()> {
        send.await?;
        self.last_failure_sent = (!healthy).then(Instant::now);
        Ok(())
    }
}

async fn monitor_loop(bot: Bot, state: Arc<AppState>) -> Result<()> {
    let config = &state.config.monitor;
    if !config.enabled || state.config.services.is_empty() {
        info!("Service monitoring disabled");
        return std::future::pending().await;
    }
    let Some(chat) = config
        .alert_chat_id
        .or_else(|| env::var("DEVOPS_ALERT_CHAT_ID").ok()?.parse().ok())
    else {
        warn!(
            ready = false,
            "No alert_chat_id configured, monitoring disabled"
        );
        return std::future::pending().await;
    };
    let interval = Duration::from_secs(config.interval_seconds.unwrap_or(300));
    let cooldown = Duration::from_secs(config.cooldown_seconds.unwrap_or(300));
    let mut alerts = HashMap::<&str, AlertState>::new();
    loop {
        for (name, svc) in &state.config.services {
            let result = check_service(&state.http, svc).await;
            let alert = alerts.entry(name).or_default();
            if !alert.due(result.ok, Instant::now(), cooldown) {
                continue;
            }
            let message = if result.ok {
                format!("✅ {name} восстановился ({})", result.detail)
            } else {
                format!("❌ {name}: {}", result.detail)
            };
            let sent = alert
                .deliver(result.ok, async {
                    timeout(
                        Duration::from_secs(30),
                        bot.send_message(ChatId(chat), prefix_bytes(&message, 3900))
                            .send(),
                    )
                    .await??;
                    Ok(())
                })
                .await;
            if let Err(error) = sent {
                warn!(%error, service = name, ready = false, "Alert failed and remains due on the next check");
            }
        }
        tokio::time::sleep(interval).await;
    }
}

async fn handle_message(bot: Bot, msg: Message, state: Arc<AppState>) -> Result<()> {
    if msg.sender_chat.is_some()
        || !state
            .allowed_users
            .allows(msg.from.as_ref().map(|u| u.id.0))
    {
        bot.send_message(msg.chat.id, "⛔ Доступ запрещен.").await?;
        return Ok(());
    }
    let text = msg.text().unwrap_or("").to_owned();
    let parts: Vec<_> = text.split_whitespace().collect();
    let cmd = parts.first().copied().unwrap_or_default().to_lowercase();
    match cmd.as_str() {
        "/start" | "/help" => handle_start(bot, msg).await?,
        "/status" => {
            handle_status(bot, msg, state, parts.get(1).map(|name| name.to_string())).await?
        }
        "/logs" => handle_logs(bot, msg, state, parts).await?,
        "/restart" => handle_restart(bot, msg, state, parts).await?,
        "/ask" => {
            handle_ask(
                bot,
                msg,
                state,
                text.strip_prefix("/ask").unwrap_or("").trim().to_owned(),
            )
            .await?
        }
        _ => {}
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();
    let config = load_config()?;
    let allowed_users = AllowedUsers::load(&config.bot.allowed_users, "DEVOPS_ALLOWED_USERS")?;
    let token = env::var("DEVOPS_BOT_TOKEN")
        .or_else(|_| env::var("TASK_ASSISTANT_BOT_TOKEN"))
        .or_else(|_| env::var("TELEGRAM_BOT_TOKEN"))
        .context("Set DEVOPS_BOT_TOKEN in environment")?;

    let state = Arc::new(AppState {
        config,
        ai: OpenAIClient::from_env()?,
        ai_model: env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string()),
        allowed_users,
        http: telegram_reader::integrations::http::builder().build()?,
    });
    let bot = Bot::new(token);
    let monitor = monitor_loop(bot.clone(), state.clone());
    let handler = dptree::entry()
        .branch(Update::filter_callback_query().endpoint(handle_callback))
        .branch(Update::filter_message().endpoint(handle_message));
    dispatch(bot, handler, state, monitor).await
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
    fn expands_env_placeholders_in_yaml_values() {
        let _guard = EnvGuard::set("N8N_RESTART_COMMAND", "echo restart");

        let expanded = expand_env_vars("restart_command: ${N8N_RESTART_COMMAND}");

        assert_eq!(expanded, "restart_command: echo restart");
    }

    #[test]
    fn test_allowlist_and_service_configuration_fail_closed() -> Result<()> {
        let config = parse_config("bot: {allowed_users: []}")?;
        assert!(
            AllowedUsers::parse(&config.bot.allowed_users, "DEVOPS_ALLOWED_USERS", None).is_err()
        );
        for body in [
            "bot: {allowed_users: [1, invalid]}",
            "bot: {allowed_users: 1}",
            "bot: {allowed_users: null}",
            "services: {test: {timeout: .nan}}",
            "services: {test: {timeout: -2}}",
            "services: {test: {restart_command: {program: relative}}}",
            "monitor: {interval_seconds: 0}",
            "bot: [",
        ] {
            assert!(parse_config(body).is_err(), "{body}");
        }
        let config = parse_config("bot: {allowed_users: [12]}")?;
        let users = AllowedUsers::parse(
            &config.bot.allowed_users,
            "DEVOPS_ALLOWED_USERS",
            Some("24, 12"),
        )?;
        assert!(users.allows(Some(12)) && users.allows(Some(24)));
        assert!(!users.allows(Some(13)));
        assert!(AllowedUsers::parse(
            &config.bot.allowed_users,
            "DEVOPS_ALLOWED_USERS",
            Some("13,invalid")
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn test_configuration_preserves_argv_and_shell_templates() -> Result<()> {
        let script = "printf '%s' 'a: b' | cat";
        let _guard = EnvGuard::set("TEST_LOG_TEMPLATE", script);
        let config = parse_config(
            r#"
services:
  web:
    kind: systemd
    service_name: "a; b"
    log_command: ${TEST_LOG_TEMPLATE}
    restart_command:
      program: /usr/bin/printf
      args: ["%s", "a; b"]
"#,
        )?;
        let svc = &config.services["web"];
        assert!(matches!(&svc.log_command, Some(CommandSpec::Shell(command)) if command == script));
        assert!(
            matches!(&svc.status_command, Some(CommandSpec::Exec { args, .. }) if args == &["is-active", "--", "a; b"])
        );
        assert!(
            matches!(&svc.restart_command, Some(CommandSpec::Exec { args, .. }) if args == &["%s", "a; b"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_alert_cooldown_starts_on_delivery_and_failed_recovery_is_retryable() -> Result<()>
    {
        let mut alert = AlertState::default();
        let cooldown = Duration::from_secs(300);
        let failed = || async { anyhow::bail!("delivery failed") };
        assert!(!alert.due(true, Instant::now(), cooldown));
        assert!(alert.deliver(false, failed()).await.is_err());
        assert!(alert.due(false, Instant::now(), cooldown));
        alert.deliver(false, async { Ok(()) }).await?;
        let sent = alert.last_failure_sent.expect("sent");
        assert!(!alert.due(false, sent, cooldown));
        assert!(alert.due(false, sent + cooldown, cooldown));
        assert!(alert.deliver(true, failed()).await.is_err());
        assert!(alert.due(true, sent, cooldown));
        alert.deliver(true, async { Ok(()) }).await?;
        assert!(!alert.due(true, sent, cooldown));
        assert!(alert.due(false, sent, cooldown));
        Ok(())
    }

    #[tokio::test]
    async fn test_unauthorized_message_and_callback_cannot_launch_commands() -> Result<()> {
        use httpmock::prelude::*;
        use serde_json::json;
        let server = MockServer::start_async().await;
        let user = json!({"id": 13, "is_bot": false, "first_name": "Guest"});
        let message = json!({"message_id": 1, "date": 1234, "chat": {"id": 13, "type": "private"}, "from": user, "text": "/logs web"});
        let callback = serde_json::from_value(json!({
            "id": "test", "from": user, "chat_instance": "chat", "message": message, "data": "restart:web:yes"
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
                .body_includes("Нет доступа");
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

        let mut config = parse_config("services: {web: {}}")?;
        let svc = config.services.get_mut("web").expect("service");
        svc.restart_command = Some(command.clone());
        svc.log_command = Some(command);
        let state = Arc::new(AppState {
            config,
            ai: OpenAIClient::new("fake")?,
            ai_model: "fake".into(),
            allowed_users: users,
            http: reqwest::Client::new(),
        });
        handle_message(bot.clone(), serde_json::from_value(message)?, state.clone()).await?;

        handle_callback(bot, callback, state).await?;
        denial.assert_calls(1);
        answer.assert_calls(1);
        assert!(!marker.exists());
        Ok(())
    }

    fn base_svc(kind: &str) -> ServiceConfig {
        ServiceConfig {
            name: "svc".into(),
            kind: kind.into(),
            url: None,
            expected_status: 200,
            timeout: 2.0,
            restart_command: None,
            log_command: None,
            status_command: None,
            tcp_host: None,
            tcp_port: None,
            service_name: None,
        }
    }

    #[tokio::test]
    async fn test_service_checks_http_tcp_command_and_unknown() -> Result<()> {
        let client = reqwest::Client::new();

        // Unknown kind
        let unk = check_service(&client, &base_svc("bogus")).await;
        assert!(!unk.ok && unk.detail.contains("Unknown"));

        // HTTP: missing URL, 200 ok, status mismatch, connection error
        let no_url = check_service(&client, &base_svc("http")).await;
        assert!(!no_url.ok && no_url.detail.contains("URL not set"));

        let server = httpmock::MockServer::start_async().await;
        server.mock(|when, then| {
            when.path("/ok");
            then.status(200);
        });
        server.mock(|when, then| {
            when.path("/fail");
            then.status(503);
        });
        let mut http_svc = base_svc("http");
        http_svc.url = Some(format!("{}/ok", server.base_url()));
        assert!(check_service(&client, &http_svc).await.ok);
        http_svc.url = Some(format!("{}/fail", server.base_url()));
        let http_bad = check_service(&client, &http_svc).await;
        assert!(!http_bad.ok && http_bad.detail == "HTTP 503");
        http_svc.url = Some("http://127.0.0.1:9/down".into());
        assert!(!check_service(&client, &http_svc).await.ok);

        // TCP: missing port, live listener ok, closed port err
        let no_port = check_service(&client, &base_svc("tcp")).await;
        assert!(!no_port.ok && no_port.detail.contains("TCP port"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let mut tcp_svc = base_svc("tcp");
        tcp_svc.tcp_host = Some("127.0.0.1".into());
        tcp_svc.tcp_port = Some(port);
        assert!(check_service(&client, &tcp_svc).await.ok);
        drop(listener);
        assert!(!check_service(&client, &tcp_svc).await.ok);

        // Command: missing status_command, active ok, inactive fail, missing binary err
        let no_cmd = check_service(&client, &base_svc("command")).await;
        assert!(!no_cmd.ok && no_cmd.detail.contains("not configured"));

        let mut cmd_svc = base_svc("command");
        cmd_svc.status_command = Some(CommandSpec::Exec {
            program: "/bin/echo".into(),
            args: vec!["active".into()],
        });
        assert!(check_service(&client, &cmd_svc).await.ok);
        cmd_svc.status_command = Some(CommandSpec::Exec {
            program: "/bin/echo".into(),
            args: vec!["failed".into()],
        });
        assert!(!check_service(&client, &cmd_svc).await.ok);
        cmd_svc.status_command = Some(CommandSpec::Exec {
            program: "/nonexistent/binary/check".into(),
            args: vec![],
        });
        assert!(!check_service(&client, &cmd_svc).await.ok);
        Ok(())
    }

    #[test]
    fn test_parse_config_and_expand_env_vars_edges() -> Result<()> {
        assert_eq!(expand_env_vars("plain"), "plain");
        assert_eq!(expand_env_vars("prefix ${UNCLOSED"), "prefix ${UNCLOSED");
        std::env::set_var("DEVOPS_TEST_EXPAND_VAR", "val42");
        let expanded = expand_env_vars("a=${DEVOPS_TEST_EXPAND_VAR}&b=${DEVOPS_TEST_MISSING_XYZ}");
        std::env::remove_var("DEVOPS_TEST_EXPAND_VAR");
        assert!(expanded.starts_with("a=val42&b="));

        // Invalid allowed_users type
        assert!(parse_config("bot:\n  allowed_users: 123\n").is_err());
        // Invalid monitor interval
        assert!(parse_config("monitor:\n  interval_seconds: 0\n").is_err());
        // Invalid service name with colon
        assert!(parse_config("services:\n  'bad:name': {}\n").is_err());
        // Systemd default status_command
        let cfg = parse_config("services:\n  app:\n    kind: systemd\n    service_name: my-app\n")?;
        let app = &cfg.services["app"];
        assert!(matches!(
            &app.status_command,
            Some(CommandSpec::Exec { program, args })
                if program == "/usr/bin/systemctl" && args == &["is-active", "--", "my-app"]
        ));
        Ok(())
    }
}
