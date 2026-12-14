//! CRM Parser - Extract contacts, companies, and deal stages from chat messages
//!
//! Based on the CRM idea from example_channel chat - automatically parse conversations
//! to extract business information

use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};
use async_openai::{
    config::OpenAIConfig,
    types::chat::{
        ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestSystemMessageContent, ChatCompletionRequestUserMessage,
        ChatCompletionRequestUserMessageContent, CreateChatCompletionRequest,
    },
    Client as OpenAIClient,
};
use chrono::{DateTime, Utc};
use grammers_client::message::Message;
use serde::{Deserialize, Serialize};

const CRM_EXTRACTION_PROMPT: &str = r#"Ты — эксперт по CRM и продажам. Проанализируй переписку и извлеки структурированные данные.

Извлеки следующую информацию в JSON формате:
{
  "contacts": [
    {
      "name": "Имя контакта",
      "company": "Название компании",
      "role": "Должность",
      "phone": "телефон если есть",
      "email": "email если есть",
      "telegram": "@username если есть"
    }
  ],
  "deals": [
    {
      "title": "Краткое название сделки",
      "description": "Описание что обсуждается",
      "stage": "один из: lead|qualification|proposal|negotiation|closed_won|closed_lost",
      "estimated_value": "сумма если упоминается",
      "next_action": "следующий шаг",
      "deadline": "дедлайн если упоминается"
    }
  ],
  "action_items": [
    {
      "task": "описание задачи",
      "assignee": "кто должен сделать",
      "due_date": "когда если известно"
    }
  ],
  "sentiment": "positive|neutral|negative",
  "summary": "краткое резюме переписки в 1-2 предложения"
}

Отвечай ТОЛЬКО валидным JSON без дополнительного текста."#;

/// Extracted contact information
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Contact {
    pub name: Option<String>,
    pub company: Option<String>,
    pub role: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub telegram: Option<String>,
}

/// Deal/opportunity information
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Deal {
    pub title: Option<String>,
    pub description: Option<String>,
    pub stage: Option<String>,
    pub estimated_value: Option<String>,
    pub next_action: Option<String>,
    pub deadline: Option<String>,
}

/// Action item from conversation
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ActionItem {
    pub task: Option<String>,
    pub assignee: Option<String>,
    pub due_date: Option<String>,
}

/// Full CRM extraction result
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CrmExtraction {
    pub contacts: Vec<Contact>,
    pub deals: Vec<Deal>,
    pub action_items: Vec<ActionItem>,
    pub sentiment: Option<String>,
    pub summary: Option<String>,
}

/// CRM parser configuration
pub struct CrmConfig {
    /// OpenAI model to use
    pub model: String,
    /// Maximum messages to analyze
    pub max_messages: usize,
}

impl Default for CrmConfig {
    fn default() -> Self {
        Self {
            model: "gpt-4o-mini".to_string(),
            max_messages: 100,
        }
    }
}

/// Parse chat for CRM data
pub async fn parse_chat(chat_name: &str, config: CrmConfig) -> Result<CrmExtraction> {
    let api_key = std::env::var("OPENAI_API_KEY")
        .map_err(|_| Error::InvalidArgument("OPENAI_API_KEY not set".to_string()))?;

    let openai_config = OpenAIConfig::new().with_api_key(api_key);
    let openai_client = OpenAIClient::with_config(openai_config);

    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    println!("🔍 Анализирую чат '{}' для CRM...", chat_name);

    let chat = crate::chat::find_chat(&client, chat_name).await?;

    // Collect messages
    let mut messages: Vec<(String, String, DateTime<Utc>)> = Vec::new();
    let mut iter = client.iter_messages(crate::chat::peer_ref(&chat).await?);

    while let Some(msg_result) = iter.next().await.transpose() {
        if messages.len() >= config.max_messages {
            break;
        }

        if let Ok(msg) = msg_result {
            messages.extend(conversation_entry(&msg));
        }
    }

    extract_from_messages(&openai_client, &config.model, messages).await
}

/// Sender, trimmed text and time of a message; `None` when it has no text.
fn conversation_entry(msg: &Message) -> Option<(String, String, DateTime<Utc>)> {
    let text = msg.text().trim().to_string();
    if text.is_empty() {
        return None;
    }
    let sender = crate::chat::sender_label(msg.sender());
    Some((sender, text, crate::chat::message_date(msg)))
}

/// CRM data from messages collected newest first; no AI call when there are none.
async fn extract_from_messages(
    client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    mut messages: Vec<(String, String, DateTime<Utc>)>,
) -> Result<CrmExtraction> {
    if messages.is_empty() {
        return Ok(CrmExtraction::default());
    }

    // Reverse to chronological order
    messages.reverse();

    // Prepare conversation text
    let conversation = messages
        .iter()
        .map(|(sender, text, ts)| format!("[{}] {}: {}", ts.format("%d.%m %H:%M"), sender, text))
        .collect::<Vec<_>>()
        .join("\n");

    // Extract CRM data with AI
    extract_crm_data(client, model, &conversation).await
}

async fn extract_crm_data(
    client: &OpenAIClient<OpenAIConfig>,
    model: &str,
    conversation: &str,
) -> Result<CrmExtraction> {
    let request = CreateChatCompletionRequest {
        model: model.to_string(),
        messages: vec![
            ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                content: ChatCompletionRequestSystemMessageContent::Text(
                    CRM_EXTRACTION_PROMPT.to_string(),
                ),
                name: None,
            }),
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: ChatCompletionRequestUserMessageContent::Text(format!(
                    "Проанализируй эту переписку:\n\n{}",
                    conversation
                )),
                name: None,
            }),
        ],
        temperature: Some(0.3), // Lower temperature for more consistent JSON
        max_completion_tokens: Some(2000),
        ..Default::default()
    };

    let response = client
        .chat()
        .create(request)
        .await
        .map_err(|e| Error::OpenAiError(e.to_string()))?;

    let content = response
        .choices
        .first()
        .and_then(|c| c.message.content.as_ref())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    // Parse JSON response
    let extraction: CrmExtraction = serde_json::from_str(&content).unwrap_or_else(|e| {
        eprintln!("⚠️ Ошибка парсинга JSON: {}", e);
        eprintln!("Ответ AI: {}", content);
        CrmExtraction::default()
    });

    Ok(extraction)
}

/// Export CRM data to CSV
pub fn export_contacts_csv(extraction: &CrmExtraction) -> String {
    let mut csv = String::from("name,company,role,phone,email,telegram\n");

    for contact in &extraction.contacts {
        csv.push_str(&format!(
            "\"{}\",\"{}\",\"{}\",\"{}\",\"{}\",\"{}\"\n",
            contact.name.as_deref().unwrap_or(""),
            contact.company.as_deref().unwrap_or(""),
            contact.role.as_deref().unwrap_or(""),
            contact.phone.as_deref().unwrap_or(""),
            contact.email.as_deref().unwrap_or(""),
            contact.telegram.as_deref().unwrap_or(""),
        ));
    }

    csv
}

/// Export deals to CSV
pub fn export_deals_csv(extraction: &CrmExtraction) -> String {
    let mut csv = String::from("title,description,stage,value,next_action,deadline\n");

    for deal in &extraction.deals {
        csv.push_str(&format!(
            "\"{}\",\"{}\",\"{}\",\"{}\",\"{}\",\"{}\"\n",
            deal.title.as_deref().unwrap_or(""),
            deal.description.as_deref().unwrap_or(""),
            deal.stage.as_deref().unwrap_or(""),
            deal.estimated_value.as_deref().unwrap_or(""),
            deal.next_action.as_deref().unwrap_or(""),
            deal.deadline.as_deref().unwrap_or(""),
        ));
    }

    csv
}

/// Print CRM extraction in human-readable format
pub fn print_extraction(extraction: &CrmExtraction) {
    print!("{}", format_extraction(extraction));
}

/// Human-readable CRM report, exactly as [`print_extraction`] prints it.
fn format_extraction(extraction: &CrmExtraction) -> String {
    let mut out = String::from("\n📊 CRM Extraction Results\n\n");

    if let Some(summary) = &extraction.summary {
        out.push_str(&format!("📝 Summary: {}\n\n", summary));
    }

    if let Some(sentiment) = &extraction.sentiment {
        let emoji = match sentiment.as_str() {
            "positive" => "😊",
            "negative" => "😟",
            _ => "😐",
        };
        out.push_str(&format!("💭 Sentiment: {} {}\n\n", sentiment, emoji));
    }

    if !extraction.contacts.is_empty() {
        out.push_str(&format!("👥 Contacts ({}):\n", extraction.contacts.len()));
        for contact in &extraction.contacts {
            out.push_str(&format!(
                "  • {} ({}) @ {}\n",
                contact.name.as_deref().unwrap_or("Unknown"),
                contact.role.as_deref().unwrap_or("N/A"),
                contact.company.as_deref().unwrap_or("N/A")
            ));
            if let Some(email) = &contact.email {
                out.push_str(&format!("    📧 {}\n", email));
            }
            if let Some(phone) = &contact.phone {
                out.push_str(&format!("    📞 {}\n", phone));
            }
        }
        out.push('\n');
    }

    if !extraction.deals.is_empty() {
        out.push_str(&format!("💼 Deals ({}):\n", extraction.deals.len()));
        for deal in &extraction.deals {
            out.push_str(&format!(
                "  • {} [{}]\n",
                deal.title.as_deref().unwrap_or("Untitled"),
                deal.stage.as_deref().unwrap_or("unknown")
            ));
            if let Some(value) = &deal.estimated_value {
                out.push_str(&format!("    💰 {}\n", value));
            }
            if let Some(action) = &deal.next_action {
                out.push_str(&format!("    ➡️ Next: {}\n", action));
            }
        }
        out.push('\n');
    }

    if !extraction.action_items.is_empty() {
        out.push_str(&format!(
            "✅ Action Items ({}):\n",
            extraction.action_items.len()
        ));
        for item in &extraction.action_items {
            out.push_str(&format!(
                "  □ {} ({})\n",
                item.task.as_deref().unwrap_or("No description"),
                item.assignee.as_deref().unwrap_or("Unassigned")
            ));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WithoutOpenAiKey;
    use crate::test_support::{
        incoming_text, mock_openai_client, offline_telegram_client, openai_completion_body,
    };
    use chrono::TimeZone;
    use httpmock::prelude::*;

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 3, 5, hour, minute, 0)
            .single()
            .expect("valid date")
    }

    fn full_extraction() -> CrmExtraction {
        CrmExtraction {
            contacts: vec![
                Contact {
                    name: Some("Ann".to_string()),
                    company: Some("Acme".to_string()),
                    role: Some("CTO".to_string()),
                    phone: Some("+100".to_string()),
                    email: Some("ann@example.com".to_string()),
                    telegram: None,
                },
                Contact::default(),
            ],
            deals: vec![
                Deal {
                    title: Some("Pilot".to_string()),
                    stage: Some("proposal".to_string()),
                    estimated_value: Some("$5k".to_string()),
                    next_action: Some("Send offer".to_string()),
                    ..Default::default()
                },
                Deal::default(),
            ],
            action_items: vec![
                ActionItem {
                    task: Some("Call Ann".to_string()),
                    assignee: Some("Bob".to_string()),
                    due_date: None,
                },
                ActionItem::default(),
            ],
            sentiment: Some("positive".to_string()),
            summary: Some("Pilot agreed".to_string()),
        }
    }

    #[test]
    fn test_export_contacts_csv() {
        let extraction = CrmExtraction {
            contacts: vec![Contact {
                name: Some("Sample Contact".to_string()),
                company: Some("Acme Corp".to_string()),
                role: Some("CEO".to_string()),
                email: Some("contact@example.com".to_string()),
                phone: None,
                telegram: Some("@sample_contact".to_string()),
            }],
            ..Default::default()
        };

        let csv = export_contacts_csv(&extraction);
        assert!(csv.contains("Sample Contact"));
        assert!(csv.contains("Acme Corp"));
        assert!(csv.contains("contact@example.com"));
    }

    #[test]
    fn test_export_deals_csv() {
        let extraction = CrmExtraction {
            deals: vec![Deal {
                title: Some("Big Deal".to_string()),
                stage: Some("negotiation".to_string()),
                estimated_value: Some("$10000".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let csv = export_deals_csv(&extraction);
        assert!(csv.contains("Big Deal"));
        assert!(csv.contains("negotiation"));
        assert!(csv.contains("$10000"));
    }

    #[test]
    fn test_format_extraction_renders_every_section() {
        let report = format_extraction(&full_extraction());

        assert_eq!(
            report,
            "\n📊 CRM Extraction Results\n\n\
             📝 Summary: Pilot agreed\n\n\
             💭 Sentiment: positive 😊\n\n\
             👥 Contacts (2):\n\
             \x20 • Ann (CTO) @ Acme\n\
             \x20   📧 ann@example.com\n\
             \x20   📞 +100\n\
             \x20 • Unknown (N/A) @ N/A\n\
             \n\
             💼 Deals (2):\n\
             \x20 • Pilot [proposal]\n\
             \x20   💰 $5k\n\
             \x20   ➡️ Next: Send offer\n\
             \x20 • Untitled [unknown]\n\
             \n\
             ✅ Action Items (2):\n\
             \x20 □ Call Ann (Bob)\n\
             \x20 □ No description (Unassigned)\n"
        );
    }

    #[test]
    fn test_format_extraction_sentiment_emoji_and_empty_sections() {
        let negative = CrmExtraction {
            sentiment: Some("negative".to_string()),
            ..Default::default()
        };
        let mixed = CrmExtraction {
            sentiment: Some("mixed".to_string()),
            ..Default::default()
        };

        assert!(format_extraction(&negative).contains("💭 Sentiment: negative 😟"));
        assert!(format_extraction(&mixed).contains("💭 Sentiment: mixed 😐"));
        assert_eq!(
            format_extraction(&CrmExtraction::default()),
            "\n📊 CRM Extraction Results\n\n"
        );
        print_extraction(&CrmExtraction::default());
    }

    #[test]
    fn test_conversation_entry_skips_blank_text() {
        let client = offline_telegram_client();

        assert!(conversation_entry(&incoming_text(&client, 1, "   ", 0)).is_none());

        let (sender, text, timestamp) =
            conversation_entry(&incoming_text(&client, 2, "  Hello  ", 3600))
                .expect("text message");
        assert_eq!(sender, "Unknown");
        assert_eq!(text, "Hello");
        assert_eq!(timestamp.timestamp(), 3600);
    }

    #[tokio::test]
    async fn test_extract_from_messages_without_messages_skips_ai() {
        let server = MockServer::start_async().await;
        let completion = server.mock(|when, then| {
            when.any_request();
            then.status(500);
        });

        let extraction =
            extract_from_messages(&mock_openai_client(&server), "gpt-4o-mini", Vec::new())
                .await
                .expect("empty extraction");

        assert!(extraction.contacts.is_empty());
        assert!(extraction.summary.is_none());
        completion.assert_calls(0);
    }

    #[tokio::test]
    async fn test_extract_from_messages_sends_chronological_conversation() {
        let server = MockServer::start_async().await;
        let reply = r#"{"contacts":[{"name":"Ann"}],"deals":[],"action_items":[],"summary":"ok"}"#;
        let completion = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"model\":\"crm-model\"")
                .body_includes("[05.03 10:00] Ann: first\\n[05.03 10:05] @bob: second");
            then.status(200)
                .json_body(openai_completion_body(Some(reply)));
        });
        // Collected newest first, as Telegram returns them.
        let messages = vec![
            ("@bob".to_string(), "second".to_string(), at(10, 5)),
            ("Ann".to_string(), "first".to_string(), at(10, 0)),
        ];

        let extraction = extract_from_messages(&mock_openai_client(&server), "crm-model", messages)
            .await
            .expect("extraction");

        completion.assert_calls(1);
        assert_eq!(extraction.contacts[0].name.as_deref(), Some("Ann"));
        assert_eq!(extraction.summary.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn test_extract_crm_data_invalid_json_returns_default() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200)
                .json_body(openai_completion_body(Some("not json at all")));
        });

        let extraction = extract_crm_data(&mock_openai_client(&server), "m", "chat")
            .await
            .expect("fallback extraction");

        assert!(extraction.contacts.is_empty());
        assert!(extraction.summary.is_none());
    }

    #[tokio::test]
    async fn test_extract_crm_data_without_choices_returns_default() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200).json_body(openai_completion_body(None));
        });

        let extraction = extract_crm_data(&mock_openai_client(&server), "m", "chat")
            .await
            .expect("fallback extraction");

        assert!(extraction.deals.is_empty());
    }

    #[tokio::test]
    async fn test_extract_crm_data_api_error_is_reported() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(400).json_body(serde_json::json!({
                "error": {"message": "bad request", "type": "invalid_request_error"}
            }));
        });

        let result = extract_crm_data(&mock_openai_client(&server), "m", "chat").await;

        assert!(matches!(result, Err(Error::OpenAiError(_))));
    }

    #[tokio::test]
    async fn test_parse_chat_without_api_key_fails_before_connecting() {
        let _no_key = WithoutOpenAiKey::new();

        let result = parse_chat("any", CrmConfig::default()).await;

        assert!(
            matches!(result, Err(Error::InvalidArgument(ref msg)) if msg == "OPENAI_API_KEY not set")
        );
    }

    #[test]
    fn test_crm_config_default_values() {
        let config = CrmConfig::default();

        assert_eq!(config.model, "gpt-4o-mini");
        assert_eq!(config.max_messages, 100);
    }
}
