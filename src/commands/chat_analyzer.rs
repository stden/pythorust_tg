//! AI-powered chat analyzer (Rust port of `chat_analyzer.py`).
//!
//! Features:
//! - Fetch recent messages from a chat with basic filtering
//! - Format data for LLM analysis (OpenAI/Claude/Gemini/Ollama)
//! - Parse JSON response and save as JSON + Markdown reports

use crate::chat::find_chat;
use crate::integrations::{ClaudeClient, GeminiClient, OllamaClient, OpenAIClient};
use crate::reactions::count_reactions;
use crate::session::{get_client, SessionLock};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use grammers_client::peer::Peer;
use grammers_client::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

const SYSTEM_MESSAGE: &str =
    "You are an expert Telegram chat analyzer. Always respond with valid JSON that matches the requested schema.";

// Fallback prompt if prompts/chat_categorizer.md is missing.
const FALLBACK_PROMPT: &str = r#"You are a chat analyzer. Analyze the provided Telegram chat messages and provide a comprehensive analysis.

Your analysis must be in JSON format with the following structure:

{
  "category": "primary category (e.g., IT, Business, Community, Education)",
  "subcategories": ["subcategory1", "subcategory2"],
  "sentiment": "overall sentiment (positive/negative/neutral/mixed)",
  "activity_level": "activity level (high/medium/low)",
  "professionalism": "professionalism level (professional/casual/mixed)",
  "topics": [
    {
      "name": "topic name",
      "mentions": 10,
      "sentiment": "positive/negative/neutral",
      "key_message_ids": [123, 456]
    }
  ],
  "discussions": [
    {
      "title": "discussion title",
      "date": "2025-11-24",
      "participants": ["User1", "User2"],
      "messages_count": 15,
      "summary": "brief summary of discussion"
    }
  ],
  "key_participants": [
    {
      "name": "User Name",
      "message_count": 50,
      "engagement_score": 8.5
    }
  ],
  "summary": "Overall summary of the chat (2-3 sentences)",
  "insights": ["insight 1", "insight 2", "insight 3"],
  "recommendations": ["recommendation 1", "recommendation 2"]
}

Analyze the messages and provide your response in this exact JSON format."#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Markdown,
    Both,
}

impl OutputFormat {
    pub fn parse(value: &str) -> Self {
        match value.to_lowercase().as_str() {
            "json" => OutputFormat::Json,
            "markdown" | "md" => OutputFormat::Markdown,
            _ => OutputFormat::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmProvider {
    OpenAI,
    Claude,
    Gemini,
    Ollama,
}

impl LlmProvider {
    pub fn parse(value: &str) -> Self {
        match value.to_lowercase().as_str() {
            "claude" => LlmProvider::Claude,
            "gemini" => LlmProvider::Gemini,
            "ollama" => LlmProvider::Ollama,
            _ => LlmProvider::OpenAI,
        }
    }

    pub fn default_model(&self) -> &'static str {
        match self {
            LlmProvider::OpenAI => "gpt-4o-mini",
            LlmProvider::Claude => "claude-sonnet-4-5-20250929",
            LlmProvider::Gemini => "gemini-2.0-flash",
            LlmProvider::Ollama => "qwen2.5:3b",
        }
    }
}

/// Analyzer configuration.
#[derive(Debug, Clone)]
pub struct AnalyzerConfig {
    pub message_limit: usize,
    pub days_back: i64,
    pub llm_provider: LlmProvider,
    pub model: Option<String>,
    pub temperature: f32,
    pub max_tokens: u32,
    pub min_message_length: usize,
    pub include_media: bool,
    pub exclude_bots: bool,
    pub output_format: OutputFormat,
    pub output_dir: PathBuf,
    pub prompt_path: Option<PathBuf>,
    pub verbose: bool,
}

impl Default for AnalyzerConfig {
    fn default() -> Self {
        // Prefer environment overrides for compatibility with the Python tool.
        Self::from_lookup(|key| std::env::var(key).ok())
    }
}

impl AnalyzerConfig {
    /// Defaults with overrides read through `lookup` (the environment in production).
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let provider = lookup("CHAT_ANALYZER_LLM_PROVIDER")
            .map(|p| LlmProvider::parse(&p))
            .unwrap_or(LlmProvider::OpenAI);

        let output_dir = lookup("ANALYSIS_RESULTS_DIR")
            .or_else(|| lookup("CHAT_ANALYZER_OUTPUT_DIR"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("analysis_results"));

        Self {
            message_limit: 1000,
            days_back: 30,
            llm_provider: provider,
            model: lookup("CHAT_ANALYZER_MODEL"),
            temperature: 0.3,
            max_tokens: 2000,
            min_message_length: 10,
            include_media: false,
            exclude_bots: true,
            output_format: OutputFormat::Both,
            output_dir,
            prompt_path: None,
            verbose: true,
        }
    }

    pub fn resolved_model(&self) -> String {
        self.model
            .clone()
            .unwrap_or_else(|| self.llm_provider.default_model().to_string())
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct FormattedMessage {
    date: DateTime<Utc>,
    sender_name: String,
    text: String,
    message_id: i32,
    reactions_count: i32,
    has_media: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Topic {
    pub name: String,
    pub mentions: i64,
    pub sentiment: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub key_message_ids: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Discussion {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub participants: Vec<String>,
    pub messages_count: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct KeyParticipant {
    pub name: String,
    pub message_count: i64,
    pub engagement_score: f32,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ActivityMetrics {
    pub total_messages: usize,
    pub active_users: usize,
    pub messages_per_day: f32,
    pub avg_message_length: f32,
    pub media_percentage: f32,
    pub reactions_count: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatAnalysisResult {
    pub chat_name: String,
    #[serde(serialize_with = "serialize_datetime")]
    pub analyzed_at: DateTime<Utc>,
    pub category: String,
    pub subcategories: Vec<String>,
    pub sentiment: String,
    pub activity_level: String,
    pub professionalism: String,
    pub topics: Vec<Topic>,
    pub discussions: Vec<Discussion>,
    pub key_participants: Vec<KeyParticipant>,
    pub activity_metrics: ActivityMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_range_start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_range_end: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub insights: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<String>,
}

impl ChatAnalysisResult {
    pub fn save_json(&self, path: &Path) -> Result<()> {
        ensure_parent_dir(path)?;
        let data = serde_json::to_string_pretty(self)
            .map_err(|e| Error::InvalidArgument(format!("Failed to serialize JSON: {}", e)))?;
        std::fs::write(path, data)
            .map_err(|e| Error::InvalidArgument(format!("Failed to write JSON: {}", e)))?;
        Ok(())
    }

    pub fn save_markdown(&self, path: &Path) -> Result<()> {
        ensure_parent_dir(path)?;
        std::fs::write(path, self.to_markdown())
            .map_err(|e| Error::InvalidArgument(format!("Failed to write Markdown: {}", e)))?;
        Ok(())
    }

    fn to_markdown(&self) -> String {
        let mut lines = Vec::new();

        lines.push("# Chat Analysis Report".to_string());
        lines.push(String::new());
        lines.push(format!("**Chat:** {}", self.chat_name));
        lines.push(format!(
            "**Analyzed:** {}",
            self.analyzed_at.format("%Y-%m-%d %H:%M:%S")
        ));
        lines.push(String::new());

        lines.push("## 📂 Categorization".to_string());
        lines.push(String::new());
        lines.push(format!("- **Category:** {}", self.category));
        lines.push(format!(
            "- **Subcategories:** {}",
            if self.subcategories.is_empty() {
                "—".to_string()
            } else {
                self.subcategories.join(", ")
            }
        ));
        lines.push(format!("- **Sentiment:** {}", self.sentiment));
        lines.push(format!("- **Activity Level:** {}", self.activity_level));
        lines.push(format!("- **Professionalism:** {}", self.professionalism));
        lines.push(String::new());

        if !self.summary.is_empty() {
            lines.push("## 📋 Summary".to_string());
            lines.push(String::new());
            lines.push(self.summary.clone());
            lines.push(String::new());
        }

        if let (Some(start), Some(end)) = (&self.date_range_start, &self.date_range_end) {
            lines.push(format!("**Period:** {} → {}", start, end));
            lines.push(String::new());
        }

        let m = &self.activity_metrics;
        lines.push("## 📊 Activity Metrics".to_string());
        lines.push(String::new());
        lines.push(format!("- **Total Messages:** {}", m.total_messages));
        lines.push(format!("- **Active Users:** {}", m.active_users));
        lines.push(format!("- **Messages/Day:** {:.1}", m.messages_per_day));
        lines.push(format!(
            "- **Avg Message Length:** {:.1} characters",
            m.avg_message_length
        ));
        lines.push(format!(
            "- **Media Percentage:** {:.1}%",
            m.media_percentage
        ));
        lines.push(format!("- **Total Reactions:** {}", m.reactions_count));
        lines.push(String::new());

        if !self.topics.is_empty() {
            lines.push("## 💬 Topics".to_string());
            lines.push(String::new());
            for (idx, topic) in self.topics.iter().enumerate() {
                lines.push(format!("### {}. {}", idx + 1, topic.name));
                lines.push(String::new());
                lines.push(format!("- **Mentions:** {}", topic.mentions));
                lines.push(format!("- **Sentiment:** {}", topic.sentiment));
                if !topic.key_message_ids.is_empty() {
                    let ids: Vec<String> = topic
                        .key_message_ids
                        .iter()
                        .map(|id| id.to_string())
                        .collect();
                    lines.push(format!("- **Key Messages:** {}", ids.join(", ")));
                }
                lines.push(String::new());
            }
        }

        if !self.discussions.is_empty() {
            lines.push("## 🗣️ Key Discussions".to_string());
            lines.push(String::new());
            for (idx, disc) in self.discussions.iter().enumerate() {
                lines.push(format!("### {}. {}", idx + 1, disc.title));
                lines.push(String::new());
                if let Some(date) = &disc.date {
                    lines.push(format!("- **Date:** {}", date));
                }
                if !disc.participants.is_empty() {
                    let display = if disc.participants.len() > 10 {
                        let mut list = disc.participants[..10].join(", ");
                        list.push_str(&format!(" (+{} more)", disc.participants.len() - 10));
                        list
                    } else {
                        disc.participants.join(", ")
                    };
                    lines.push(format!("- **Participants:** {}", display));
                }
                lines.push(format!("- **Messages:** {}", disc.messages_count));
                if !disc.summary.is_empty() {
                    lines.push(String::new());
                    lines.push(disc.summary.clone());
                }
                lines.push(String::new());
            }
        }

        if !self.key_participants.is_empty() {
            lines.push("## 👥 Key Participants".to_string());
            lines.push(String::new());
            for participant in &self.key_participants {
                lines.push(format!(
                    "- **{}** — {} messages (engagement: {:.1}/10)",
                    participant.name, participant.message_count, participant.engagement_score
                ));
            }
            lines.push(String::new());
        }

        if !self.insights.is_empty() {
            lines.push("## 💡 Insights".to_string());
            lines.push(String::new());
            for insight in &self.insights {
                lines.push(format!("- {}", insight));
            }
            lines.push(String::new());
        }

        if !self.recommendations.is_empty() {
            lines.push("## 🎯 Recommendations".to_string());
            lines.push(String::new());
            for rec in &self.recommendations {
                lines.push(format!("- {}", rec));
            }
            lines.push(String::new());
        }

        lines.join("\n")
    }
}

/// Analyze chat and write results to disk.
pub async fn run(chat: &str, config: AnalyzerConfig) -> Result<ChatAnalysisResult> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;
    analyze_with_client(&client, chat, config).await
}

async fn analyze_with_client(
    client: &Client,
    chat: &str,
    config: AnalyzerConfig,
) -> Result<ChatAnalysisResult> {
    if config.verbose {
        info!(
            "Analyzing chat '{}' (provider: {:?}, limit: {}, days: {})",
            chat, config.llm_provider, config.message_limit, config.days_back
        );
    }

    let collected = collect_messages(client, chat, &config).await?;
    analyze_collected(chat, collected, &config).await
}

/// Ask the LLM about already collected messages, then write the reports.
async fn analyze_collected(
    chat: &str,
    collected: CollectedMessages,
    config: &AnalyzerConfig,
) -> Result<ChatAnalysisResult> {
    if collected.messages.is_empty() {
        return Err(Error::InvalidArgument(format!(
            "No messages found in chat '{}'",
            chat
        )));
    }

    let messages_text = format_messages_for_llm(&collected.messages);
    let metadata = build_metadata(&collected.stats);
    let prompt_template = load_prompt(config.prompt_path.as_deref(), &prompt_dir());
    let prompt = build_prompt(&prompt_template, &messages_text, &metadata, chat);

    let llm_raw = call_llm(
        config.llm_provider,
        &config.resolved_model(),
        &prompt,
        config.temperature,
        config.max_tokens,
    )
    .await?;

    let result = build_result(chat, &llm_raw, &collected.stats, &collected.sender_counts);

    write_outputs(&result, config)?;

    if config.verbose {
        info!("Analysis complete");
    }

    Ok(result)
}

struct MessageStats {
    total_messages: usize,
    unique_senders: usize,
    total_reactions: i32,
    has_media: bool,
    avg_length: f32,
    media_percentage: f32,
    messages_per_day: f32,
    date_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

struct CollectedMessages {
    messages: Vec<FormattedMessage>,
    sender_counts: HashMap<String, usize>,
    stats: MessageStats,
}

async fn collect_messages(
    client: &Client,
    chat: &str,
    config: &AnalyzerConfig,
) -> Result<CollectedMessages> {
    let peer = find_chat(client, chat).await?;

    let cutoff = if config.days_back > 0 {
        Some(Utc::now() - Duration::days(config.days_back))
    } else {
        None
    };

    let mut collector = MessageCollector::default();
    let mut iter = client.iter_messages(crate::chat::peer_ref(&peer).await?);
    while let Some(msg) = iter.next().await.transpose() {
        let msg = msg.map_err(|e| Error::TelegramError(e.to_string()))?;
        let date = crate::chat::message_date(&msg);

        if collector.messages.len() >= config.message_limit {
            break;
        }

        if let Some(cutoff) = cutoff {
            if date < cutoff {
                break;
            }
        }

        if let Some(formatted) = format_message(&msg, date, config) {
            collector.add(formatted);
        }
    }

    Ok(collector.finish())
}

/// Message in analyzer form, or `None` when the config filters it out.
fn format_message(
    msg: &grammers_client::message::Message,
    date: DateTime<Utc>,
    config: &AnalyzerConfig,
) -> Option<FormattedMessage> {
    let text = msg.text();
    let has_media = msg.media().is_some();
    // With `include_media`, a media message is kept even with a short or empty caption.
    let too_short = text.is_empty() || text.chars().count() < config.min_message_length;
    if too_short && !(config.include_media && has_media) {
        return None;
    }

    if config.exclude_bots && is_bot(msg.sender()) {
        return None;
    }

    Some(FormattedMessage {
        date,
        sender_name: crate::chat::sender_label(msg.sender()),
        text: text.to_string(),
        message_id: msg.id(),
        reactions_count: count_reactions(msg),
        has_media,
    })
}

/// Running totals over messages that arrive newest first.
#[derive(Default)]
struct MessageCollector {
    messages: Vec<FormattedMessage>,
    sender_counts: HashMap<String, usize>,
    total_reactions: i32,
    total_length: usize,
    media_count: usize,
    earliest: Option<DateTime<Utc>>,
    latest: Option<DateTime<Utc>>,
}

impl MessageCollector {
    fn add(&mut self, message: FormattedMessage) {
        *self
            .sender_counts
            .entry(message.sender_name.clone())
            .or_insert(0) += 1;
        self.total_reactions += message.reactions_count;
        self.total_length += message.text.chars().count();
        if message.has_media {
            self.media_count += 1;
        }

        let date = message.date;
        self.earliest = Some(self.earliest.map_or(date, |d| d.min(date)));
        self.latest = Some(self.latest.map_or(date, |d| d.max(date)));
        self.messages.push(message);
    }

    fn finish(mut self) -> CollectedMessages {
        // Reverse to chronological order for better LLM context.
        self.messages.reverse();

        let total_messages = self.messages.len();
        let avg_length = if total_messages > 0 {
            self.total_length as f32 / total_messages as f32
        } else {
            0.0
        };
        let media_percentage = if total_messages > 0 {
            (self.media_count as f32 / total_messages as f32) * 100.0
        } else {
            0.0
        };
        let date_range = self.earliest.zip(self.latest);
        let messages_per_day = date_range.map_or(0.0, |(start, end)| {
            // At least one day, so the division is always defined.
            let days = (end - start).num_days().max(0) + 1;
            total_messages as f32 / days as f32
        });

        let stats = MessageStats {
            total_messages,
            // Every sender of a collected message is counted once in `sender_counts`.
            unique_senders: self.sender_counts.len(),
            total_reactions: self.total_reactions,
            has_media: self.media_count > 0,
            avg_length,
            media_percentage,
            messages_per_day,
            date_range,
        };

        CollectedMessages {
            messages: self.messages,
            sender_counts: self.sender_counts,
            stats,
        }
    }
}

fn format_messages_for_llm(messages: &[FormattedMessage]) -> String {
    let mut lines = Vec::new();
    for msg in messages {
        let reactions = if msg.reactions_count > 0 {
            format!(" [{} reactions]", msg.reactions_count)
        } else {
            String::new()
        };
        let media_marker = if msg.has_media { " [media]" } else { "" };
        lines.push(format!(
            "[{}] {}: {}{}{}",
            msg.date.format("%d.%m.%Y %H:%M"),
            msg.sender_name,
            msg.text,
            reactions,
            media_marker
        ));
    }
    lines.join("\n")
}

fn build_metadata(stats: &MessageStats) -> Value {
    let date_range = stats.date_range.map(|(start, end)| {
        json!({
            "start": start.to_rfc3339(),
            "end": end.to_rfc3339(),
        })
    });

    json!({
        "total_messages": stats.total_messages,
        "date_range": date_range,
        "unique_senders": stats.unique_senders,
        "has_media": stats.has_media,
        "total_reactions": stats.total_reactions,
    })
}

fn load_prompt(prompt_path: Option<&Path>, prompt_dir: &Path) -> String {
    if let Some(path) = prompt_path {
        if let Ok(text) = std::fs::read_to_string(path) {
            return text;
        }
    }

    let default_path = prompt_dir.join("chat_categorizer.md");
    if let Ok(text) = std::fs::read_to_string(&default_path) {
        return text;
    }

    FALLBACK_PROMPT.to_string()
}

fn prompt_dir() -> PathBuf {
    // An empty base keeps the paths relative to the working directory.
    prompt_dir_from(std::env::var("PROMPTS_DIR").ok(), Path::new(""))
}

/// `override_dir` when given, else the first existing `prompts` directory at or
/// above `base` (up to two levels), else `base/prompts`.
fn prompt_dir_from(override_dir: Option<String>, base: &Path) -> PathBuf {
    if let Some(dir) = override_dir {
        return PathBuf::from(dir);
    }
    for candidate in ["prompts", "../prompts", "../../prompts"] {
        let candidate = base.join(candidate);
        if candidate.exists() {
            return candidate;
        }
    }
    base.join("prompts")
}

fn build_prompt(template: &str, messages: &str, metadata: &Value, chat: &str) -> String {
    format!(
        "{template}\n\n## Chat Metadata\n{}\n\n## Chat Name\n{}\n\n## Messages\n{}\n\nProvide your analysis in JSON format as specified above.",
        serde_json::to_string_pretty(metadata).unwrap_or_default(),
        chat,
        messages
    )
}

async fn call_llm(
    provider: LlmProvider,
    model: &str,
    prompt: &str,
    temperature: f32,
    max_tokens: u32,
) -> Result<String> {
    match provider {
        LlmProvider::OpenAI => {
            let client = OpenAIClient::from_env()?;
            let messages = vec![
                crate::integrations::openai::ChatMessage {
                    role: "system".to_string(),
                    content: Some(SYSTEM_MESSAGE.to_string()),
                },
                crate::integrations::openai::ChatMessage {
                    role: "user".to_string(),
                    content: Some(prompt.to_string()),
                },
            ];
            client
                .chat_completion(messages, model, temperature, max_tokens)
                .await
        }
        LlmProvider::Claude => {
            let client = ClaudeClient::from_env()?.with_model(model);
            client.chat_with_system(prompt, Some(SYSTEM_MESSAGE)).await
        }
        LlmProvider::Gemini => {
            let client = GeminiClient::from_env()?.with_model(model);
            client.chat_with_system(prompt, Some(SYSTEM_MESSAGE)).await
        }
        LlmProvider::Ollama => {
            let client = std::env::var("OLLAMA_BASE_URL")
                .ok()
                .map(|url| OllamaClient::with_url(&url))
                .unwrap_or_default();

            client
                .generate(prompt, model, Some(SYSTEM_MESSAGE), temperature, max_tokens)
                .await
        }
    }
}

fn build_result(
    chat: &str,
    llm_raw: &str,
    stats: &MessageStats,
    sender_counts: &HashMap<String, usize>,
) -> ChatAnalysisResult {
    let parsed = parse_llm_json(llm_raw);

    let category = parsed
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("Unknown")
        .to_string();
    let subcategories = parsed
        .get("subcategories")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let sentiment = parsed
        .get("sentiment")
        .and_then(Value::as_str)
        .unwrap_or("neutral")
        .to_string();
    let activity_level = parsed
        .get("activity_level")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let professionalism = parsed
        .get("professionalism")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let topics = parse_topics(&parsed);
    let discussions = parse_discussions(&parsed);
    let mut key_participants = parse_participants(&parsed);
    if key_participants.is_empty() {
        key_participants = fallback_participants(sender_counts);
    }

    let date_range_start = stats.date_range.map(|(start, _)| start.to_rfc3339());
    let date_range_end = stats.date_range.map(|(_, end)| end.to_rfc3339());

    let activity_metrics = ActivityMetrics {
        total_messages: stats.total_messages,
        active_users: stats.unique_senders,
        messages_per_day: stats.messages_per_day,
        avg_message_length: stats.avg_length,
        media_percentage: stats.media_percentage,
        reactions_count: stats.total_reactions,
    };

    let summary = parsed
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let insights = parsed
        .get("insights")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let recommendations = parsed
        .get("recommendations")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    ChatAnalysisResult {
        chat_name: chat.to_string(),
        analyzed_at: Utc::now(),
        category,
        subcategories,
        sentiment,
        activity_level,
        professionalism,
        topics,
        discussions,
        key_participants,
        activity_metrics,
        date_range_start,
        date_range_end,
        summary,
        insights,
        recommendations,
    }
}

fn parse_topics(parsed: &Value) -> Vec<Topic> {
    parsed
        .get("topics")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| Topic {
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown")
                        .to_string(),
                    mentions: item.get("mentions").and_then(Value::as_i64).unwrap_or(0),
                    sentiment: item
                        .get("sentiment")
                        .and_then(Value::as_str)
                        .unwrap_or("neutral")
                        .to_string(),
                    key_message_ids: item
                        .get("key_message_ids")
                        .and_then(Value::as_array)
                        .map(|ids| {
                            ids.iter()
                                .filter_map(Value::as_i64)
                                .map(|v| v as i32)
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_discussions(parsed: &Value) -> Vec<Discussion> {
    parsed
        .get("discussions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| Discussion {
                    title: item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown Discussion")
                        .to_string(),
                    date: item
                        .get("date")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string()),
                    participants: item
                        .get("participants")
                        .and_then(Value::as_array)
                        .map(|vals| {
                            vals.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                    messages_count: item
                        .get("messages_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    summary: item
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_participants(parsed: &Value) -> Vec<KeyParticipant> {
    parsed
        .get("key_participants")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| KeyParticipant {
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown")
                        .to_string(),
                    message_count: item
                        .get("message_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    engagement_score: item
                        .get("engagement_score")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0) as f32,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn fallback_participants(sender_counts: &HashMap<String, usize>) -> Vec<KeyParticipant> {
    let mut counts: Vec<(&String, &usize)> = sender_counts.iter().collect();
    counts.sort_by(|a, b| b.1.cmp(a.1));

    counts
        .into_iter()
        .take(5)
        .map(|(name, count)| KeyParticipant {
            name: name.clone(),
            message_count: *count as i64,
            engagement_score: 5.0,
        })
        .collect()
}

fn parse_llm_json(raw: &str) -> Value {
    let cleaned = strip_code_fences(raw.trim());
    serde_json::from_str(&cleaned).unwrap_or_else(|e| {
        warn!("Failed to parse LLM JSON: {}", e);
        json!({})
    })
}

fn strip_code_fences(text: &str) -> String {
    let mut trimmed = text.trim().to_string();
    if trimmed.starts_with("```json") {
        trimmed = trimmed.trim_start_matches("```json").to_string();
    } else if trimmed.starts_with("```") {
        trimmed = trimmed.trim_start_matches("```").to_string();
    }
    if trimmed.ends_with("```") {
        trimmed.truncate(trimmed.len().saturating_sub(3));
    }
    trimmed.trim().to_string()
}

fn write_outputs(result: &ChatAnalysisResult, config: &AnalyzerConfig) -> Result<()> {
    ensure_dir(&config.output_dir)?;
    let safe_chat = sanitize_filename(&result.chat_name);
    let timestamp = result.analyzed_at.format("%Y%m%d_%H%M%S");
    let base = format!("{}_{}", safe_chat, timestamp);

    match config.output_format {
        OutputFormat::Json => {
            let path = config.output_dir.join(format!("{base}.json"));
            result.save_json(&path)?;
            if config.verbose {
                info!("Saved JSON: {}", path.display());
            }
        }
        OutputFormat::Markdown => {
            let path = config.output_dir.join(format!("{base}.md"));
            result.save_markdown(&path)?;
            if config.verbose {
                info!("Saved Markdown: {}", path.display());
            }
        }
        OutputFormat::Both => {
            let json_path = config.output_dir.join(format!("{base}.json"));
            let md_path = config.output_dir.join(format!("{base}.md"));
            result.save_json(&json_path)?;
            result.save_markdown(&md_path)?;
            if config.verbose {
                info!("Saved JSON: {}", json_path.display());
                info!("Saved Markdown: {}", md_path.display());
            }
        }
    }

    Ok(())
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            Error::InvalidArgument(format!(
                "Failed to create directories for {}: {}",
                path.display(),
                e
            ))
        })?;
    }
    Ok(())
}

fn ensure_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).map_err(|e| {
        Error::InvalidArgument(format!("Failed to create dir {}: {}", path.display(), e))
    })
}

fn is_bot(sender: Option<&Peer>) -> bool {
    let Some(Peer::User(user)) = sender else {
        return false;
    };
    matches!(&user.raw, grammers_tl_types::enums::User::User(raw) if raw.bot)
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn serialize_datetime<S>(dt: &DateTime<Utc>, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&dt.to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WithoutOpenAiKey;
    use crate::test_support::{
        chat_peer, dice_media, incoming_text, message_from_raw, offline_telegram_client,
        tl_channel, tl_message, tl_user, user_peer, EnvVarGuard, LogCapture,
    };
    use chrono::TimeZone;
    use grammers_tl_types as tl;
    use httpmock::prelude::*;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 1, day, hour, 0, 0)
            .single()
            .expect("valid date")
    }

    fn formatted(
        sender: &str,
        text: &str,
        date: DateTime<Utc>,
        reactions: i32,
    ) -> FormattedMessage {
        FormattedMessage {
            date,
            sender_name: sender.to_string(),
            text: text.to_string(),
            message_id: 1,
            reactions_count: reactions,
            has_media: false,
        }
    }

    /// Config with no environment overrides, writing quietly to `output_dir`.
    fn test_config(output_dir: &Path, output_format: OutputFormat) -> AnalyzerConfig {
        AnalyzerConfig {
            output_dir: output_dir.to_path_buf(),
            output_format,
            verbose: false,
            ..AnalyzerConfig::from_lookup(|_| None)
        }
    }

    fn empty_stats() -> MessageStats {
        MessageStats {
            total_messages: 0,
            unique_senders: 0,
            total_reactions: 0,
            has_media: false,
            avg_length: 0.0,
            media_percentage: 0.0,
            messages_per_day: 0.0,
            date_range: None,
        }
    }

    fn minimal_result() -> ChatAnalysisResult {
        build_result("Chat", "{}", &empty_stats(), &HashMap::new())
    }

    fn full_result() -> ChatAnalysisResult {
        let participants: Vec<String> = (1..=12).map(|i| format!("P{i}")).collect();
        ChatAnalysisResult {
            chat_name: "Team Chat".to_string(),
            analyzed_at: at(5, 9),
            category: "IT".to_string(),
            subcategories: vec!["Rust".to_string(), "DevOps".to_string()],
            sentiment: "positive".to_string(),
            activity_level: "high".to_string(),
            professionalism: "professional".to_string(),
            topics: vec![
                Topic {
                    name: "Async".to_string(),
                    mentions: 4,
                    sentiment: "neutral".to_string(),
                    key_message_ids: vec![10, 11],
                },
                Topic {
                    name: "Hiring".to_string(),
                    mentions: 1,
                    sentiment: "positive".to_string(),
                    key_message_ids: Vec::new(),
                },
            ],
            discussions: vec![
                Discussion {
                    title: "Release".to_string(),
                    date: Some("2024-01-02".to_string()),
                    participants,
                    messages_count: 30,
                    summary: "Shipped v2".to_string(),
                },
                Discussion {
                    title: "Lunch".to_string(),
                    date: None,
                    participants: vec!["Ann".to_string(), "Bob".to_string()],
                    messages_count: 3,
                    summary: String::new(),
                },
                Discussion {
                    title: "Standup".to_string(),
                    messages_count: 2,
                    ..Default::default()
                },
            ],
            key_participants: vec![KeyParticipant {
                name: "Ann".to_string(),
                message_count: 12,
                engagement_score: 8.5,
            }],
            activity_metrics: ActivityMetrics {
                total_messages: 40,
                active_users: 6,
                messages_per_day: 13.333,
                avg_message_length: 42.26,
                media_percentage: 12.5,
                reactions_count: 9,
            },
            date_range_start: Some("2024-01-01".to_string()),
            date_range_end: Some("2024-01-03".to_string()),
            summary: "Busy week".to_string(),
            insights: vec!["Releases go smoothly".to_string()],
            recommendations: vec!["Write more docs".to_string()],
        }
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read output dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn strips_code_fences() {
        let input = "```json\n{\"a\":1}\n```";
        assert_eq!(strip_code_fences(input), "{\"a\":1}");
    }

    #[test]
    fn parses_llm_json_gracefully() {
        let parsed = parse_llm_json("not json");
        assert!(parsed.is_object());
    }

    #[test]
    fn sanitizes_filename() {
        assert_eq!(sanitize_filename("chat@name"), "chat_name");
        assert_eq!(sanitize_filename("Русский"), "_______");
    }

    #[test]
    fn parses_topics_with_defaults() {
        let data = json!({
            "topics": [
                {"name": "AI", "mentions": 5, "sentiment": "positive", "key_message_ids": [1,2]}
            ]
        });
        let topics = parse_topics(&data);
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].name, "AI");
        assert_eq!(topics[0].mentions, 5);
    }

    #[test]
    fn formats_messages_for_llm_includes_reactions_and_media() {
        let dt = chrono::Utc.with_ymd_and_hms(2024, 1, 1, 12, 0, 0).unwrap();
        let messages = vec![FormattedMessage {
            date: dt,
            sender_name: "EntityA".to_string(),
            text: "Hello world".to_string(),
            message_id: 1,
            reactions_count: 3,
            has_media: true,
        }];

        let formatted = format_messages_for_llm(&messages);
        assert!(formatted.contains("EntityA"));
        assert!(formatted.contains("[3 reactions]"));
        assert!(formatted.contains("[media]"));
        assert!(formatted.contains("01.01.2024 12:00"));
    }

    #[test]
    fn metadata_includes_date_range_and_counts() {
        let start = chrono::Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = chrono::Utc.with_ymd_and_hms(2024, 1, 3, 0, 0, 0).unwrap();
        let stats = MessageStats {
            total_messages: 10,
            unique_senders: 4,
            total_reactions: 7,
            has_media: true,
            avg_length: 12.0,
            media_percentage: 20.0,
            messages_per_day: 5.0,
            date_range: Some((start, end)),
        };

        let meta = build_metadata(&stats);
        assert_eq!(meta["total_messages"], 10);
        assert_eq!(meta["unique_senders"], 4);
        assert_eq!(meta["total_reactions"], 7);
        assert!(meta["date_range"]["start"]
            .as_str()
            .unwrap()
            .contains("2024-01-01"));
    }

    #[test]
    fn fallback_participants_returns_sorted_top5() {
        let mut counts = std::collections::HashMap::new();
        for (name, count) in [
            ("EntityA", 10usize),
            ("EntityB", 3),
            ("EntityC", 7),
            ("Dave", 2),
            ("Eve", 5),
            ("Frank", 1),
        ] {
            counts.insert(name.to_string(), count);
        }

        let participants = fallback_participants(&counts);
        assert_eq!(participants.len(), 5);
        assert_eq!(participants[0].name, "EntityA");
        assert_eq!(participants[0].message_count, 10);
        // Ensure sorted descending
        let counts_sorted: Vec<i64> = participants.iter().map(|p| p.message_count).collect();
        assert!(counts_sorted.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn test_output_format_parse_accepts_aliases() {
        assert_eq!(OutputFormat::parse("JSON"), OutputFormat::Json);
        assert_eq!(OutputFormat::parse("markdown"), OutputFormat::Markdown);
        assert_eq!(OutputFormat::parse("md"), OutputFormat::Markdown);
        assert_eq!(OutputFormat::parse("both"), OutputFormat::Both);
        assert_eq!(OutputFormat::parse("pdf"), OutputFormat::Both);
    }

    #[test]
    fn test_llm_provider_parse_and_default_models() {
        let cases = [
            ("openai", LlmProvider::OpenAI, "gpt-4o-mini"),
            ("Claude", LlmProvider::Claude, "claude-sonnet-4-5-20250929"),
            ("gemini", LlmProvider::Gemini, "gemini-2.0-flash"),
            ("OLLAMA", LlmProvider::Ollama, "qwen2.5:3b"),
            ("unknown", LlmProvider::OpenAI, "gpt-4o-mini"),
        ];

        for (input, provider, model) in cases {
            assert_eq!(LlmProvider::parse(input), provider, "{input}");
            assert_eq!(provider.default_model(), model, "{input}");
        }
    }

    #[test]
    fn test_analyzer_config_from_lookup_without_overrides_uses_defaults() {
        let config = AnalyzerConfig::from_lookup(|_| None);

        assert_eq!(config.llm_provider, LlmProvider::OpenAI);
        assert_eq!(config.output_dir, PathBuf::from("analysis_results"));
        assert_eq!(config.model, None);
        assert_eq!(config.resolved_model(), "gpt-4o-mini");
        assert_eq!(config.message_limit, 1000);
        assert_eq!(config.days_back, 30);
        assert_eq!(config.min_message_length, 10);
        assert!(config.exclude_bots);
        assert!(!config.include_media);
        assert_eq!(config.output_format, OutputFormat::Both);
    }

    #[test]
    fn test_analyzer_config_from_lookup_reads_overrides() {
        let env: HashMap<&str, &str> = HashMap::from([
            ("CHAT_ANALYZER_LLM_PROVIDER", "ollama"),
            ("ANALYSIS_RESULTS_DIR", "/data/reports"),
            ("CHAT_ANALYZER_OUTPUT_DIR", "/ignored"),
            ("CHAT_ANALYZER_MODEL", "llama3"),
        ]);

        let config = AnalyzerConfig::from_lookup(|key| env.get(key).map(|v| v.to_string()));

        assert_eq!(config.llm_provider, LlmProvider::Ollama);
        assert_eq!(config.output_dir, PathBuf::from("/data/reports"));
        assert_eq!(config.resolved_model(), "llama3");
    }

    #[test]
    fn test_analyzer_config_from_lookup_falls_back_to_output_dir_alias() {
        let config = AnalyzerConfig::from_lookup(|key| {
            (key == "CHAT_ANALYZER_OUTPUT_DIR").then(|| "/alias".to_string())
        });

        assert_eq!(config.output_dir, PathBuf::from("/alias"));
    }

    #[test]
    fn test_analyzer_config_default_keeps_fixed_limits() {
        let config = AnalyzerConfig::default();

        assert_eq!(config.message_limit, 1000);
        assert_eq!(config.max_tokens, 2000);
        assert!(config.verbose);
    }

    #[test]
    fn test_to_markdown_renders_every_section() {
        let markdown = full_result().to_markdown();

        for expected in [
            "# Chat Analysis Report",
            "**Chat:** Team Chat",
            "**Analyzed:** 2024-01-05 09:00:00",
            "- **Subcategories:** Rust, DevOps",
            "## 📋 Summary\n\nBusy week",
            "**Period:** 2024-01-01 → 2024-01-03",
            "- **Messages/Day:** 13.3",
            "- **Avg Message Length:** 42.3 characters",
            "- **Media Percentage:** 12.5%",
            "- **Total Reactions:** 9",
            "### 1. Async",
            "- **Key Messages:** 10, 11",
            "### 2. Hiring",
            "### 1. Release",
            "- **Date:** 2024-01-02",
            "- **Participants:** P1, P2, P3, P4, P5, P6, P7, P8, P9, P10 (+2 more)",
            "- **Messages:** 30\n\nShipped v2",
            "- **Participants:** Ann, Bob",
            "- **Ann** — 12 messages (engagement: 8.5/10)",
            "## 💡 Insights\n\n- Releases go smoothly",
            "## 🎯 Recommendations\n\n- Write more docs",
        ] {
            assert!(markdown.contains(expected), "missing {expected:?}");
        }
        assert_eq!(markdown.matches("- **Key Messages:**").count(), 1);
        assert_eq!(markdown.matches("- **Date:**").count(), 1);
        assert_eq!(markdown.matches("- **Participants:**").count(), 2);
        assert!(markdown.contains("### 3. Standup\n\n- **Messages:** 2\n"));
    }

    #[test]
    fn test_to_markdown_skips_empty_sections() {
        let markdown = minimal_result().to_markdown();

        assert!(markdown.contains("- **Subcategories:** —"));
        assert!(markdown.contains("- **Category:** Unknown"));
        for absent in [
            "Summary",
            "**Period:**",
            "Topics",
            "Key Discussions",
            "Key Participants",
            "Insights",
            "Recommendations",
        ] {
            assert!(!markdown.contains(absent), "unexpected {absent:?}");
        }
    }

    #[test]
    fn test_save_json_and_markdown_create_parent_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let json_path = dir.path().join("nested/report.json");
        let md_path = dir.path().join("nested/deeper/report.md");
        let result = full_result();

        result.save_json(&json_path).expect("save json");
        result.save_markdown(&md_path).expect("save markdown");

        let json: Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).expect("read json"))
                .expect("valid json");
        assert_eq!(json["chat_name"], "Team Chat");
        assert_eq!(json["analyzed_at"], "2024-01-05T09:00:00+00:00");
        assert_eq!(json["topics"][1].get("key_message_ids"), None);
        let markdown = std::fs::read_to_string(&md_path).expect("read markdown");
        assert_eq!(markdown, result.to_markdown());
    }

    #[test]
    fn test_save_reports_fail_when_target_is_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let result = minimal_result();

        let json_err = result.save_json(dir.path()).expect_err("directory");
        let md_err = result.save_markdown(dir.path()).expect_err("directory");
        // The root has no parent, so no directories are created before writing.
        let root_err = result.save_json(Path::new("/")).expect_err("root");

        assert!(json_err.to_string().contains("Failed to write JSON"));
        assert!(md_err.to_string().contains("Failed to write Markdown"));
        assert!(root_err.to_string().contains("Failed to write JSON"));
    }

    #[test]
    fn test_save_json_fails_when_parent_is_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "file").expect("write blocker");

        let err = minimal_result()
            .save_json(&blocker.join("sub/report.json"))
            .expect_err("parent is a file");

        assert!(err.to_string().contains("Failed to create directories"));
    }

    #[test]
    fn test_write_outputs_writes_requested_formats() {
        let cases = [
            (OutputFormat::Json, vec!["json"]),
            (OutputFormat::Markdown, vec!["md"]),
            (OutputFormat::Both, vec!["json", "md"]),
        ];
        for (format, extensions) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let config = test_config(&dir.path().join("out"), format);
            let logs = LogCapture::start();

            write_outputs(&full_result(), &config).expect("write outputs");

            let expected: Vec<String> = extensions
                .iter()
                .map(|ext| format!("Team_Chat_20240105_090000.{ext}"))
                .collect();
            assert_eq!(file_names(&config.output_dir), expected, "{format:?}");
            assert!(!logs.text().contains("Saved"), "{format:?} is quiet");
        }
    }

    #[test]
    fn test_write_outputs_verbose_logs_saved_paths() {
        for (format, expected) in [
            (OutputFormat::Json, vec!["Saved JSON:"]),
            (OutputFormat::Markdown, vec!["Saved Markdown:"]),
            (OutputFormat::Both, vec!["Saved JSON:", "Saved Markdown:"]),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let config = AnalyzerConfig {
                verbose: true,
                ..test_config(&dir.path().join("out"), format)
            };
            let logs = LogCapture::start();

            write_outputs(&full_result(), &config).expect("write outputs");

            let text = logs.text();
            for message in expected {
                assert!(text.contains(message), "{format:?}: {text}");
            }
            assert!(
                text.contains("Team_Chat_20240105_090000"),
                "{format:?}: {text}"
            );
        }
    }

    #[test]
    fn test_write_outputs_fails_when_output_dir_is_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "file").expect("write blocker");

        let err = write_outputs(&full_result(), &test_config(&blocker, OutputFormat::Json))
            .expect_err("output dir is a file");

        assert!(err.to_string().contains("Failed to create dir"));
    }

    #[test]
    fn test_build_result_reads_full_llm_json() {
        let raw = r#"```json
        {
          "category": "IT",
          "subcategories": ["Rust", 5],
          "sentiment": "positive",
          "activity_level": "high",
          "professionalism": "casual",
          "topics": [{"name": "Async"}],
          "discussions": [{"title": "Release"}],
          "key_participants": [{"name": "Ann", "message_count": 7, "engagement_score": 9.5}],
          "summary": "Good chat",
          "insights": ["one", 2],
          "recommendations": ["two"]
        }
        ```"#;
        let stats = MessageStats {
            total_messages: 8,
            unique_senders: 3,
            total_reactions: 4,
            has_media: true,
            avg_length: 20.0,
            media_percentage: 25.0,
            messages_per_day: 4.0,
            date_range: Some((at(1, 0), at(2, 0))),
        };

        let result = build_result(
            "Team",
            raw,
            &stats,
            &HashMap::from([("Bob".to_string(), 9)]),
        );

        assert_eq!(result.chat_name, "Team");
        assert_eq!(result.category, "IT");
        assert_eq!(result.subcategories, vec!["Rust"]);
        assert_eq!(result.sentiment, "positive");
        assert_eq!(result.activity_level, "high");
        assert_eq!(result.professionalism, "casual");
        assert_eq!(result.topics[0].name, "Async");
        assert_eq!(result.discussions[0].title, "Release");
        assert_eq!(result.key_participants.len(), 1);
        assert_eq!(result.key_participants[0].name, "Ann");
        assert_eq!(result.summary, "Good chat");
        assert_eq!(result.insights, vec!["one"]);
        assert_eq!(result.recommendations, vec!["two"]);
        assert_eq!(
            result.date_range_start.as_deref(),
            Some("2024-01-01T00:00:00+00:00")
        );
        assert_eq!(
            result.date_range_end.as_deref(),
            Some("2024-01-02T00:00:00+00:00")
        );
        assert_eq!(result.activity_metrics.total_messages, 8);
        assert_eq!(result.activity_metrics.active_users, 3);
        assert_eq!(result.activity_metrics.reactions_count, 4);
        assert_eq!(result.activity_metrics.media_percentage, 25.0);
    }

    #[test]
    fn test_build_result_defaults_and_falls_back_to_sender_counts() {
        let counts = HashMap::from([("Ann".to_string(), 3), ("Bob".to_string(), 5)]);

        let result = build_result("Team", "not json", &empty_stats(), &counts);

        assert_eq!(result.category, "Unknown");
        assert!(result.subcategories.is_empty());
        assert_eq!(result.sentiment, "neutral");
        assert_eq!(result.activity_level, "unknown");
        assert_eq!(result.professionalism, "unknown");
        assert!(result.summary.is_empty());
        assert!(result.date_range_start.is_none());
        let names: Vec<&str> = result
            .key_participants
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["Bob", "Ann"]);
        assert_eq!(result.key_participants[0].engagement_score, 5.0);
    }

    #[test]
    fn test_parse_topics_fills_missing_fields() {
        let topics = parse_topics(&json!({"topics": [{"key_message_ids": [3, "x"]}]}));

        assert_eq!(topics[0].name, "Unknown");
        assert_eq!(topics[0].mentions, 0);
        assert_eq!(topics[0].sentiment, "neutral");
        assert_eq!(topics[0].key_message_ids, vec![3]);
        assert!(parse_topics(&json!({})).is_empty());
    }

    #[test]
    fn test_parse_discussions_reads_fields_and_defaults() {
        let data = json!({"discussions": [
            {"title": "Release", "date": "2024-01-02", "participants": ["Ann", 1],
             "messages_count": 4, "summary": "Done"},
            {}
        ]});

        let discussions = parse_discussions(&data);

        assert_eq!(discussions[0].title, "Release");
        assert_eq!(discussions[0].date.as_deref(), Some("2024-01-02"));
        assert_eq!(discussions[0].participants, vec!["Ann"]);
        assert_eq!(discussions[0].messages_count, 4);
        assert_eq!(discussions[0].summary, "Done");
        assert_eq!(discussions[1].title, "Unknown Discussion");
        assert_eq!(discussions[1].date, None);
        assert!(discussions[1].participants.is_empty());
        assert_eq!(discussions[1].messages_count, 0);
        assert!(discussions[1].summary.is_empty());
    }

    #[test]
    fn test_parse_participants_reads_fields_and_defaults() {
        let data = json!({"key_participants": [
            {"name": "Ann", "message_count": 7, "engagement_score": 9.5},
            {}
        ]});

        let participants = parse_participants(&data);

        assert_eq!(participants[0].name, "Ann");
        assert_eq!(participants[0].message_count, 7);
        assert_eq!(participants[0].engagement_score, 9.5);
        assert_eq!(participants[1].name, "Unknown");
        assert_eq!(participants[1].message_count, 0);
        assert_eq!(participants[1].engagement_score, 0.0);
    }

    #[test]
    fn test_strip_code_fences_handles_plain_and_missing_fences() {
        assert_eq!(strip_code_fences("```\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(strip_code_fences("  {\"a\":1}  "), "{\"a\":1}");
    }

    #[test]
    fn test_load_prompt_prefers_explicit_file_then_dir_then_builtin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let explicit = dir.path().join("custom.md");
        std::fs::write(&explicit, "EXPLICIT").expect("write explicit");
        let prompts = dir.path().join("prompts");
        std::fs::create_dir(&prompts).expect("create prompts");
        std::fs::write(prompts.join("chat_categorizer.md"), "FROM DIR").expect("write prompt");
        let missing = dir.path().join("missing.md");

        assert_eq!(load_prompt(Some(&explicit), &prompts), "EXPLICIT");
        assert_eq!(load_prompt(Some(&missing), &prompts), "FROM DIR");
        assert_eq!(load_prompt(None, dir.path()), FALLBACK_PROMPT);
    }

    #[test]
    fn test_prompt_dir_from_prefers_override() {
        let dir = tempfile::tempdir().expect("tempdir");

        assert_eq!(
            prompt_dir_from(Some("/opt/prompts".to_string()), dir.path()),
            PathBuf::from("/opt/prompts")
        );
    }

    #[test]
    fn test_prompt_dir_from_searches_up_two_levels_then_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).expect("create nested");

        assert_eq!(prompt_dir_from(None, &nested), nested.join("prompts"));

        std::fs::create_dir(dir.path().join("prompts")).expect("create prompts");
        assert_eq!(prompt_dir_from(None, &nested), nested.join("../../prompts"));

        std::fs::create_dir(nested.join("prompts")).expect("create local prompts");
        assert_eq!(prompt_dir_from(None, &nested), nested.join("prompts"));
    }

    #[test]
    fn test_prompt_dir_from_empty_base_stays_relative() {
        let found = prompt_dir_from(None, Path::new(""));

        assert!(found.is_relative());
        assert!(found.ends_with("prompts"));
    }

    #[test]
    fn test_format_messages_for_llm_plain_message_has_no_markers() {
        let formatted = format_messages_for_llm(&[formatted("Ann", "hi", at(2, 8), 0)]);

        assert_eq!(formatted, "[02.01.2024 08:00] Ann: hi");
    }

    #[test]
    fn test_build_prompt_appends_metadata_chat_and_messages() {
        let prompt = build_prompt("TEMPLATE", "[01.01] Ann: hi", &json!({"total": 1}), "Team");

        assert!(prompt.starts_with("TEMPLATE\n\n## Chat Metadata\n"));
        assert!(prompt.contains("\"total\": 1"));
        assert!(prompt.contains("## Chat Name\nTeam"));
        assert!(prompt.contains("## Messages\n[01.01] Ann: hi"));
        assert!(prompt.ends_with("Provide your analysis in JSON format as specified above."));
    }

    #[test]
    fn test_is_bot_only_for_bot_users() {
        let client = offline_telegram_client();
        let bot = user_peer(
            &client,
            tl::types::User {
                bot: true,
                ..tl_user(1)
            },
        );
        let human = user_peer(&client, tl_user(2));
        let deleted = user_peer(&client, tl::types::UserEmpty { id: 3 });
        let channel = chat_peer(&client, tl_channel(4, "News"));

        assert!(is_bot(Some(&bot)));
        assert!(!is_bot(Some(&human)));
        assert!(!is_bot(Some(&deleted)));
        assert!(!is_bot(Some(&channel)));
        assert!(!is_bot(None));
    }

    #[test]
    fn test_format_message_filters_short_and_empty_text() {
        let client = offline_telegram_client();
        let config = test_config(Path::new("unused"), OutputFormat::Json);
        let date = at(1, 12);

        assert!(format_message(&incoming_text(&client, 1, "", 0), date, &config).is_none());
        assert!(
            format_message(&incoming_text(&client, 2, "too short", 0), date, &config).is_none()
        );

        let kept = format_message(
            &incoming_text(&client, 3, "long enough text", 0),
            date,
            &config,
        )
        .expect("message kept");
        assert_eq!(kept.message_id, 3);
        assert_eq!(kept.text, "long enough text");
        assert_eq!(kept.sender_name, "Unknown");
        assert_eq!(kept.date, date);
        assert_eq!(kept.reactions_count, 0);
        assert!(!kept.has_media);
    }

    #[test]
    fn test_format_message_marks_media() {
        let client = offline_telegram_client();
        let config = test_config(Path::new("unused"), OutputFormat::Json);
        let raw = tl::types::Message {
            message: "photo with a caption".to_string(),
            media: dice_media(),
            ..tl_message(0)
        };

        let kept = format_message(&message_from_raw(&client, raw), at(1, 0), &config)
            .expect("message kept");

        assert!(kept.has_media);
    }

    fn media_message(
        client: &grammers_client::Client,
        caption: &str,
    ) -> grammers_client::message::Message {
        let raw = tl::types::Message {
            message: caption.to_string(),
            media: dice_media(),
            ..tl_message(0)
        };
        message_from_raw(client, raw)
    }

    #[test]
    fn test_format_message_include_media_keeps_short_media_messages() {
        let client = offline_telegram_client();
        let config = AnalyzerConfig {
            include_media: true,
            ..test_config(Path::new("unused"), OutputFormat::Json)
        };

        let media_only = format_message(&media_message(&client, ""), at(1, 0), &config);
        let short_caption = format_message(&media_message(&client, "ok"), at(1, 0), &config);
        let short_text = format_message(&incoming_text(&client, 3, "ok", 0), at(1, 0), &config);

        assert!(media_only.is_some_and(|m| m.has_media && m.text.is_empty()));
        assert!(short_caption.is_some_and(|m| m.text == "ok"));
        assert!(
            short_text.is_none(),
            "short text without media is still dropped"
        );
    }

    #[test]
    fn test_format_message_without_include_media_drops_short_media_messages() {
        let client = offline_telegram_client();
        let config = test_config(Path::new("unused"), OutputFormat::Json);

        assert!(format_message(&media_message(&client, ""), at(1, 0), &config).is_none());
        assert!(format_message(&media_message(&client, "ok"), at(1, 0), &config).is_none());
    }

    #[test]
    fn test_message_collector_computes_stats_in_chronological_order() {
        let mut collector = MessageCollector::default();
        // Telegram yields newest first.
        collector.add(FormattedMessage {
            has_media: true,
            ..formatted("Ann", "abcdef", at(3, 10), 2)
        });
        collector.add(formatted("Bob", "abcd", at(2, 10), 1));
        collector.add(formatted("Ann", "ab", at(1, 10), 0));

        let collected = collector.finish();

        let texts: Vec<&str> = collected.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["ab", "abcd", "abcdef"]);
        assert_eq!(collected.sender_counts["Ann"], 2);
        assert_eq!(collected.sender_counts["Bob"], 1);
        let stats = &collected.stats;
        assert_eq!(stats.total_messages, 3);
        assert_eq!(stats.unique_senders, 2);
        assert_eq!(stats.total_reactions, 3);
        assert!(stats.has_media);
        assert_eq!(stats.avg_length, 4.0);
        assert!((stats.media_percentage - 100.0 / 3.0).abs() < 1e-4);
        assert_eq!(stats.messages_per_day, 1.0);
        assert_eq!(stats.date_range, Some((at(1, 10), at(3, 10))));
    }

    #[test]
    fn test_message_collector_same_day_counts_as_one_day() {
        let mut collector = MessageCollector::default();
        collector.add(formatted("Ann", "x", at(1, 18), 0));
        collector.add(formatted("Ann", "y", at(1, 9), 0));

        assert_eq!(collector.finish().stats.messages_per_day, 2.0);
    }

    #[test]
    fn test_message_collector_empty_has_zero_stats() {
        let stats = MessageCollector::default().finish().stats;

        assert_eq!(stats.total_messages, 0);
        assert_eq!(stats.avg_length, 0.0);
        assert_eq!(stats.media_percentage, 0.0);
        assert_eq!(stats.messages_per_day, 0.0);
        assert!(!stats.has_media);
        assert!(stats.date_range.is_none());
    }

    fn one_message_collection() -> CollectedMessages {
        let mut collector = MessageCollector::default();
        collector.add(formatted("@ann", "Release went fine today", at(2, 10), 1));
        collector.finish()
    }

    #[tokio::test]
    async fn test_analyze_collected_rejects_empty_collection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config(dir.path(), OutputFormat::Json);

        let err = analyze_collected("Team", MessageCollector::default().finish(), &config)
            .await
            .expect_err("no messages");

        assert!(err.to_string().contains("No messages found in chat 'Team'"));
    }

    #[tokio::test]
    async fn test_analyze_collected_without_openai_key_writes_nothing() {
        let _no_key = WithoutOpenAiKey::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config(&dir.path().join("out"), OutputFormat::Both);

        let err = analyze_collected("Team", one_message_collection(), &config)
            .await
            .expect_err("missing key");

        assert!(err.to_string().contains("OPENAI_API_KEY"));
        assert!(!config.output_dir.exists());
    }

    #[tokio::test]
    async fn test_analyze_collected_with_ollama_writes_reports() {
        let server = MockServer::start_async().await;
        let generate = server.mock(|when, then| {
            when.method(POST)
                .path("/api/generate")
                .body_includes("\"model\":\"qwen2.5:3b\"")
                .body_includes("CUSTOM PROMPT")
                .body_includes("Release went fine today");
            then.status(200).json_body(json!({
                "response": "```json\n{\"category\": \"IT\", \"summary\": \"Calm\"}\n```"
            }));
        });
        let _url = EnvVarGuard::set("OLLAMA_BASE_URL", Some(server.base_url().as_str()));

        for verbose in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let prompt_path = dir.path().join("prompt.md");
            std::fs::write(&prompt_path, "CUSTOM PROMPT").expect("write prompt");
            let config = AnalyzerConfig {
                llm_provider: LlmProvider::Ollama,
                prompt_path: Some(prompt_path),
                verbose,
                ..test_config(&dir.path().join("out"), OutputFormat::Both)
            };
            let logs = LogCapture::start();

            let result = analyze_collected("Team", one_message_collection(), &config)
                .await
                .expect("analysis");

            assert_eq!(logs.text().contains("Analysis complete"), verbose);
            assert_eq!(result.category, "IT");
            assert_eq!(result.summary, "Calm");
            assert_eq!(result.key_participants[0].name, "@ann");
            let files = file_names(&config.output_dir);
            assert_eq!(files.len(), 2);
            assert!(files[0].starts_with("Team_") && files[0].ends_with(".json"));
            assert!(files[1].ends_with(".md"));
        }
        generate.assert_calls(2);
    }

    #[tokio::test]
    async fn test_analyze_with_client_offline_reports_telegram_error() {
        let client = offline_telegram_client();

        for verbose in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let config = AnalyzerConfig {
                verbose,
                ..test_config(dir.path(), OutputFormat::Json)
            };
            let logs = LogCapture::start();

            let result = analyze_with_client(&client, "c1_chat_absent_from_config", config).await;

            assert!(matches!(result, Err(Error::TelegramError(_))));
            let announced = logs
                .text()
                .contains("Analyzing chat 'c1_chat_absent_from_config' (provider: OpenAI");
            assert_eq!(announced, verbose);
        }
    }
}
