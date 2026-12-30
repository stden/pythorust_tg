//! Community Game Bot (Rust)
//!
//! Bot for vibe-coding parties: lobby launch, answer collection, voting, and
//! user/message logging in MySQL.

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures::{FutureExt, StreamExt};
use rand::seq::IndexedRandom;
use std::collections::{HashMap, HashSet};
use std::future::{pending, Future};
use std::time::Duration;
use telegram_reader::mysql_async::{prelude::*, Pool};
use telegram_reader::runtime;
use teloxide::prelude::*;
use teloxide::types::{
    AllowedUpdate, CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, Message,
    UpdateKind, User,
};
use teloxide::update_listeners::{AsUpdateStream, Polling, UpdateListener};
use tokio::time::{sleep_until, timeout_at, Instant};

const DEFAULT_BOT_NAME: &str = "CommunityGameBot";

fn bot_name() -> String {
    std::env::var("COMMUNITY_GAME_BOT_NAME").unwrap_or_else(|_| DEFAULT_BOT_NAME.to_string())
}

const PROMPTS: &[&str] = &[
    "Собери вайб-спринт: цвет, звук, движение. 3 строки, 1 эмодзи максимум.",
    "Код настроения для утреннего созвона: подсвети страх, цель и одну шутку.",
    "Архитектура пруда: три узла (ритм, поток, фокус) и как они синхронизируются.",
    "Напиши ритуал деплоя в стиле хайку: причина, действие, откат.",
    "Подготовь вайб-карту спринта: риск, яркое событие и скрытый баг.",
    "Сделай MIDI-настроение: темп, инструмент, первая нота — всё в тексте.",
    "Опиши \"идеальный вечер кодера\" в формате JSON из 3 ключей.",
    "Сборка команды мечты: роли трёх коев и их короткие суперсилы.",
    "Спринт без дедлайнов: как понять, что ты в потоке? Дай чеклист.",
    "Набросай эмодзи-протокол стендапа: статус, блокер, хайлайт.",
];

struct AppState {
    db: MySqlLogger,
    games: HashMap<i64, GameState>,
    round_duration: Duration,
    vote_duration: Duration,
    allowed_users: HashSet<i64>,
}

struct GameState {
    host_id: i64,
    players: HashMap<i64, String>,
    scores: HashMap<i64, i32>,
    round: Option<VibeRound>,
}

enum RoundStatus {
    Collecting,
    Voting,
}

struct VibeRound {
    round_id: String,
    prompt: String,
    submissions: HashMap<i64, String>,
    voter_choice: HashMap<i64, i64>,
    // Armed after the announcement, removed with the round on restart/stop.
    deadline: Option<Instant>,
    status: RoundStatus,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt::init();

    let token = std::env::var("COMMUNITY_GAME_BOT_TOKEN")
        .map_err(|_| anyhow!("COMMUNITY_GAME_BOT_TOKEN not set in environment"))?;
    let api_id: i32 = std::env::var("TELEGRAM_API_ID")
        .context("TELEGRAM_API_ID not set")?
        .parse()
        .context("Invalid TELEGRAM_API_ID")?;
    let api_hash = std::env::var("TELEGRAM_API_HASH").context("TELEGRAM_API_HASH not set")?;

    let round_duration = env_or_default("VIBE_ROUND_DURATION", 90);
    let vote_duration = env_or_default("VIBE_VOTE_DURATION", 45);
    let allowed_users = parse_allowed_users();

    let drain = runtime::drain_timeout()?;
    let mut state = AppState {
        db: MySqlLogger::new().await?,
        games: HashMap::new(),
        round_duration: Duration::from_secs(round_duration),
        vote_duration: Duration::from_secs(vote_duration),
        allowed_users,
    };

    let bot = Bot::new(token);

    // Create the client session (grammers requires API ID/HASH even for bots).
    // Teloxide handles polling internally; API credentials are required for consistency
    // with the rest of the project tooling.
    let _ = (api_id, api_hash); // silence unused if only token is used by teloxide

    runtime::with_metrics(run(&bot, &mut state, drain)).await
}

/// A single owner handles messages, callbacks and round transitions. Fetching
/// just one update keeps the acknowledgement offset behind the current handler
/// and applies backpressure even if MySQL or Telegram is slow.
async fn run(bot: &Bot, state: &mut AppState, drain: Duration) -> Result<()> {
    let shutdown = runtime::shutdown();
    tokio::pin!(shutdown);
    let mut polling = tokio::select! {
        biased;
        signal = &mut shutdown => return signal,
        setup = async {
            bot.get_me().await?;
            let listener = Polling::builder(bot.clone())
                .timeout(Duration::from_secs(10))
                .limit(1)
                .allowed_updates(vec![AllowedUpdate::Message, AllowedUpdate::CallbackQuery])
                .delete_webhook()
                .await
                .build();
            Ok::<_, teloxide::RequestError>(listener)
        } => setup.context("Community bot startup failed")?,
    };
    let stop = polling.stop_token();
    let updates = polling.as_stream();
    tokio::pin!(updates);
    let deadline = loop {
        let work = tokio::select! {
            biased;
            signal = &mut shutdown => {
                signal?;
                break Instant::now() + drain;
            }
            chat = next_round(&state.games) => handle_timer(bot, state, chat).left_future(),
            update = updates.next() => match update.context("Community bot polling stopped")? {
                Ok(update) => handle_update(bot, state, update).right_future(),
                Err(error) => {
                    tracing::warn!(%error, "Community bot polling failed, backing off");
                    continue;
                }
            },
        };
        if let Some(deadline) = complete_work(work, &mut shutdown, drain).await? {
            break deadline;
        }
    };

    // Teloxide performs one last zero-timeout request with the completed
    // update's offset. No new work is accepted during shutdown.
    stop.stop();
    match timeout_at(deadline, updates.next())
        .await
        .context("Timed out acknowledging the last community update")?
    {
        None => Ok(()),
        Some(Err(error)) => Err(error).context("Failed to acknowledge the last community update"),
        Some(Ok(_)) => Err(anyhow!("Unexpected buffered community update on shutdown")),
    }
}

/// A signal stops polling immediately. Let the accepted event and the final
/// acknowledgement share a single deadline. On timeout, surface the uncertain
/// outcome and leave the update unacknowledged.
async fn complete_work(
    work: impl Future<Output = Result<()>>,
    shutdown: &mut (impl Future<Output = Result<()>> + Unpin),
    drain: Duration,
) -> Result<Option<Instant>> {
    tokio::pin!(work);
    tokio::select! {
        biased;
        signal = shutdown => {
            let deadline = Instant::now() + drain;
            timeout_at(deadline, work).await
                .context("Community bot drain expired. Check external write outcomes before retrying")??;
            signal?;
            Ok(Some(deadline))
        }
        result = &mut work => result.map(|()| None),
    }
}

async fn handle_update(bot: &Bot, state: &mut AppState, update: Update) -> Result<()> {
    match update.kind {
        UpdateKind::Message(msg) => handle_message(bot, state, msg).await?,
        UpdateKind::CallbackQuery(query) => handle_callback(bot, state, query).await?,
        _ => {}
    }
    Ok(())
}

async fn handle_message(bot: &Bot, state: &mut AppState, msg: Message) -> Result<()> {
    let chat_id = msg.chat.id;
    let text = match msg.text() {
        Some(t) => t.trim(),
        None => return Ok(()),
    };

    let user_id = msg
        .from
        .as_ref()
        .map(|u| u.id.0 as i64)
        .unwrap_or(chat_id.0);
    let user_name = display_name(msg.from.as_ref());

    state.db.save_user_if_needed(msg.from.as_ref()).await;
    state
        .db
        .log_message(
            msg.id.0 as i64,
            user_id,
            "incoming",
            text,
            msg.reply_to_message().map(|m| m.id.0 as i64),
        )
        .await;

    let reply = if is_command(text, "start") || is_command(text, "help") {
        "👋 Я Community Game Bot. Запускаю вайбкодинг-пати, собираю ответы и считаю голоса.\n\
                     \nЧто умею:\n\
                     • Запускать лобби и собирать игроков (/vibe_game, /vibe_join)\n\
                     • Давать промпты и собирать ответы (/vibe_round, /vibe <текст> или >vibe <текст>)\n\
                     • Запускать голосование кнопками и выбирать победителя\n\
                     • Вести счёт и показывать таблицу (/vibe_score)\n\
                     • Останавливать игру (/vibe_stop)\n\
                     \nКак начать: введите /vibe_game, затем приглашайте игроков командой /vibe_join и стартуйте раунд /vibe_round.".to_owned()
    } else if is_command(text, "vibe_game") {
        if !state.allowed_users.is_empty() && !state.allowed_users.contains(&user_id) {
            "⛔ Доступ запрещен для этой команды.".to_owned()
        } else {
            start_game(state, chat_id, user_id, &user_name)
        }
    } else if is_command(text, "vibe_join") {
        join_game(state, chat_id, user_id, &user_name)
    } else if is_command(text, "vibe_stop") {
        stop_game(state, chat_id, user_id)
    } else if is_command(text, "vibe_score") {
        show_scores(state, chat_id)
    } else if is_command(text, "vibe_round") {
        let round_id = format!(
            "{}-{}",
            chat_id.0,
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        start_round(state, chat_id, user_id, random_prompt(), round_id)
    } else if let Some(submission) = extract_submission(text) {
        submit_vibe(state, chat_id, user_id, &user_name, submission)
    } else {
        return Ok(());
    };

    if let Err(error) = send_and_log(
        bot,
        state,
        chat_id,
        user_id,
        &reply,
        Some(msg.id.0 as i64),
        None,
    )
    .await
    {
        tracing::error!(%chat_id, %error, "Failed to send community reply");
    }
    arm_round(state, chat_id)
}

async fn handle_callback(
    bot: &Bot,
    state: &mut AppState,
    query: CallbackQuery,
) -> ResponseResult<()> {
    let data = match &query.data {
        Some(d) => d,
        None => return Ok(()),
    };

    if !data.starts_with("vote|") {
        return Ok(());
    }

    let parts: Vec<&str> = data.split('|').collect();
    if parts.len() != 3 {
        return Ok(());
    }

    let round_id = parts[1].to_string();
    let target_id: i64 = match parts[2].parse() {
        Ok(id) => id,
        Err(_) => return Ok(()),
    };

    let voter_id = query.from.id.0 as i64;
    let (chat_id, message_id) = match query.message {
        Some(ref msg) => (msg.chat().id, msg.id()),
        None => return Ok(()),
    };

    let mut new_markup = None;
    let mut new_text = None;
    let mut answer_text = "Голос принят ✅".to_string();

    {
        if let Some(game) = state.games.get_mut(&chat_id.0) {
            if let Some(round) = &mut game.round {
                if round.round_id == round_id {
                    if matches!(round.status, RoundStatus::Voting) {
                        round.voter_choice.insert(voter_id, target_id);
                        new_text = Some(vote_message_text(&game.players, round));
                        new_markup = Some(vote_markup(&game.players, round));
                    } else {
                        answer_text = "Раунд закрыт.".to_string();
                    }
                }
            }
        }
    }

    if let Some(text) = new_text {
        let markup = new_markup.unwrap_or_else(InlineKeyboardMarkup::default);
        if let Err(err) = bot
            .edit_message_text(chat_id, message_id, text.clone())
            .reply_markup(markup)
            .await
        {
            tracing::error!("Failed to edit vote message: {err}");
        }
        if let Err(err) = bot
            .answer_callback_query(query.id.clone())
            .text(answer_text)
            .await
        {
            tracing::error!("Failed to answer callback: {err}");
        }
    } else if let Err(err) = bot
        .answer_callback_query(query.id.clone())
        .text("Раунд уже закрыт.")
        .await
    {
        tracing::error!("Failed to answer callback (closed): {err}");
    }

    Ok(())
}

fn arm_round(state: &mut AppState, chat_id: ChatId) -> Result<()> {
    if let Some(round) = state
        .games
        .get_mut(&chat_id.0)
        .and_then(|game| game.round.as_mut())
    {
        if round.deadline.is_none() {
            let delay = match round.status {
                RoundStatus::Collecting => state.round_duration,
                RoundStatus::Voting => state.vote_duration,
            };
            round.deadline = Some(
                Instant::now()
                    .checked_add(delay)
                    .context("Invalid game duration")?,
            );
        }
    }
    Ok(())
}

async fn next_round(games: &HashMap<i64, GameState>) -> ChatId {
    let next = games
        .iter()
        .filter_map(|(&chat, game)| Some((game.round.as_ref()?.deadline?, chat)))
        .min();
    match next {
        Some((deadline, chat)) => {
            sleep_until(deadline).await;
            ChatId(chat)
        }
        None => pending().await,
    }
}

async fn handle_timer(bot: &Bot, state: &mut AppState, chat_id: ChatId) -> Result<()> {
    let Some((text, markup)) = state.games.get_mut(&chat_id.0).and_then(advance_round) else {
        return Ok(());
    };
    if let Err(error) = send_and_log(bot, state, chat_id, chat_id.0, &text, None, markup).await {
        // Telegram may already have accepted the send. Keep the voting window
        // open and close it normally, without blindly resending the message.
        tracing::error!(%chat_id, %error, "Failed to send round announcement");
    }
    arm_round(state, chat_id)
}

fn advance_round(game: &mut GameState) -> Option<(String, Option<InlineKeyboardMarkup>)> {
    let round = game.round.as_mut()?;
    if matches!(round.status, RoundStatus::Collecting) {
        round.status = RoundStatus::Voting;
        round.deadline = None;
        return Some((
            vote_message_text(&game.players, round),
            Some(vote_markup(&game.players, round)),
        ));
    }

    let round = game.round.take()?;
    let summary = finalize_round(&mut game.scores, &game.players, &round);
    let scoreboard = format_scores(&game.scores, &game.players);
    Some((format!("{summary}\n\nНовый счёт:\n{scoreboard}"), None))
}

fn finalize_round(
    scores: &mut HashMap<i64, i32>,
    players: &HashMap<i64, String>,
    round: &VibeRound,
) -> String {
    if round.voter_choice.is_empty() {
        return "Голоса не получены. Очки не начислены.".to_string();
    }

    let mut tally: HashMap<i64, i32> = HashMap::new();
    for target in round.voter_choice.values() {
        *tally.entry(*target).or_insert(0) += 1;
    }

    let max_votes = tally.values().copied().max().unwrap_or(0);
    let winners: Vec<i64> = tally
        .iter()
        .filter_map(|(uid, votes)| {
            if *votes == max_votes {
                Some(*uid)
            } else {
                None
            }
        })
        .collect();

    for uid in &winners {
        *scores.entry(*uid).or_insert(0) += 1;
    }

    let winner_names = winners
        .iter()
        .map(|uid| players.get(uid).cloned().unwrap_or_else(|| uid.to_string()))
        .collect::<Vec<_>>()
        .join(", ");

    format!("🏅 Побеждает: {winner_names} ({max_votes} голосов).")
}

fn start_game(state: &mut AppState, chat_id: ChatId, host_id: i64, host_name: &str) -> String {
    let games = &mut state.games;
    let mut game = GameState {
        host_id,
        players: HashMap::new(),
        scores: HashMap::new(),
        round: None,
    };
    game.players.insert(host_id, host_name.to_string());
    games.insert(chat_id.0, game);

    format!(
        "🚀 Вайб-пати запущена. Хост: {}\nЖмите /vibe_join, чтобы зайти. Хост стартует раунды командой /vibe_round.",
        host_name
    )
}

fn join_game(state: &mut AppState, chat_id: ChatId, user_id: i64, user_name: &str) -> String {
    let games = &mut state.games;
    if let Some(game) = games.get_mut(&chat_id.0) {
        game.players.insert(user_id, user_name.to_string());
        format!("🤝 {} в лобби. Готовим вайбы!", user_name)
    } else {
        "Сначала запусти игру командой /vibe_game.".to_string()
    }
}

fn stop_game(state: &mut AppState, chat_id: ChatId, user_id: i64) -> String {
    let games = &mut state.games;
    if let Some(game) = games.get(&chat_id.0) {
        if game.host_id != user_id {
            return "Только хост может завершить игру.".to_string();
        }
    } else {
        return "Игра ещё не запущена.".to_string();
    }

    games.remove(&chat_id.0);
    "🛑 Игра остановлена.".to_string()
}

fn show_scores(state: &AppState, chat_id: ChatId) -> String {
    let games = &state.games;
    if let Some(game) = games.get(&chat_id.0) {
        let scoreboard = format_scores(&game.scores, &game.players);
        format!("🏆 Таблица очков:\n{}", scoreboard)
    } else {
        "Игра не запущена. /vibe_game чтобы начать.".to_string()
    }
}

fn start_round(
    state: &mut AppState,
    chat_id: ChatId,
    user_id: i64,
    prompt: String,
    round_id: String,
) -> String {
    let games = &mut state.games;

    let Some(game) = games.get_mut(&chat_id.0) else {
        return "Сначала запусти игру: /vibe_game.".to_string();
    };

    if game.host_id != user_id {
        return "Только хост может стартовать раунд.".to_string();
    }

    game.round = Some(VibeRound {
        round_id,
        prompt: prompt.clone(),
        submissions: HashMap::new(),
        voter_choice: HashMap::new(),
        deadline: None,
        status: RoundStatus::Collecting,
    });

    format!(
        "🎯 Новый раунд!\nПромпт: {prompt}\n\nОтправь свой ответ: /vibe <текст> или >vibe <текст>\nУ тебя {} секунд.",
        state.round_duration.as_secs()
    )
}

fn submit_vibe(
    state: &mut AppState,
    chat_id: ChatId,
    user_id: i64,
    user_name: &str,
    text: &str,
) -> String {
    let games = &mut state.games;
    let Some(game) = games.get_mut(&chat_id.0) else {
        return "Сначала запусти игру командой /vibe_game.".to_string();
    };

    let Some(round) = game.round.as_mut() else {
        return "Сейчас нет активного сбора ответов. Хост: /vibe_round.".to_string();
    };

    if !matches!(round.status, RoundStatus::Collecting) {
        return "Сбор ответов закрыт. Жди голосование.".to_string();
    }

    game.players.insert(user_id, user_name.to_string());
    round.submissions.insert(user_id, text.trim().to_string());

    format!("✅ {user_name}, твой вайб записан.")
}

fn vote_message_text(players: &HashMap<i64, String>, round: &VibeRound) -> String {
    let mut lines = vec![
        "🗳 Голосование за лучший вайб".to_string(),
        format!("Промпт: {}", round.prompt),
        "".to_string(),
        "Участники:".to_string(),
    ];

    for (user_id, submission) in &round.submissions {
        let name = players
            .get(user_id)
            .cloned()
            .unwrap_or_else(|| user_id.to_string());
        let preview = preview_text(submission, 140);
        lines.push(format!("• {name}: {preview}"));
    }

    lines.push("".to_string());
    lines.push("Нажми кнопку, чтобы проголосовать.".to_string());

    lines.join("\n")
}

fn vote_markup(players: &HashMap<i64, String>, round: &VibeRound) -> InlineKeyboardMarkup {
    let votes = {
        let mut counts = HashMap::new();
        for target in round.voter_choice.values() {
            *counts.entry(*target).or_insert(0) += 1;
        }
        counts
    };

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    let mut current_row: Vec<InlineKeyboardButton> = Vec::new();

    for user_id in round.submissions.keys() {
        let label = players
            .get(user_id)
            .cloned()
            .unwrap_or_else(|| user_id.to_string());
        let count = votes.get(user_id).copied().unwrap_or(0);
        let text = format!("За {label} ({count})");
        let data = format!("vote|{}|{}", round.round_id, user_id);
        current_row.push(InlineKeyboardButton::callback(text, data));

        if current_row.len() == 2 {
            rows.push(current_row);
            current_row = Vec::new();
        }
    }

    if !current_row.is_empty() {
        rows.push(current_row);
    }

    InlineKeyboardMarkup::new(rows)
}

fn format_scores(scores: &HashMap<i64, i32>, players: &HashMap<i64, String>) -> String {
    if scores.is_empty() {
        return "Пока 0:0. Бросай /vibe_round, чтобы начать.".to_string();
    }

    let mut items: Vec<(i64, i32)> = scores.iter().map(|(k, v)| (*k, *v)).collect();
    items.sort_by_key(|x| std::cmp::Reverse(x.1));

    items
        .iter()
        .map(|(uid, pts)| {
            let name = players.get(uid).cloned().unwrap_or_else(|| uid.to_string());
            format!("{name} — {pts}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn preview_text(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        return text.to_string();
    }
    let mut result = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i >= max_len {
            result.push('…');
            break;
        }
        result.push(ch);
    }
    result
}

fn is_command(text: &str, name: &str) -> bool {
    let base = format!("/{name}");
    text == base || text.starts_with(&(base.clone() + " ")) || text.starts_with(&(base + "@"))
}

fn extract_submission(text: &str) -> Option<&str> {
    if let Some(rest) = text.strip_prefix("/vibe") {
        let mention = format!("@{}", bot_name());
        let rest = rest.strip_prefix(&mention).unwrap_or(rest).trim_start();
        if rest.is_empty() {
            None
        } else {
            Some(rest)
        }
    } else if let Some(rest) = text.strip_prefix(">vibe") {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    } else {
        None
    }
}

fn display_name(user: Option<&User>) -> String {
    match user {
        Some(u) => {
            if !u.first_name.is_empty() {
                return u.first_name.clone();
            }
            if let Some(username) = &u.username {
                if !username.is_empty() {
                    return username.clone();
                }
            }
            u.id.0.to_string()
        }
        None => "Игрок".to_string(),
    }
}

fn random_prompt() -> String {
    let mut rng = rand::rng();
    PROMPTS
        .choose(&mut rng)
        .unwrap_or(&"Придумай свой вайб-код!")
        .to_string()
}

fn env_or_default(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn parse_allowed_users() -> HashSet<i64> {
    std::env::var("COMMUNITY_GAME_ALLOWED_USERS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect()
}

async fn send_and_log(
    bot: &Bot,
    state: &AppState,
    chat_id: ChatId,
    user_id: i64,
    text: &str,
    reply_to: Option<i64>,
    markup: Option<InlineKeyboardMarkup>,
) -> ResponseResult<Message> {
    let mut req = bot.send_message(chat_id, text.to_string());
    if let Some(m) = markup {
        req = req.reply_markup(m);
    }

    let sent = req.await?;
    state
        .db
        .log_message(sent.id.0 as i64, user_id, "outgoing", text, reply_to)
        .await;
    Ok(sent)
}

struct MySqlLogger {
    pool: Pool,
    bot_name: String,
}

impl MySqlLogger {
    async fn new() -> Result<Self> {
        let host = std::env::var("MYSQL_HOST").unwrap_or_else(|_| "localhost".to_string());
        let port: u16 = std::env::var("MYSQL_PORT")
            .unwrap_or_else(|_| "3306".to_string())
            .parse()
            .unwrap_or(3306);
        let database =
            std::env::var("MYSQL_DATABASE").unwrap_or_else(|_| "pythorust_tg".to_string());
        let user = std::env::var("MYSQL_USER").unwrap_or_else(|_| "pythorust_tg".to_string());
        let password = std::env::var("MYSQL_PASSWORD").unwrap_or_default();

        let opts = mysql_async::OptsBuilder::default()
            .ip_or_hostname(host)
            .tcp_port(port)
            .db_name(Some(database))
            .user(Some(user))
            .pass(Some(password));

        let pool = Pool::new(opts);
        Ok(Self {
            pool,
            bot_name: bot_name(),
        })
    }

    async fn save_user_if_needed(&self, user: Option<&User>) {
        let Some(u) = user else { return };
        let query = r#"
            INSERT INTO bot_users (id, username, first_name, last_name, language_code, is_premium, is_bot)
            VALUES (:id, :username, :first_name, :last_name, :language_code, :is_premium, :is_bot)
            ON DUPLICATE KEY UPDATE
                username = VALUES(username),
                first_name = VALUES(first_name),
                last_name = VALUES(last_name),
                language_code = VALUES(language_code),
                is_premium = VALUES(is_premium),
                last_seen_at = CURRENT_TIMESTAMP
        "#;

        let params = params! {
            "id" => u.id.0 as i64,
            "username" => u.username.clone().unwrap_or_default(),
            "first_name" => u.first_name.clone(),
            "last_name" => u.last_name.clone().unwrap_or_default(),
            "language_code" => u.language_code.clone().unwrap_or_default(),
            "is_premium" => u.is_premium,
            "is_bot" => u.is_bot,
        };

        if let Ok(mut conn) = self.pool.get_conn().await {
            let _ = conn.exec_drop(query, params).await;
        }
    }

    async fn log_message(
        &self,
        message_id: i64,
        user_id: i64,
        direction: &str,
        text: &str,
        reply_to: Option<i64>,
    ) {
        if direction != "incoming" && direction != "outgoing" {
            return;
        }

        let query = r#"
            INSERT INTO bot_messages
            (telegram_message_id, user_id, bot_name, direction, message_text, reply_to_message_id)
            VALUES (:message_id, :user_id, :bot_name, :direction, :message_text, :reply_to)
        "#;

        let params = params! {
            "message_id" => message_id,
            "user_id" => user_id,
            "bot_name" => self.bot_name.clone(),
            "direction" => direction.to_string(),
            "message_text" => text.to_string(),
            "reply_to" => reply_to,
        };

        if let Ok(mut conn) = self.pool.get_conn().await {
            let _ = conn.exec_drop(query, params).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use tokio::time::{advance, sleep};

    fn game_state() -> AppState {
        // A pool is lazy. These state transitions never request a connection.
        AppState {
            db: MySqlLogger {
                pool: Pool::new(mysql_async::Opts::default()),
                bot_name: DEFAULT_BOT_NAME.into(),
            },
            games: HashMap::new(),
            round_duration: Duration::from_secs(90),
            vote_duration: Duration::from_secs(45),
            allowed_users: HashSet::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn announcements_start_two_distinct_deadlines_and_score_once() -> Result<()> {
        let mut state = game_state();
        let chat = ChatId(12);
        start_game(&mut state, chat, 1, "Alice");
        start_round(&mut state, chat, 1, "Question".into(), "first".into());
        assert!(next_round(&state.games).now_or_never().is_none());
        arm_round(&mut state, chat)?;
        advance(Duration::from_secs(80)).await;
        submit_vibe(&mut state, chat, 2, "Bob", "Answer");
        arm_round(&mut state, chat)?;
        // A submission must not reset the clock.
        advance(Duration::from_secs(10)).await;
        assert_eq!(next_round(&state.games).now_or_never(), Some(chat));
        let (vote, markup) = advance_round(state.games.get_mut(&chat.0).unwrap()).unwrap();
        assert!(vote.contains("Bob: Answer"));
        assert_eq!(markup.unwrap().inline_keyboard.len(), 1);
        assert!(next_round(&state.games).now_or_never().is_none());
        arm_round(&mut state, chat)?;
        advance(Duration::from_secs(44)).await;
        assert!(next_round(&state.games).now_or_never().is_none());
        advance(Duration::from_secs(1)).await;
        assert_eq!(next_round(&state.games).now_or_never(), Some(chat));
        let game = state.games.get_mut(&chat.0).unwrap();
        game.round.as_mut().unwrap().voter_choice.insert(1, 2);
        let (summary, buttons) = advance_round(game).unwrap();
        assert!(summary.contains("Bob — 1"));
        assert!(buttons.is_none());
        assert!(advance_round(game).is_none());
        assert_eq!(game.scores[&2], 1);
        assert!(next_round(&state.games).now_or_never().is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_or_replacing_a_game_cancels_the_previous_deadline() -> Result<()> {
        let mut state = game_state();
        for chat in [ChatId(4), ChatId(5)] {
            start_game(&mut state, chat, 1, "Alice");
            start_round(&mut state, chat, 1, "Old".into(), "old".into());
            arm_round(&mut state, chat)?;
        }
        advance(Duration::from_secs(60)).await;
        stop_game(&mut state, ChatId(4), 1);
        start_round(&mut state, ChatId(5), 1, "New".into(), "new".into());
        arm_round(&mut state, ChatId(5))?;
        advance(Duration::from_secs(30)).await;
        assert!(next_round(&state.games).now_or_never().is_none());
        advance(Duration::from_secs(60)).await;
        assert_eq!(next_round(&state.games).now_or_never(), Some(ChatId(5)));
        start_game(&mut state, ChatId(5), 2, "Bob");
        assert!(next_round(&state.games).now_or_never().is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_finishes_the_current_write_and_shares_the_remaining_deadline() -> Result<()> {
        let mut writes = 0;
        let work = async {
            sleep(Duration::from_secs(6)).await;
            writes += 1;
            Ok(())
        };
        let shutdown = async {
            sleep(Duration::from_secs(2)).await;
            Ok(())
        };
        tokio::pin!(shutdown);
        let deadline = complete_work(work, &mut shutdown, Duration::from_secs(10))
            .await?
            .unwrap();
        assert_eq!(writes, 1);
        assert_eq!(deadline - Instant::now(), Duration::from_secs(6));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_reports_an_ambiguous_write_and_leaves_no_running_work() {
        let (done, receiver) = tokio::sync::oneshot::channel();
        let work = async move {
            sleep(Duration::from_secs(60)).await;
            let _ = done.send(());
            Ok(())
        };
        let err = complete_work(work, &mut ready(Ok(())), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("external write outcomes"));
        advance(Duration::from_secs(60)).await;
        assert!(receiver.await.is_err());
    }

    #[tokio::test]
    async fn event_failure_is_visible_during_polling_and_drain() {
        let drain = Duration::from_secs(5);
        let work = || ready(Err(anyhow!("event failed")));
        let polling = complete_work(work(), &mut pending(), drain).await;
        let stopping = complete_work(work(), &mut ready(Ok(())), drain).await;
        for result in [polling, stopping] {
            assert_eq!(result.unwrap_err().to_string(), "event failed");
        }
        let result = complete_work(ready(Ok(())), &mut pending(), drain).await;
        assert!(result.unwrap().is_none());
    }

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
    fn bot_name_uses_env_value() {
        let _guard = EnvGuard::set("COMMUNITY_GAME_BOT_NAME", "EnvCommunityBot");

        assert_eq!(bot_name(), "EnvCommunityBot");
    }

    #[test]
    fn pure_game_lifecycle_and_helpers_cover_all_branches() {
        let mut state = AppState {
            db: MySqlLogger {
                pool: Pool::new(mysql_async::OptsBuilder::default().ip_or_hostname("127.0.0.1")),
                bot_name: "test".into(),
            },
            games: HashMap::new(),
            round_duration: Duration::from_secs(10),
            vote_duration: Duration::from_secs(10),
            allowed_users: HashSet::new(),
        };
        let chat = ChatId(42);

        // Before game starts
        assert!(join_game(&mut state, chat, 2, "Bob").contains("/vibe_game"));
        assert!(stop_game(&mut state, chat, 1).contains("не запущена"));
        assert!(show_scores(&state, chat).contains("/vibe_game"));
        assert!(start_round(&mut state, chat, 1, "p".into(), "r1".into()).contains("/vibe_game"));
        assert!(submit_vibe(&mut state, chat, 2, "Bob", "hi").contains("/vibe_game"));

        // Start game & join
        assert!(start_game(&mut state, chat, 1, "Alice").contains("Alice"));
        assert!(join_game(&mut state, chat, 2, "Bob").contains("Bob"));
        assert!(show_scores(&state, chat).contains("0:0"));
        assert!(submit_vibe(&mut state, chat, 2, "Bob", "hi").contains("нет активного"));

        // Non-host cannot stop or start round
        assert!(stop_game(&mut state, chat, 2).contains("Только хост"));
        assert!(start_round(&mut state, chat, 2, "p".into(), "r1".into()).contains("Только хост"));

        // Start round & submit vibes
        assert!(
            start_round(&mut state, chat, 1, "Cyberpunk".into(), "r1".into())
                .contains("Новый раунд")
        );
        assert!(submit_vibe(&mut state, chat, 1, "Alice", "neon rain").contains("записан"));
        assert!(submit_vibe(&mut state, chat, 2, "Bob", "chrome").contains("записан"));
        assert!(submit_vibe(&mut state, chat, 3, "Cara", "laser").contains("записан"));

        // Arm round (collecting) and advance Collecting -> Voting
        arm_round(&mut state, chat).unwrap();
        let (vote_text, markup) = advance_round(state.games.get_mut(&chat.0).unwrap()).unwrap();
        assert!(vote_text.contains("Cyberpunk"));
        assert!(markup.is_some());
        assert!(submit_vibe(&mut state, chat, 4, "Dan", "late").contains("закрыт"));

        // Finalize with no votes
        {
            let g = state.games.get_mut(&chat.0).unwrap();
            let empty_round = VibeRound {
                round_id: "empty".into(),
                prompt: "p".into(),
                submissions: HashMap::new(),
                voter_choice: HashMap::new(),
                deadline: None,
                status: RoundStatus::Voting,
            };
            assert!(finalize_round(&mut g.scores, &g.players, &empty_round).contains("не получены"));
            g.round.as_mut().unwrap().voter_choice.insert(1, 2);
            g.round.as_mut().unwrap().voter_choice.insert(3, 2);
            g.round.as_mut().unwrap().voter_choice.insert(2, 999);
        }
        arm_round(&mut state, chat).unwrap();
        let (summary, end_markup) = advance_round(state.games.get_mut(&chat.0).unwrap()).unwrap();
        assert!(summary.contains("Bob"));
        assert!(end_markup.is_none());
        assert!(show_scores(&state, chat).contains("Bob — 1"));
        assert!(advance_round(state.games.get_mut(&chat.0).unwrap()).is_none());
        assert!(stop_game(&mut state, chat, 1).contains("остановлена"));

        // Helper functions
        assert_eq!(preview_text("short", 10), "short");
        assert_eq!(preview_text("abcdef", 3), "abc…");
        assert!(is_command("/vibe", "vibe"));
        assert!(is_command("/vibe hi", "vibe"));
        assert!(is_command("/vibe@mybot", "vibe"));
        assert!(!is_command("/vibe_other", "vibe"));
        assert_eq!(extract_submission("/vibe cool"), Some("cool"));
        assert_eq!(extract_submission("/vibe   "), None);
        assert_eq!(extract_submission("nope"), None);
        assert!(!random_prompt().is_empty());

        let u_first = User {
            id: UserId(10),
            is_bot: false,
            first_name: "Alice".into(),
            last_name: None,
            username: Some("alice_u".into()),
            language_code: None,
            is_premium: false,
            added_to_attachment_menu: false,
        };
        let u_user = User {
            first_name: String::new(),
            ..u_first.clone()
        };
        let u_id = User {
            first_name: String::new(),
            username: None,
            ..u_first.clone()
        };
        assert_eq!(display_name(Some(&u_first)), "Alice");
        assert_eq!(display_name(Some(&u_user)), "alice_u");
        assert_eq!(display_name(Some(&u_id)), "10");
        assert_eq!(display_name(None), "Игрок");

        let _num = EnvGuard::set("TEST_GAME_NUM", "42");
        assert_eq!(env_or_default("TEST_GAME_NUM", 5), 42);
        let _bad = EnvGuard::set("TEST_GAME_NUM", "not-a-num");
        assert_eq!(env_or_default("TEST_GAME_NUM", 5), 5);
        let _users = EnvGuard::set("COMMUNITY_GAME_ALLOWED_USERS", "1, bad, 2, ");
        let parsed = parse_allowed_users();
        assert!(parsed.contains(&1) && parsed.contains(&2) && parsed.len() == 2);
    }
}
