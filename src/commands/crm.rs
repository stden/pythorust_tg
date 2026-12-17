//! CRM Parser - Extract contacts, companies, and deal stages from chat messages
//!
//! Based on the CRM idea from example_channel chat - automatically parse conversations
//! to extract business information

use crate::error::{Error, Result};
use crate::history::ChatHistory;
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
    let mut iter = client.message_history(crate::chat::peer_ref(&chat).await?);

    while let Some(msg_result) = iter.next().await.transpose() {
        if messages.len() >= config.max_messages {
            break;
        }

        if let Ok(msg) = msg_result {
            let text = msg.text().trim().to_string();
            if text.is_empty() {
                continue;
            }

            let sender = if let Some(sender) = msg.sender() {
                match sender {
                    grammers_client::peer::Peer::User(u) => u
                        .username()
                        .map(|s| format!("@{}", s))
                        .unwrap_or_else(|| u.full_name()),

                    grammers_client::peer::Peer::Channel(c) => c.title().to_string(),
                    grammers_client::peer::Peer::Group(g) => {
                        g.title().unwrap_or("Group").to_string()
                    }
                }
            } else {
                "Unknown".to_string()
            };

            let timestamp: DateTime<Utc> = msg.date();
            messages.push((sender, text, timestamp));
        }
    }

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
    let extraction = extract_crm_data(&openai_client, &config.model, &conversation).await?;

    Ok(extraction)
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
    println!("\n📊 CRM Extraction Results\n");

    if let Some(summary) = &extraction.summary {
        println!("📝 Summary: {}\n", summary);
    }

    if let Some(sentiment) = &extraction.sentiment {
        let emoji = match sentiment.as_str() {
            "positive" => "😊",
            "negative" => "😟",
            _ => "😐",
        };
        println!("💭 Sentiment: {} {}\n", sentiment, emoji);
    }

    if !extraction.contacts.is_empty() {
        println!("👥 Contacts ({}):", extraction.contacts.len());
        for contact in &extraction.contacts {
            println!(
                "  • {} ({}) @ {}",
                contact.name.as_deref().unwrap_or("Unknown"),
                contact.role.as_deref().unwrap_or("N/A"),
                contact.company.as_deref().unwrap_or("N/A")
            );
            if let Some(email) = &contact.email {
                println!("    📧 {}", email);
            }
            if let Some(phone) = &contact.phone {
                println!("    📞 {}", phone);
            }
        }
        println!();
    }

    if !extraction.deals.is_empty() {
        println!("💼 Deals ({}):", extraction.deals.len());
        for deal in &extraction.deals {
            println!(
                "  • {} [{}]",
                deal.title.as_deref().unwrap_or("Untitled"),
                deal.stage.as_deref().unwrap_or("unknown")
            );
            if let Some(value) = &deal.estimated_value {
                println!("    💰 {}", value);
            }
            if let Some(action) = &deal.next_action {
                println!("    ➡️ Next: {}", action);
            }
        }
        println!();
    }

    if !extraction.action_items.is_empty() {
        println!("✅ Action Items ({}):", extraction.action_items.len());
        for item in &extraction.action_items {
            println!(
                "  □ {} ({})",
                item.task.as_deref().unwrap_or("No description"),
                item.assignee.as_deref().unwrap_or("Unassigned")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::fixture::{sample, sample_with_user, with_failed_history, with_history};
    use crate::test_support::isolated;
    use httpmock::prelude::*;
    use serde_json::json;

    #[tokio::test]
    async fn test_crm_requires_api_key_before_session_access() {
        if isolated(&[("OPENAI_API_KEY", None)]) {
            let result = parse_chat("@ada", CrmConfig::default()).await;
            assert!(
                matches!(result, Err(Error::InvalidArgument(msg)) if msg.contains("OPENAI_API_KEY"))
            );
        }
    }

    #[tokio::test]
    async fn test_crm_extracts_structured_data_and_handles_unusable_replies() -> Result<()> {
        let server = MockServer::start_async().await;
        let extraction = json!({
            "contacts":[
                {"name":"Ada","email":"ada@example.org","phone":"123","role":"Lead","company":"A"},
                {"name":"Ben"}
            ],
            "deals":[
                {"title":"Release","stage":"lead","estimated_value":"500","next_action":"Review"},
                {"title":"Maintenance"}
            ],
            "action_items":[{"task":"Review","assignee":"Ada"}],
            "sentiment":"positive", "summary":"Release planning"
        });
        let success = server.mock(|when, then| {
            when.method(POST).path("/chat/completions")
                .body_matches("Unknown: On it.*@ada: !linear Release").body_excludes("Review please");
            then.status(200).json_body(json!({
                "id":"crm","object":"chat.completion","created":1,"model":"gpt-4o-mini",
                "choices":[{"index":0,"message":{"role":"assistant","content":extraction.to_string()}}]
            }));
        });
        let invalid = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("News: Release notes");
            then.status(200).json_body(json!({
                "id":"invalid","object":"chat.completion","created":1,"model":"gpt-4o-mini",
                "choices":[{"index":0,"message":{"role":"assistant","content":"not JSON"}}]
            }));
        });
        let rejected = server.mock(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_matches("Ada: Отлично, спасибо!.*Team: Работа с Rust");
            then.status(400).json_body(
                json!({"error":{"message":"bad request","type":"invalid_request_error"}}),
            );
        });
        if !isolated(&[
            ("OPENAI_API_KEY", Some("test-key")),
            ("OPENAI_BASE_URL", Some(&server.base_url())),
            ("TELEGRAM_LOCK_FILE", Some("crm.lock")),
        ]) {
            success.assert_calls(1);
            invalid.assert_calls(1);
            rejected.assert_calls(1);
            return Ok(());
        }
        drop(crate::session::create_session().await?);
        let mut data = sample_with_user(None, false).await;
        let post = data.message_mut(3);
        post.from_id = Some(post.peer_id.clone());
        with_history(data, async {
            let config = CrmConfig {
                max_messages: 2,
                ..CrmConfig::default()
            };
            // A failed read must not consume one of the two text slots.
            let result = with_failed_history(sample().await, parse_chat("@ada", config)).await?;
            assert_eq!(result.summary.as_deref(), Some("Release planning"));
            assert_eq!(result.action_items[0].assignee.as_deref(), Some("Ada"));
            assert!(export_contacts_csv(&result).contains("ada@example.org"));
            assert!(export_deals_csv(&result).contains("Review"));
            assert_eq!(result.contacts[1].email, None);
            assert_eq!(result.deals[1].estimated_value, None);
            print_extraction(&result);

            let empty = CrmConfig {
                max_messages: 0,
                ..CrmConfig::default()
            };
            let skipped = parse_chat("22", empty).await?;
            let invalid = parse_chat("33", CrmConfig::default()).await?;
            for report in [skipped, invalid] {
                assert!(report.contacts.is_empty() && report.deals.is_empty());
                assert!(report.summary.is_none());
                print_extraction(&report);
            }
            assert!(matches!(
                parse_chat("22", CrmConfig::default()).await,
                Err(Error::OpenAiError(_))
            ));
            Ok(())
        })
        .await
    }

    #[test]
    fn test_export_contacts_csv() {
        let extraction = CrmExtraction {
            sentiment: Some("neutral".into()),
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
        print_extraction(&extraction);
        assert!(csv.contains("Sample Contact"));
        assert!(csv.contains("Acme Corp"));
        assert!(csv.contains("contact@example.com"));
    }

    #[test]
    fn test_export_deals_csv() {
        let extraction = CrmExtraction {
            sentiment: Some("negative".into()),
            deals: vec![Deal {
                title: Some("Big Deal".to_string()),
                stage: Some("negotiation".to_string()),
                estimated_value: Some("$10000".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let csv = export_deals_csv(&extraction);
        print_extraction(&extraction);
        assert!(csv.contains("Big Deal"));
        assert!(csv.contains("negotiation"));
        assert!(csv.contains("$10000"));
    }
}
