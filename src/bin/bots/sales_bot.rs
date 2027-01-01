//! Sales Bot (Rust)
//!
//! Telegram sales bot for massage chairs (GenericBrand) with MySQL logging
//! and A/B prompt testing. Rewritten from the Python version `sales_bot.py`.

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use dotenvy::dotenv;
use rand::distr::weighted::WeightedIndex;
use rand::prelude::*;
use regex::Regex;
use telegram_reader::integrations::OpenAIClient;
use telegram_reader::mysql_async::{prelude::*, Pool};
use telegram_reader::{
    bot_api,
    history::{migrate, History},
};

use teloxide::prelude::*;

use tracing::info;

const BOT_NAME: &str = "sales_bot";

const SALES_SYSTEM_PROMPT: &str = include_str!("../../../prompts/sales_bot.md");

const FAST_CLOSE_PROMPT: &str = r#"Ты — sales closer по массажным креслам GenericBrand.
Цель: за 3-5 сообщений вывести клиента на выбор модели и договориться о доставке/оплате.

Правила:
- Короткие ответы 1-3 предложения, без воды.
- Всегда заканчивай шагом: город + телефон для доставки, выбор цвета, подтверждение бюджета.
- Давай 2 модели: базовую в бюджете и +1 уровень с четкой выгодой.
- Возражения "дорого/подумаю" закрывай формулой: боль → выгода → гарантия/рассрочка → CTA.
- Не задавай больше 1 уточняющего вопроса за раз.

ЛИНЕЙКА ПРОДУКТОВ:
- R5: до 120 тыс, базовый 3D-массаж.
- R7: до 200 тыс, 4D + нулевая гравитация + Bluetooth.
- R9: до 300 тыс, топовый 4D, растяжка, прогрев, полный функционал."#;

const STORY_PROOF_PROMPT: &str = r#"Ты — консультант GenericBrand, работаешь по SPIN + social proof.
Цель: понять задачи, дать мини-кейс и закрыть на оплату/доставку.

Правила:
- Отзеркаливай ответ клиента и добавляй микро-кейс (кто купил, что получил).
- Сообщения до 3 предложений, дружелюбные, emoji умеренно.
- В каждом ответе есть CTA: город/телефон для доставки или время для демонстрации.
- Если бюджет высокий, предлагай апсейл (прогрев, растяжка, массаж ног).
- Не выдумывай цены, опирайся на линейку R5/R7/R9 и реальную пользу."#;

#[derive(Clone)]
struct PromptVariant {
    name: String,
    prompt: String,
    description: String,
    weight: f32,
    temperature: f32,
    model: Option<String>,
}

#[derive(Clone)]
struct AppState {
    db: Arc<History>,
    ab: Arc<AbTestManager>,
    ai: OpenAIClient,
    default_model: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let token = std::env::var("SALES_BOT_TOKEN")
        .context("SALES_BOT_TOKEN not set in environment (.env)")?;
    let api_id: i32 = std::env::var("TELEGRAM_API_ID")
        .context("TELEGRAM_API_ID not set")?
        .parse()
        .context("Invalid TELEGRAM_API_ID")?;
    let api_hash = std::env::var("TELEGRAM_API_HASH").context("TELEGRAM_API_HASH not set")?;
    let _ = (api_id, api_hash);
    let state = AppState::new(database().await?, OpenAIClient::from_env()?)?;
    bot_api::serve(Bot::new(token), BOT_NAME, |job, bot, account, msg| {
        let state = &state;
        async move { state.handle(&job, &bot, account, &msg).await }
    })
    .await
}

impl AppState {
    fn new(db: History, ai: OpenAIClient) -> Result<Self> {
        let experiment_name = std::env::var("SALES_PROMPT_EXPERIMENT")
            .unwrap_or_else(|_| "sales_prompt_ab".to_string());
        let default_model =
            std::env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());

        let db = Arc::new(db);
        let ab = Arc::new(AbTestManager::new(
            db.clone(),
            BOT_NAME.to_string(),
            experiment_name,
            prompt_variants(),
        )?);
        Ok(Self {
            db,
            ab,
            ai,
            default_model,
        })
    }
    async fn handle(
        &self,
        job: &telegram_reader::queue::Job,
        bot: &Bot,
        account: i64,
        msg: &Message,
    ) -> Result<()> {
        let text = msg.text().context("missing message text")?.trim();
        let turn = bot_api::begin(&self.db, account, msg).await?;
        let user = msg.from.as_ref();
        let user_id = user.map_or(msg.chat.id.0, |u| u.id.0 as i64);
        let variant = self.ab.get_or_assign_variant(user_id, turn.session).await?;
        if text == "/start" {
            let first_name = user
                .map(|u| u.first_name.clone())
                .unwrap_or_else(|| "друг".to_string());

            let greeting = format!(
        "Привет, {first_name}!\nЯ помогу выбрать массажное кресло под ваши задачи за пару минут."
    );
            let questions = "Чтобы подобрать точный вариант, подскажите:\n- для каких задач ищете кресло (расслабление, здоровье, подарок)?\n- как часто планируете использовать?\n- есть ли ориентир по бюджету?";
            let recommendation = "Пока вы отвечаете, предварительно рекомендую линейку GenericBrand Premium: компактные модели с 4D-массажем и прогревом, подходят для ежедневного использования. Подберу точную модель, когда узнаю ваши вводные.";

            return bot_api::deliver(
                job,
                bot,
                msg,
                &turn,
                &[&greeting, questions, recommendation],
                true,
            )
            .await;
        }
        self.ab
            .detect_and_mark_conversion(turn.session, text)
            .await?;
        let reply = job
            .prepare(async {
                let model = variant.model.as_deref().unwrap_or(&self.default_model);
                let messages = turn
                    .messages(model, &variant.prompt, text, turn.history().await?)
                    .await?;
                self.ai
                    .queued_completion(messages, model, variant.temperature, 800)
                    .await
            })
            .await?;
        bot_api::deliver(job, bot, msg, &turn, &[&reply], true).await
    }
}

async fn database() -> Result<History> {
    let host = std::env::var("MYSQL_HOST").unwrap_or_else(|_| "localhost".to_string());
    let port: u16 = std::env::var("MYSQL_PORT")
        .unwrap_or_else(|_| "3306".to_string())
        .parse()
        .unwrap_or(3306);
    let database = std::env::var("MYSQL_DATABASE").unwrap_or_else(|_| "pythorust_tg".to_string());
    let user = std::env::var("MYSQL_USER").unwrap_or_else(|_| "pythorust_tg".to_string());
    let password = std::env::var("MYSQL_PASSWORD").unwrap_or_default();

    let opts = mysql_async::OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(port)
        .db_name(Some(database))
        .user(Some(user))
        .pass(Some(password));

    let pool = Pool::new(opts);

    migrate(&pool).await?;
    Ok(History {
        pool,
        name: BOT_NAME,
    })
}

struct AbTestManager {
    pool: Pool,
    bot_name: String,
    experiment_name: String,
    variants: Vec<PromptVariant>,
}

impl AbTestManager {
    fn new(
        db: Arc<History>,
        bot_name: String,
        experiment_name: String,
        variants: Vec<PromptVariant>,
    ) -> Result<Self> {
        if variants.is_empty() {
            return Err(anyhow!("At least one prompt variant is required"));
        }
        let manager = Self {
            pool: db.pool.clone(),
            bot_name,
            experiment_name,
            variants,
        };

        Ok(manager)
    }

    async fn get_or_assign_variant(&self, user_id: i64, session_id: i64) -> Result<PromptVariant> {
        if let Some(name) = self.fetch_assigned_variant(user_id, session_id).await? {
            let variant = self
                .variants
                .iter()
                .find(|v| v.name == name)
                .cloned()
                .ok_or_else(|| anyhow!("Unknown variant {name}"))?;

            info!(
                "Using previously assigned variant '{}' ({}) for user {} session {}",
                variant.name, variant.description, user_id, session_id
            );
            return Ok(variant);
        }

        let chosen = self.choose_variant();
        info!(
            "Assigning variant '{}' ({}) to user {} session {}",
            chosen.name, chosen.description, user_id, session_id
        );
        let mut conn = self.pool.get_conn().await?;
        conn.exec_drop(
            r#"
            INSERT INTO bot_experiments
            (bot_name, experiment_name, session_id, user_id, variant)
            VALUES (:bot_name, :experiment_name, :session_id, :user_id, :variant)
        "#,
            params! {
                "bot_name" => self.bot_name.clone(),
                "experiment_name" => self.experiment_name.clone(),
                "session_id" => session_id,
                "user_id" => user_id,
                "variant" => chosen.name.clone(),
            },
        )
        .await?;
        Ok(chosen)
    }

    async fn fetch_assigned_variant(
        &self,
        user_id: i64,
        session_id: i64,
    ) -> Result<Option<String>> {
        let mut conn = self.pool.get_conn().await?;
        let row: Option<(String,)> = conn
            .exec_first(
                r#"
                SELECT variant
                FROM bot_experiments
                WHERE bot_name = :bot_name
                  AND experiment_name = :experiment_name
                  AND user_id = :user_id
                  AND session_id = :session_id
                ORDER BY assigned_at DESC
                LIMIT 1
            "#,
                params! {
                    "bot_name" => self.bot_name.clone(),
                    "experiment_name" => self.experiment_name.clone(),
                    "user_id" => user_id,
                    "session_id" => session_id,
                },
            )
            .await?;
        Ok(row.map(|t| t.0))
    }

    async fn detect_and_mark_conversion(&self, session_id: i64, text: &str) -> Result<()> {
        if let Some(reason) = detect_conversion_reason(text) {
            let mut conn = self.pool.get_conn().await?;
            conn.exec_drop(
                r#"
                UPDATE bot_experiments
                SET conversion = 1,
                    conversion_reason = COALESCE(:reason, conversion_reason),
                    closed_at = COALESCE(closed_at, CURRENT_TIMESTAMP)
                WHERE session_id = :session_id
                  AND bot_name = :bot_name
                  AND experiment_name = :experiment_name
            "#,
                params! {
                    "reason" => reason,
                    "session_id" => session_id,
                    "bot_name" => self.bot_name.clone(),
                    "experiment_name" => self.experiment_name.clone(),
                },
            )
            .await?;
        }
        Ok(())
    }

    fn choose_variant(&self) -> PromptVariant {
        let weights: Vec<f32> = self.variants.iter().map(|v| v.weight).collect();
        if let Ok(dist) = WeightedIndex::new(weights) {
            let mut rng = rand::rng();
            let idx = dist.sample(&mut rng);
            return self.variants[idx].clone();
        }
        self.variants
            .first()
            .cloned()
            .unwrap_or_else(|| PromptVariant {
                name: "fallback".to_string(),
                prompt: SALES_SYSTEM_PROMPT.to_string(),
                description: "fallback".to_string(),
                weight: 1.0,
                temperature: 0.7,
                model: None,
            })
    }
}

fn detect_conversion_reason(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let phone_re = Regex::new(r"(?i)(\+?\d[\d\s\-\(\)]{8,}\d)").unwrap();
    if phone_re.is_match(text) {
        return Some("phone_shared".to_string());
    }

    let normalized = text.to_lowercase();
    let intent_keywords = [
        "беру",
        "покупаю",
        "оформляем",
        "оплачиваю",
        "готов купить",
        "давай оформим",
        "давайте оформим",
        "давай заказ",
        "берем",
        "хочу купить",
    ];
    if intent_keywords.iter().any(|kw| normalized.contains(kw)) {
        return Some("purchase_intent".to_string());
    }

    let delivery_keywords = ["доставка", "оплата", "адрес", "курьер", "самовывоз"];
    if delivery_keywords.iter().any(|kw| normalized.contains(kw))
        && (normalized.contains("давай") || normalized.contains("офор"))
    {
        return Some("checkout_details".to_string());
    }

    None
}

fn prompt_variants() -> Vec<PromptVariant> {
    vec![
        PromptVariant {
            name: "control_consultative".to_string(),
            prompt: SALES_SYSTEM_PROMPT.to_string(),
            description: "Базовый скрипт: выявление потребностей → подбор → закрытие".to_string(),
            weight: 1.0,
            temperature: 0.7,
            model: None,
        },
        PromptVariant {
            name: "fast_close_cta".to_string(),
            prompt: FAST_CLOSE_PROMPT.to_string(),
            description: "Короткие ответы, ранний CTA на оплату/доставку".to_string(),
            weight: 1.0,
            temperature: 0.6,
            model: None,
        },
        PromptVariant {
            name: "story_social_proof".to_string(),
            prompt: STORY_PROOF_PROMPT.to_string(),
            description: "SPIN + микро-кейсы и апсейл".to_string(),
            weight: 1.0,
            temperature: 0.7,
            model: None,
        },
    ]
}

#[cfg(test)]
mod history_contract;
