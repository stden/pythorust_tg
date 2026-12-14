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

use anyhow::{bail, Context, Result};
use dotenvy::dotenv;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::sync::Arc;
use std::time::{Duration, Instant};
use teloxide::dispatching::UpdateFilterExt;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::{error, info, warn};

use telegram_reader::integrations::openai::{ChatMessage, OpenAIClient};
use telegram_reader::operator_access::OperatorAllowlist;
use telegram_reader::restart_registry::RestartRegistry;
use telegram_reader::subprocess::{run_bounded, RunLimits};
use telegram_reader::text_limits::tail_bytes;

const DEFAULT_SYSTEM_PROMPT: &str = "Ты — DevOps/Backend ассистент. Отвечай коротко и по шагам. \
    Всегда предлагай безопасные команды, проверяй статус сервисов, помни про логи и порты. \
    Не придумывай данные, если их нет.";

/// Environment variable with additional operator user ids, comma separated.
const ALLOWED_USERS_ENV: &str = "DEVOPS_ALLOWED_USERS";
/// Largest reply sent to Telegram, in bytes. Telegram allows 4096 UTF-16 units, and
/// every character needs at least one byte, so this byte limit is always safe.
const REPLY_TAIL_BYTES: usize = 3500;
/// Output kept from one command. Longer output keeps only its last bytes.
const COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
/// Restart output shown in the edited message. Longer output keeps only its last bytes.
const RESTART_OUTPUT_BYTES: usize = 1500;
/// Matching log lines sent back for one `/logs` request.
const LOG_LINES: usize = 60;
/// Largest service timeout accepted from the configuration, in seconds.
const MAX_TIMEOUT_SECS: f64 = 3600.0;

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
    restart_command: Option<String>,
    log_command: Option<String>,
    status_command: Option<String>,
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
    allowlist: OperatorAllowlist,
    last_status: Mutex<HashMap<String, bool>>,
    last_alert: Mutex<HashMap<String, Instant>>,
    restarts: Arc<RestartRegistry>,
}

impl AppState {
    fn is_allowed(&self, user_id: i64) -> bool {
        self.allowlist.allows(user_id)
    }
}

/// Loads the config named by `DEVOPS_BOT_CONFIG`, or `devops_bot.yml`. The file is
/// required, so a bot never runs on a configuration it silently replaced with defaults.
fn load_config() -> Result<Config> {
    let config_path =
        env::var("DEVOPS_BOT_CONFIG").unwrap_or_else(|_| "devops_bot.yml".to_string());
    read_config(&config_path)
}

/// Reads and validates the config file at `config_path`.
fn read_config(config_path: &str) -> Result<Config> {
    let content = std::fs::read_to_string(config_path).with_context(|| {
        format!("reading {config_path}; set DEVOPS_BOT_CONFIG to the bot's config file")
    })?;
    let config = parse_config(&content).with_context(|| format!("parsing {config_path}"))?;
    info!("Loaded config from {}", config_path);
    Ok(config)
}

/// Parses YAML after `${VAR}` placeholders are expanded, then validates it.
fn parse_config(content: &str) -> Result<Config> {
    let config: Config = serde_yaml::from_str(&expand_env_vars(content))?;
    validate_timeouts(&config)?;
    Ok(config)
}

/// Service timeouts are seconds. `Duration` panics on negative, NaN or huge values,
/// so they are rejected at load time instead of at the first check.
fn validate_timeouts(config: &Config) -> Result<()> {
    for (name, svc) in &config.services {
        let valid = svc.timeout.is_finite() && svc.timeout > 0.0 && svc.timeout <= MAX_TIMEOUT_SECS;
        if !valid {
            bail!(
                "service `{name}`: timeout must be above 0 and at most {MAX_TIMEOUT_SECS} seconds, got {}",
                svc.timeout
            );
        }
    }
    Ok(())
}

/// Keeps the last `max_lines` lines of `text` that contain `needle`, ignoring case.
/// `needle` is literal text, never a pattern. An empty needle keeps every line.
fn filter_log_lines(text: &str, needle: &str, max_lines: usize) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let needle = needle.to_lowercase();
    let mut kept: VecDeque<&str> = VecDeque::with_capacity(max_lines);
    for line in text.lines() {
        if needle.is_empty() || line.to_lowercase().contains(&needle) {
            if kept.len() == max_lines {
                kept.pop_front();
            }
            kept.push_back(line);
        }
    }
    kept.into_iter().collect::<Vec<_>>().join("\n")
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
async fn check_http(svc: &ServiceConfig) -> CheckResult {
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

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(svc.timeout))
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            return CheckResult {
                name: svc.name.clone(),
                ok: false,
                detail: format!("HTTP client could not be built: {e}"),
                latency_ms: None,
            }
        }
    };

    let start = Instant::now();

    match client.get(url).send().await {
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
            detail: e.to_string(),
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

    match run_command(cmd, svc.timeout).await {
        Ok((code, stdout, stderr)) => {
            let output = if stdout.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            let ok = code == 0 && (output.contains("active") || output.contains("running"));

            CheckResult {
                name: svc.name.clone(),
                ok,
                detail: if output.is_empty() {
                    format!("exit {}", code)
                } else {
                    output.to_string()
                },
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
async fn check_service(svc: &ServiceConfig) -> CheckResult {
    match svc.kind.as_str() {
        "http" => check_http(svc).await,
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

/// Runs an operator-configured command template with `sh -c` under a deadline.
/// Only the configuration supplies the template. Text typed in Telegram never
/// reaches it. A timeout kills the whole process group.
async fn run_command(template: &str, timeout_secs: f64) -> Result<(i32, String, String)> {
    let deadline = Duration::try_from_secs_f64(timeout_secs)
        .with_context(|| format!("invalid command timeout {timeout_secs}"))?;
    let output = run_bounded(
        "sh",
        &["-c", template],
        RunLimits {
            deadline,
            max_output_bytes: COMMAND_OUTPUT_BYTES,
        },
    )
    .await?;
    Ok((output.exit_code.unwrap_or(-1), output.stdout, output.stderr))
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
            let result = check_service(svc).await;
            let emoji = if result.ok { "✅" } else { "❌" };
            let latency = result
                .latency_ms
                .map(|ms| format!(" ({}ms)", ms))
                .unwrap_or_default();
            lines.push(format!("{} {}: {}{}", emoji, name, result.detail, latency));
        }
    }

    bot.send_message(msg.chat.id, lines.join("\n")).await?;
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
        Some(c) => c.clone(),
        None => {
            bot.send_message(msg.chat.id, "Для сервиса не настроена команда логов.")
                .await?;
            return Ok(());
        }
    };

    // The filter is literal text applied in Rust. It never reaches the shell.
    let needle = parts.get(2).copied().unwrap_or("");

    bot.send_message(msg.chat.id, format!("🪵 Читаю логи {}...", svc_name))
        .await?;

    match run_command(&log_cmd, svc.timeout).await {
        Ok((code, stdout, stderr)) => {
            let raw = if stdout.trim().is_empty() {
                stderr
            } else {
                stdout
            };
            let mut output = filter_log_lines(&raw, needle, LOG_LINES);

            if output.trim().is_empty() {
                output = format!("empty (exit {})", code);
            }

            // Keeps the tail: the newest lines are the useful ones.
            let output = tail_bytes(&output, REPLY_TAIL_BYTES).to_string();

            bot.send_message(msg.chat.id, format!("```\n{}\n```", output))
                .await?;
        }
        Err(e) => {
            bot.send_message(msg.chat.id, format!("❌ Ошибка: {}", e))
                .await?;
        }
    }

    Ok(())
}

/// Reply text for a finished restart: stdout, else stderr, else the exit code.
/// Long output keeps its last bytes, cut on a character boundary.
fn restart_output(code: i32, stdout: &str, stderr: &str) -> String {
    let text = if stdout.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    if text.is_empty() {
        return format!("exit {code}");
    }
    tail_bytes(text, RESTART_OUTPUT_BYTES).to_string()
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

    let restart_cmd = match &svc.restart_command {
        Some(c) => c,
        None => {
            bot.send_message(msg.chat.id, "Для сервиса не настроена команда перезапуска.")
                .await?;
            return Ok(());
        }
    };

    let keyboard = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("✅ Подтвердить", format!("restart:{}:yes", svc_name)),
        InlineKeyboardButton::callback("❌ Отмена", format!("restart:{}:no", svc_name)),
    ]]);

    bot.send_message(
        msg.chat.id,
        format!("Перезапустить {}? Команда:\n`{}`", svc_name, restart_cmd),
    )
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
    let user_id = q.from.id.0 as i64;

    if !state.is_allowed(user_id) {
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
    if parts.len() != 3 {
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

    let Some(_ticket) = state.restarts.try_begin(svc_name) else {
        bot.answer_callback_query(q.id.clone())
            .text("Перезапуск уже выполняется")
            .await?;
        return Ok(());
    };

    if let Some(msg) = &q.message {
        bot.edit_message_text(
            msg.chat().id,
            msg.id(),
            format!("🔄 Перезапускаю {}...", svc_name),
        )
        .await?;
    }

    let (code, stdout, stderr) = run_command(restart_cmd, f64::max(30.0, svc.timeout)).await?;
    let result = restart_output(code, &stdout, &stderr);

    // Check status after restart
    let status_line = {
        let check = check_service(svc).await;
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

/// Background monitoring loop.
async fn monitor_loop(bot: Bot, state: Arc<AppState>) {
    let monitor_cfg = &state.config.monitor;
    if !monitor_cfg.enabled {
        info!("Monitor disabled in config");
        return;
    }

    let interval = monitor_cfg.interval_seconds.unwrap_or(300);
    let cooldown = monitor_cfg.cooldown_seconds.unwrap_or(300);
    let alert_chat_id = match monitor_cfg.alert_chat_id.or_else(|| {
        env::var("DEVOPS_ALERT_CHAT_ID")
            .ok()
            .and_then(|s| s.parse().ok())
    }) {
        Some(id) => ChatId(id),
        None => {
            warn!("No alert_chat_id configured, monitoring disabled");
            return;
        }
    };

    if state.config.services.is_empty() {
        info!("No services configured, monitor loop skipped");
        return;
    }

    info!(
        "Starting monitor loop for {} services",
        state.config.services.len()
    );

    loop {
        for (name, svc) in &state.config.services {
            let result = check_service(svc).await;
            let prev = {
                let lock = state.last_status.lock().await;
                lock.get(name).copied()
            };

            // Update status
            {
                let mut lock = state.last_status.lock().await;
                lock.insert(name.clone(), result.ok);
            }

            let now = Instant::now();

            if !result.ok {
                // Check cooldown
                let should_alert = {
                    let lock = state.last_alert.lock().await;
                    match lock.get(name) {
                        Some(last) => now.duration_since(*last).as_secs() >= cooldown,
                        None => true,
                    }
                };

                if prev != Some(false) || should_alert {
                    // Send alert
                    let _ = bot
                        .send_message(alert_chat_id, format!("❌ {}: {}", name, result.detail))
                        .await;

                    let mut lock = state.last_alert.lock().await;
                    lock.insert(name.clone(), now);
                }
            } else if prev == Some(false) {
                // Recovered
                let _ = bot
                    .send_message(
                        alert_chat_id,
                        format!("✅ {} восстановился ({})", name, result.detail),
                    )
                    .await;
            }
        }

        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let token = env::var("DEVOPS_BOT_TOKEN")
        .or_else(|_| env::var("TASK_ASSISTANT_BOT_TOKEN"))
        .or_else(|_| env::var("TELEGRAM_BOT_TOKEN"))
        .context("Set DEVOPS_BOT_TOKEN in environment")?;

    let ai = OpenAIClient::from_env()?;
    let ai_model = env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());

    let mut config = load_config()?;

    // Ensure service names are set
    for (name, svc) in config.services.iter_mut() {
        if svc.name.is_empty() {
            svc.name = name.clone();
        }
        // Generate status command for systemd services
        if svc.kind == "systemd" && svc.status_command.is_none() {
            let service_name = svc.service_name.as_ref().unwrap_or(name);
            svc.status_command = Some(format!("systemctl is-active {}", service_name));
        }
    }

    // Fails closed: without at least one operator user id the bot does not start.
    let env_users = env::var(ALLOWED_USERS_ENV).ok();
    let allowlist = OperatorAllowlist::from_sources(
        &config.bot.allowed_users,
        env_users.as_deref(),
        ALLOWED_USERS_ENV,
    )?;

    let state = Arc::new(AppState {
        config,
        ai,
        ai_model,
        allowlist,
        last_status: Mutex::new(HashMap::new()),
        last_alert: Mutex::new(HashMap::new()),
        restarts: Arc::new(RestartRegistry::default()),
    });

    info!("Starting DevOps AI Bot...");

    let bot = Bot::new(token);

    // Start monitor loop
    let bot_clone = bot.clone();
    let state_clone = state.clone();
    let monitor = tokio::spawn(async move {
        monitor_loop(bot_clone, state_clone).await;
    });

    let handler = dptree::entry()
        // Callback queries
        .branch(Update::filter_callback_query().endpoint({
            let state = state.clone();
            move |bot: Bot, q: CallbackQuery| {
                let state = state.clone();
                async move { handle_callback(bot, q, state).await }
            }
        }))
        // Commands
        .branch(Update::filter_message().endpoint({
            let state = state.clone();
            move |bot: Bot, msg: Message| {
                let state = state.clone();
                async move {
                    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);
                    if !state.is_allowed(user_id) {
                        bot.send_message(msg.chat.id, "⛔ Доступ запрещен.").await?;
                        return Ok::<_, anyhow::Error>(());
                    }

                    let text = msg.text().unwrap_or("").to_string();
                    let parts: Vec<String> =
                        text.split_whitespace().map(|s| s.to_string()).collect();
                    let cmd = parts.first().map(|s| s.to_lowercase()).unwrap_or_default();

                    match cmd.as_str() {
                        "/start" | "/help" => handle_start(bot, msg).await?,
                        "/status" => {
                            let target = parts.get(1).cloned();
                            handle_status(bot, msg, state.clone(), target).await?
                        }
                        "/logs" => {
                            let parts_refs: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
                            handle_logs(bot, msg, state.clone(), parts_refs).await?
                        }
                        "/restart" => {
                            let parts_refs: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
                            handle_restart(bot, msg, state.clone(), parts_refs).await?
                        }
                        "/ask" => {
                            let question =
                                text.strip_prefix("/ask").unwrap_or("").trim().to_string();
                            handle_ask(bot, msg, state.clone(), question).await?
                        }
                        _ => {}
                    }

                    Ok(())
                }
            }
        }));

    Dispatcher::builder(bot, handler)
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;

    // The monitor stops only after the dispatcher has stopped taking commands.
    monitor.abort();
    if let Err(join_error) = monitor.await {
        if join_error.is_panic() {
            error!("monitor task panicked: {join_error}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_restart_output_prefers_stdout_then_stderr_then_exit_code() {
        assert_eq!(restart_output(0, " ok \n", "warn"), "ok");
        assert_eq!(restart_output(1, "  ", " failed "), "failed");
        assert_eq!(restart_output(3, "", ""), "exit 3");
    }

    #[test]
    fn test_restart_output_tails_multibyte_text_without_panic() {
        // 1000 two-byte characters and one ASCII byte: the cut falls inside a character.
        let long = format!("{}x", "я".repeat(1000));
        let shown = restart_output(0, &long, "");
        assert!(shown.len() <= RESTART_OUTPUT_BYTES);
        assert!(shown.ends_with('x'));
    }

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
    fn test_filter_log_lines_matches_literal_text_only() {
        assert_eq!(filter_log_lines("a.c here\nabc", "a.c", 10), "a.c here");
    }

    #[test]
    fn test_filter_log_lines_ignores_case() {
        assert_eq!(
            filter_log_lines("ERROR one\ninfo two", "error", 10),
            "ERROR one"
        );
    }

    #[test]
    fn test_filter_log_lines_keeps_last_matches_in_order() {
        assert_eq!(filter_log_lines("e1\ne2\ne3", "e", 2), "e2\ne3");
    }

    #[test]
    fn test_filter_log_lines_empty_needle_keeps_recent_lines() {
        assert_eq!(filter_log_lines("a\nb\nc", "", 2), "b\nc");
    }

    #[test]
    fn test_filter_log_lines_zero_limit_returns_empty() {
        assert_eq!(filter_log_lines("a\nb", "", 0), "");
    }

    #[test]
    fn test_filter_log_lines_treats_shell_syntax_as_text() {
        let needle = "x'; touch /tmp/pwned; '";
        assert_eq!(filter_log_lines("ok line", needle, 10), "");
    }

    #[test]
    fn test_filter_log_lines_matches_cyrillic_case_insensitively() {
        assert_eq!(
            filter_log_lines("ОШИБКА запуска\nok", "ошибка", 10),
            "ОШИБКА запуска"
        );
    }

    #[test]
    fn test_parse_config_reads_listed_allowed_users() {
        let config = parse_config("bot:\n  allowed_users: [42]\n").expect("valid config");
        assert_eq!(config.bot.allowed_users, vec![42]);
    }

    #[test]
    fn test_parse_config_misspelled_allowed_users_key_is_an_error() {
        assert!(parse_config("bot:\n  allowed_user: [42]\n").is_err());
    }

    #[test]
    fn test_read_config_missing_file_is_an_error() {
        assert!(read_config("/nonexistent/devops-bot-config.yml").is_err());
    }

    #[test]
    fn test_shipped_config_alone_grants_no_access() {
        let config =
            parse_config(include_str!("../../../devops_bot.yml")).expect("shipped config parses");
        assert!(OperatorAllowlist::from_sources(
            &config.bot.allowed_users,
            None,
            ALLOWED_USERS_ENV
        )
        .is_err());
    }

    #[test]
    fn test_parse_config_rejects_malformed_yaml() {
        assert!(parse_config("bot: [unclosed").is_err());
    }

    #[test]
    fn test_parse_config_accepts_positive_service_timeout() {
        let yaml = "services:\n  n8n:\n    kind: http\n    timeout: 5\n";
        assert!(parse_config(yaml).is_ok());
    }

    #[test]
    fn test_parse_config_rejects_negative_service_timeout() {
        let yaml = "services:\n  n8n:\n    kind: http\n    timeout: -1\n";
        assert!(parse_config(yaml).is_err());
    }

    #[test]
    fn expands_env_placeholders_in_yaml_values() {
        let _guard = EnvGuard::set("N8N_RESTART_COMMAND", "echo restart");

        let expanded = expand_env_vars("restart_command: ${N8N_RESTART_COMMAND}");

        assert_eq!(expanded, "restart_command: echo restart");
    }
}
