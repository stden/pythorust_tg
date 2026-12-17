//! AI-powered chat analyzer (Rust port of `chat_analyzer.py`).
//!
//! Features:
//! - Fetch recent messages from a chat with basic filtering
//! - Format data for LLM analysis (OpenAI/Claude/Gemini/Ollama)
//! - Parse JSON response and save as JSON + Markdown reports

use crate::chat::find_chat;
use crate::history::ChatHistory;
use crate::integrations::{ClaudeClient, GeminiClient, OllamaClient, OpenAIClient};
use crate::reactions::count_reactions;
use crate::session::{get_client, SessionLock};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use grammers_client::peer::Peer;
use grammers_client::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
        let provider = std::env::var("CHAT_ANALYZER_LLM_PROVIDER")
            .ok()
            .map(|p| LlmProvider::parse(&p))
            .unwrap_or(LlmProvider::OpenAI);

        let output_dir = std::env::var("ANALYSIS_RESULTS_DIR")
            .or_else(|_| std::env::var("CHAT_ANALYZER_OUTPUT_DIR"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("analysis_results"));

        Self {
            message_limit: 1000,
            days_back: 30,
            llm_provider: provider,
            model: std::env::var("CHAT_ANALYZER_MODEL").ok(),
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
}

impl AnalyzerConfig {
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

/// Finish serialization before opening the destination so an invalid report
/// cannot truncate a previous export.
fn write_json_report(path: &Path, report: &impl Serialize) -> Result<()> {
    ensure_parent_dir(path)?;
    let data = match serde_json::to_string_pretty(report) {
        Ok(data) => data,
        Err(e) => {
            return Err(Error::InvalidArgument(format!(
                "Failed to serialize JSON: {e}"
            )))
        }
    };
    if let Err(e) = std::fs::write(path, data) {
        return Err(Error::InvalidArgument(format!("Failed to write JSON: {e}")));
    }
    Ok(())
}

impl ChatAnalysisResult {
    pub fn save_json(&self, path: &Path) -> Result<()> {
        write_json_report(path, self)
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
    if collected.messages.is_empty() {
        return Err(Error::InvalidArgument(format!(
            "No messages found in chat '{}'",
            chat
        )));
    }

    let messages_text = format_messages_for_llm(&collected.messages);
    let metadata = build_metadata(&collected.stats);
    let prompt_template = load_prompt(config.prompt_path.as_deref());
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

    write_outputs(&result, &config)?;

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

    let mut messages = Vec::new();
    let mut sender_counts: HashMap<String, usize> = HashMap::new();
    let mut unique_senders: HashSet<String> = HashSet::new();
    let mut total_reactions = 0;
    let mut total_length: usize = 0;
    let mut media_count = 0;
    let mut earliest: Option<DateTime<Utc>> = None;
    let mut latest: Option<DateTime<Utc>> = None;

    let mut iter = client.message_history(crate::chat::peer_ref(&peer).await?);
    while let Some(msg) = iter.next().await.transpose() {
        let msg = msg.map_err(|e| Error::TelegramError(e.to_string()))?;

        if messages.len() >= config.message_limit {
            break;
        }

        if let Some(cutoff) = cutoff {
            if msg.date() < cutoff {
                break;
            }
        }

        let text = msg.text();
        let length = text.chars().count();
        if length == 0 || length < config.min_message_length {
            continue;
        }

        if config.exclude_bots && is_bot(&msg) {
            continue;
        }

        let has_media = msg.media().is_some();
        let sender_name = sender_name(&msg);
        let reactions_count = count_reactions(&msg);

        messages.push(FormattedMessage {
            date: msg.date(),
            sender_name: sender_name.clone(),
            text: text.to_string(),
            message_id: msg.id(),
            reactions_count,
            has_media,
        });

        *sender_counts.entry(sender_name.clone()).or_insert(0) += 1;
        unique_senders.insert(sender_name);
        total_reactions += reactions_count;
        total_length += length;
        if has_media {
            media_count += 1;
        }

        earliest = Some(earliest.map_or(msg.date(), |d| d.min(msg.date())));
        latest = Some(latest.map_or(msg.date(), |d| d.max(msg.date())));
    }

    // Reverse to chronological order for better LLM context.
    messages.reverse();

    let total_messages = messages.len();
    let avg_length = if total_messages > 0 {
        total_length as f32 / total_messages as f32
    } else {
        0.0
    };
    let media_percentage = if total_messages > 0 {
        (media_count as f32 / total_messages as f32) * 100.0
    } else {
        0.0
    };
    let messages_per_day = if let Some((start, end)) = earliest.zip(latest) {
        let days = (end - start).num_days().max(0) + 1;
        total_messages as f32 / days as f32
    } else {
        0.0
    };

    let stats = MessageStats {
        total_messages,
        unique_senders: unique_senders.len(),
        total_reactions,
        has_media: media_count > 0,
        avg_length,
        media_percentage,
        messages_per_day,
        date_range: earliest.zip(latest),
    };

    Ok(CollectedMessages {
        messages,
        sender_counts,
        stats,
    })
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

fn load_prompt(prompt_path: Option<&Path>) -> String {
    if let Some(path) = prompt_path {
        if let Ok(text) = std::fs::read_to_string(path) {
            return text;
        }
    }

    let default_path = prompt_dir().join("chat_categorizer.md");
    if let Ok(text) = std::fs::read_to_string(&default_path) {
        return text;
    }

    FALLBACK_PROMPT.to_string()
}

fn prompt_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("PROMPTS_DIR") {
        return PathBuf::from(dir);
    }
    for candidate in [
        PathBuf::from("prompts"),
        PathBuf::from("../prompts"),
        PathBuf::from("../../prompts"),
    ] {
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("prompts")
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

fn sender_name(msg: &grammers_client::message::Message) -> String {
    if let Some(sender) = msg.sender() {
        match sender {
            Peer::User(u) => u
                .username()
                .map(|u| format!("@{}", u))
                .unwrap_or_else(|| u.full_name()),
            Peer::Channel(c) => c.title().to_string(),
            Peer::Group(g) => g.title().unwrap_or("Group").to_string(),
        }
    } else {
        "Unknown".to_string()
    }
}

fn is_bot(msg: &grammers_client::message::Message) -> bool {
    if let Some(Peer::User(u)) = msg.sender() {
        match &u.raw {
            grammers_tl_types::enums::User::User(user) => user.bot,
            grammers_tl_types::enums::User::Empty(_) => false,
        }
    } else {
        false
    }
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
    use crate::history::fixture::{sample, sample_with_user, with_failed_history, with_history};
    use crate::test_support::isolated;
    use chrono::TimeZone;
    use httpmock::prelude::*;

    #[tokio::test]
    async fn test_analysis_filters_history_before_sending_to_openai() -> Result<()> {
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.method(POST).path("/chat/completions")
                .body_includes(SYSTEM_MESSAGE)
                .body_includes("Custom instructions")
                .body_matches(r"Team: Contact card \[media\].*Ada: Работа с Rust")
                .body_excludes("Отлично, спасибо!")
                .json_body_includes(r#"{"model":"gpt-4o-mini","max_tokens":2000}"#);
            then.status(200).json_body(json!({
                "choices":[{"message":{"role":"assistant","content":r#"{"category":"Development"}"#}}]
            }));
        });
        if !isolated(&[
            ("OPENAI_API_KEY", Some("test-key")),
            ("OPENAI_BASE_URL", Some(&server.base_url())),
            ("CHAT_ANALYZER_LLM_PROVIDER", Some("OpenAI")),
            ("CHAT_ANALYZER_MODEL", None),
            ("PROMPTS_DIR", Some("templates")),
            ("ANALYSIS_RESULTS_DIR", Some("reports")),
        ]) {
            completion.assert_calls(2);
            return Ok(());
        }
        drop(crate::session::create_session().await?);
        std::fs::write("config.yml", "chats:\n  team: {type: group, id: 22}\n")?;
        std::fs::create_dir("templates")?;
        std::fs::write("templates/chat_categorizer.md", "Custom instructions")?;

        let mut data = sample_with_user(None, false).await;
        data.message_mut(1).date -= 7 * 86400;
        let post = data.message_mut(2);
        post.message = "Contact card".into();
        post.from_id = Some(post.peer_id.clone());
        let client = data.client.clone();
        with_history(data, async {
            let logs = crate::test_support::capture_logs();
            let mut config = AnalyzerConfig {
                days_back: 1,
                include_media: true,
                output_format: OutputFormat::parse("both"),
                ..AnalyzerConfig::default()
            };
            let report = run("team", config.clone()).await?;
            let output = logs.text();
            assert!(output.contains("Analyzing chat 'team'"));
            assert!(output.contains("Analysis complete"));
            assert_eq!(report.category, "Development");
            let metrics = report.activity_metrics;
            assert_eq!((metrics.total_messages, metrics.active_users), (2, 2));
            assert_eq!(
                (metrics.messages_per_day, metrics.media_percentage),
                (2.0, 50.0)
            );
            assert_eq!(std::fs::read_dir("reports")?.count(), 2);

            config.verbose = false;
            config.output_dir = "quiet".into();
            let quiet_report = run("team", config.clone()).await?;
            assert_eq!(quiet_report.category, report.category);
            assert_eq!(std::fs::read_dir("quiet")?.count(), 2);
            assert_eq!(logs.text().matches("Analysis complete").count(), 1);

            let failed = with_failed_history(sample().await, run("11", config.clone())).await;
            assert!(matches!(failed, Err(Error::TelegramError(_))));

            config.min_message_length = 1;
            config.message_limit = 2;
            config.days_back = 0;
            let direct = collect_messages(&client, "11", &config).await?;
            assert_eq!(direct.messages[0].sender_name, "Unknown");
            assert_eq!(direct.messages[1].sender_name, "Ada");
            let channel = collect_messages(&client, "33", &config).await?;
            assert_eq!(channel.messages[0].sender_name, "News");
            config.min_message_length = 100;
            let error = run("33", config).await.unwrap_err();
            assert!(matches!(error, Error::InvalidArgument(msg) if msg.contains("No messages")));
            assert!(!logs.text().contains("Analyzing chat '33'"));
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn bot_filter_keeps_messages_from_deleted_accounts() {
        use grammers_tl_types::{enums, types};

        let mut data = sample_with_user(Some("review_bot"), true).await;
        assert!(is_bot(&data.messages[3]));
        data.message_mut(3).from_id = Some(types::PeerUser { user_id: 98 }.into());
        let msg = &data.messages[3];
        assert!(
            matches!(msg.sender(), Some(Peer::User(user)) if matches!(user.raw, enums::User::Empty(_)))
        );
        assert!(!is_bot(msg));
    }

    #[tokio::test]
    async fn test_bot_filter_excludes_bot_messages_from_participant_counts() -> Result<()> {
        if !isolated(&[]) {
            return Ok(());
        }
        let data = sample_with_user(Some("review_bot"), true).await;
        let client = data.client.clone();
        with_history(data, async {
            let mut config = AnalyzerConfig::default();
            let filtered = collect_messages(&client, "22", &config).await?;
            assert!(filtered.messages.is_empty() && filtered.sender_counts.is_empty());
            config.exclude_bots = false;
            let all = collect_messages(&client, "22", &config).await?;
            assert_eq!(all.sender_counts["@review_bot"], 2);
            assert_eq!(all.stats.unique_senders, 1);
            Ok(())
        })
        .await
    }

    #[test]
    fn test_sparse_markdown_omits_unspecified_discussion_details() {
        let raw = r#"```
        {"topics":[{"name":"Rust"}], "discussions":[
            {"title":"Release","participants":["Ada","Bo"]},{"title":"Follow up"}
        ]}
        ```"#;
        let report = build_result("team", raw, &sample_stats(), &HashMap::new());
        let markdown = report.to_markdown();
        assert!(markdown.contains("**Participants:** Ada, Bo"));
        assert_eq!(markdown.matches("**Participants:**").count(), 1);
        assert!(!markdown.contains("**Date:**"));
        assert!(!markdown.contains("**Key Messages:**"));
    }

    #[tokio::test]
    async fn test_analysis_dispatches_provider_models_and_system_prompts() -> Result<()> {
        let server = MockServer::start_async().await;
        let url = server.base_url();
        let cases = [
            (
                "Claude",
                "claude-sonnet-4-5-20250929",
                "/messages",
                json!({
                    "content":[{"type":"text","text":"Claude"}]
                }),
            ),
            (
                "Gemini",
                "gemini-2.0-flash",
                "/models/gemini-2.0-flash:generateContent",
                json!({
                    "candidates":[{"content":{"role":"model","parts":[{"text":"Gemini"}]}}]
                }),
            ),
            (
                "Ollama",
                "qwen2.5:3b",
                "/api/generate",
                json!({"response":"Ollama"}),
            ),
        ];
        for (_, _, path, response) in &cases {
            server.mock(|when, then| {
                when.method(POST)
                    .path(*path)
                    .body_includes(SYSTEM_MESSAGE)
                    .body_includes("Read this");
                then.status(200).json_body(response.clone());
            });
        }
        if !isolated(&[
            ("ANTHROPIC_API_KEY", Some("test-key")),
            ("ANTHROPIC_BASE_URL", Some(&url)),
            ("GOOGLE_API_KEY", Some("test-key")),
            ("GEMINI_BASE_URL", Some(&url)),
            ("OLLAMA_BASE_URL", Some(&url)),
        ]) {
            return Ok(());
        }
        for (name, model, _, _) in cases {
            let provider = LlmProvider::parse(name);
            assert_eq!(provider.default_model(), model);
            assert_eq!(
                call_llm(provider, model, "Read this", 0.3, 500).await?,
                name
            );
        }
        Ok(())
    }

    #[test]
    fn test_missing_custom_prompt_uses_project_or_builtin_template() -> Result<()> {
        if !isolated(&[("PROMPTS_DIR", None)]) {
            return Ok(());
        }
        std::fs::create_dir_all("project/src/bin")?;
        std::env::set_current_dir("project/src/bin")?;
        let missing = Some(Path::new("missing.md"));
        assert_eq!(load_prompt(missing), FALLBACK_PROMPT);
        std::fs::create_dir("../../prompts")?;
        std::fs::write("../../prompts/chat_categorizer.md", "Project prompt")?;
        assert_eq!(load_prompt(missing), "Project prompt");
        Ok(())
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
    fn test_build_result_preserves_local_stats_on_invalid_response() {
        let counts = HashMap::from([("Ada".to_owned(), 7), ("Bo".to_owned(), 3)]);
        let stats = MessageStats {
            unique_senders: counts.len(),
            date_range: None,
            ..sample_stats()
        };
        let result = build_result("team", "not json", &stats, &counts);

        assert_eq!(result.category, "Unknown");
        assert_eq!(result.sentiment, "neutral");
        assert_eq!(result.activity_metrics.total_messages, 10);
        assert_eq!(result.activity_metrics.active_users, 2);
        assert_eq!(result.activity_metrics.reactions_count, 7);
        assert_eq!(result.key_participants.len(), 2);
        assert_eq!(result.key_participants[0].name, "Ada");
        assert_eq!(result.key_participants[0].message_count, 7);
        let markdown = result.to_markdown();
        assert!(!markdown.contains("**Period:**"));
        assert!(!markdown.contains("Summary"));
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

    fn sample_stats() -> MessageStats {
        let start = chrono::Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let end = chrono::Utc.with_ymd_and_hms(2024, 1, 3, 0, 0, 0).unwrap();
        MessageStats {
            total_messages: 10,
            unique_senders: 4,
            total_reactions: 7,
            has_media: true,
            avg_length: 12.0,
            media_percentage: 20.0,
            messages_per_day: 5.0,
            date_range: Some((start, end)),
        }
    }

    #[test]
    fn metadata_includes_date_range_and_counts() {
        let meta = build_metadata(&sample_stats());
        assert_eq!(meta["total_messages"], 10);
        assert_eq!(meta["unique_senders"], 4);
        assert_eq!(meta["total_reactions"], 7);
        assert!(meta["date_range"]["start"]
            .as_str()
            .unwrap()
            .contains("2024-01-01"));
    }

    #[test]
    fn test_build_prompt_includes_custom_template_and_chat_context() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("custom.md");
        std::fs::write(&path, "Find unresolved questions.")?;
        let template = load_prompt(Some(&path));
        let meta = build_metadata(&sample_stats());
        let prompt = build_prompt(&template, "Ada: When do we ship?", &meta, "team");

        assert!(prompt.starts_with("Find unresolved questions."));
        assert!(prompt.contains(&serde_json::to_string_pretty(&meta)?));
        assert!(prompt.contains("## Chat Name\nteam"));
        assert!(prompt.contains("## Messages\nAda: When do we ship?"));
        Ok(())
    }

    #[test]
    fn test_write_outputs_keeps_full_discussion_in_json_and_shortens_markdown() -> Result<()> {
        let reply = json!({
            "category": "Engineering",
            "subcategories": ["Rust", null, "Testing"],
            "summary": "The release is ready.",
            "topics": [{"name": "Deploy", "mentions": 2, "key_message_ids": [11, "bad", 13]}],
            "discussions": [{
                "title": "Timing",
                "date": "2024-01-03",
                "participants": ["Ada", "Bo", "Cy", "Dee", "Ed", "Fay", "Gus", "Hal", "Ivy", "Jo", "Kai"],
                "messages_count": 8,
                "summary": "Deploy on Friday."
            }],
            "key_participants": [{"name": "Ada", "message_count": 4, "engagement_score": 8.5}],
            "insights": ["Tests passed.", null],
            "recommendations": ["Tag the release."]
        });
        let raw = format!("```json\n{reply}\n```");
        let counts = HashMap::from([("Bo".to_owned(), 6)]);
        let mut result = build_result("team/dev", &raw, &sample_stats(), &counts);
        result.analyzed_at = Utc.with_ymd_and_hms(2024, 1, 4, 12, 0, 0).unwrap();
        let dir = tempfile::tempdir()?;
        let config = AnalyzerConfig {
            output_dir: dir.path().join("reports"),
            ..AnalyzerConfig::default()
        };
        write_outputs(&result, &config)?;

        let base = config.output_dir.join("team_dev_20240104_120000");
        let report: Value = serde_json::from_slice(&std::fs::read(base.with_extension("json"))?)?;
        assert_eq!(report["chat_name"], "team/dev");
        assert_eq!(report["subcategories"], json!(["Rust", "Testing"]));
        assert_eq!(report["topics"][0]["key_message_ids"], json!([11, 13]));
        assert_eq!(report["discussions"], reply["discussions"]);
        assert_eq!(report["key_participants"], reply["key_participants"]);
        assert_eq!(report["insights"], json!(["Tests passed."]));
        assert_eq!(report["activity_metrics"]["media_percentage"], 20.0);

        let markdown = std::fs::read_to_string(base.with_extension("md"))?;
        assert!(markdown.contains("The release is ready."));
        assert!(markdown.contains("**Key Messages:** 11, 13"));
        assert!(markdown.contains("Ivy, Jo (+1 more)"));
        assert!(!markdown.contains("Kai"));
        assert!(markdown.contains("Deploy on Friday."));
        assert!(markdown.contains("**Ada** — 4 messages (engagement: 8.5/10)"));
        assert!(markdown.contains("- Tag the release."));
        Ok(())
    }

    #[test]
    fn test_write_outputs_respects_single_format_selection() -> Result<()> {
        let result = build_result("team", "{}", &sample_stats(), &HashMap::new());
        for (format, extension) in [
            ("JSON", "json"),
            ("json", "json"),
            ("md", "md"),
            ("Markdown", "md"),
        ] {
            let logs = crate::test_support::capture_logs();
            let dir = tempfile::tempdir()?;
            let config = AnalyzerConfig {
                output_dir: dir.path().to_owned(),
                output_format: OutputFormat::parse(format),
                verbose: format != extension,
                ..AnalyzerConfig::default()
            };
            write_outputs(&result, &config)?;

            let mut files = std::fs::read_dir(dir.path())?;
            let path = files.next().expect("expected one report")?.path();
            assert_eq!(path.extension().unwrap(), extension);
            assert!(files.next().is_none());
            assert_eq!(
                logs.text().contains(&path.display().to_string()),
                config.verbose
            );
        }
        Ok(())
    }

    #[test]
    fn invalid_report_keys_leave_existing_json_intact() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let mut counts = HashMap::new();
        write_json_report(file.path(), &counts)?;
        assert_eq!(std::fs::read(file.path())?, b"{}");
        assert!(matches!(write_json_report(Path::new(""), &counts),
            Err(Error::InvalidArgument(msg)) if msg.contains("write JSON")));

        // An empty map is valid JSON, but a tuple is not a valid JSON key.
        counts.insert(("team", "person"), 1);
        let result = write_json_report(file.path(), &counts);
        assert!(
            matches!(result, Err(Error::InvalidArgument(msg)) if msg.contains("serialize JSON"))
        );
        assert_eq!(std::fs::read(file.path())?, b"{}");
        Ok(())
    }

    #[test]
    fn test_write_outputs_rejects_a_file_as_output_directory() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let config = AnalyzerConfig {
            output_dir: file.path().to_owned(),
            ..AnalyzerConfig::default()
        };
        let result = build_result("team", "{}", &sample_stats(), &HashMap::new());
        assert!(matches!(
            write_outputs(&result, &config),
            Err(Error::InvalidArgument(_))
        ));
        let nested = file.path().join("report.json");
        assert!(result
            .save_json(&nested)
            .unwrap_err()
            .to_string()
            .contains("create directories"));
        let dir = tempfile::tempdir()?;
        assert!(result
            .save_json(dir.path())
            .unwrap_err()
            .to_string()
            .contains("write JSON"));
        assert!(result
            .save_markdown(dir.path())
            .unwrap_err()
            .to_string()
            .contains("write Markdown"));
        Ok(())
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
}
