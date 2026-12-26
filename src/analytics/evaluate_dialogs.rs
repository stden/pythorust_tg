//! Dialog evaluation using AI.
//!
//! Evaluates bot dialogues using OpenAI (acting as ChatGPT 5.1 QA).

use mysql_async::{prelude::*, Pool};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::integrations::openai::ChatMessage;
use crate::integrations::OpenAIClient;
use crate::{Error, Result};

const EVALUATION_PROMPT: &str = r#"Ты — ChatGPT 5.1, передовой ИИ для контроля качества работы операторов и ботов.
Твоя задача — проанализировать диалог между Кредитным Экспертом (бот) и Клиентом.

КРИТЕРИИ ОЦЕНКИ (по 10-балльной шкале):
1. Эмпатия (насколько бот был вежлив и поддерживал клиента).
2. Следование скрипту (выявление долга, просрочек, кредиторов).
3. Работа с возражениями (успокоил ли клиента, объяснил ли законность).
4. Закрытие (попытался ли взять номер телефона или записать на консультацию).

ФОРМАТ ОТВЕТА:
Общая оценка: X/10
Плюсы: ...
Минусы: ...
Рекомендации: ..."#;

/// Message direction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MessageDirection {
    Incoming,
    Outgoing,
}

impl From<&str> for MessageDirection {
    fn from(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "outgoing" => MessageDirection::Outgoing,
            _ => MessageDirection::Incoming,
        }
    }
}

/// Dialog message for evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogMessage {
    pub direction: MessageDirection,
    pub message_text: String,
}

/// Evaluation result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationResult {
    pub session_id: i64,
    pub message_count: usize,
    pub evaluation: String,
}

/// Dialog evaluator using OpenAI.
pub struct DialogEvaluator {
    pool: Pool,
    ai_client: OpenAIClient,
    model: String,
}

impl DialogEvaluator {
    /// Create new dialog evaluator.
    pub fn new(pool: Pool) -> Result<Self> {
        Ok(Self::with_client(pool, OpenAIClient::from_env()?))
    }

    /// Create evaluator around an existing OpenAI client, using the default model.
    fn with_client(pool: Pool, ai_client: OpenAIClient) -> Self {
        Self {
            pool,
            ai_client,
            model: "gpt-4o".to_string(),
        }
    }

    /// Create evaluator with custom model.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Fetch conversation history for a user.
    pub async fn get_conversation_history(
        &self,
        user_id: i64,
        limit: u32,
    ) -> Result<Vec<DialogMessage>> {
        let mut conn = self.pool.get_conn().await?;

        let rows: Vec<(String, String)> = conn
            .exec(
                r#"
                SELECT direction, message_text
                FROM bot_messages
                WHERE user_id = ? AND message_text IS NOT NULL
                ORDER BY created_at ASC
                LIMIT ?
                "#,
                (user_id, limit),
            )
            .await?;

        Ok(Self::dialog_messages(rows))
    }

    /// Convert `(direction, message_text)` rows into dialog messages.
    fn dialog_messages(rows: Vec<(String, String)>) -> Vec<DialogMessage> {
        rows.into_iter()
            .map(|(direction, message_text)| DialogMessage {
                direction: MessageDirection::from(direction.as_str()),
                message_text,
            })
            .collect()
    }

    /// Build transcript from messages.
    fn build_transcript(messages: &[DialogMessage]) -> String {
        messages
            .iter()
            .map(|msg| {
                let role = match msg.direction {
                    MessageDirection::Outgoing => "Бот",
                    MessageDirection::Incoming => "Клиент",
                };
                format!("{}: {}", role, msg.message_text)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Chat messages asking the model to grade the dialog transcript.
    fn evaluation_request(messages: &[DialogMessage]) -> Vec<ChatMessage> {
        vec![
            ChatMessage {
                role: "system".to_string(),
                content: Some(EVALUATION_PROMPT.to_string()),
            },
            ChatMessage {
                role: "user".to_string(),
                content: Some(format!(
                    "Вот диалог для анализа:\n\n{}",
                    Self::build_transcript(messages)
                )),
            },
        ]
    }

    /// Evaluate a single session.
    pub async fn evaluate_session(
        &self,
        session_id: i64,
        messages: &[DialogMessage],
    ) -> Result<EvaluationResult> {
        if messages.is_empty() {
            warn!(session_id = session_id, "Session has no messages");
            return Err(Error::InvalidArgument(format!(
                "Session {} has no messages",
                session_id
            )));
        }

        info!(
            session_id = session_id,
            message_count = messages.len(),
            "Evaluating session"
        );

        let evaluation = self
            .ai_client
            .chat_completion(Self::evaluation_request(messages), &self.model, 0.3, 2000)
            .await?;

        Ok(EvaluationResult {
            session_id,
            message_count: messages.len(),
            evaluation,
        })
    }

    /// Evaluate recent sessions.
    pub async fn evaluate_recent_sessions(&self, limit: u32) -> Result<Vec<EvaluationResult>> {
        let mut conn = self.pool.get_conn().await?;

        // Fetch recent users with activity
        let users: Vec<i64> = conn
            .query(format!(
                r#"
                    SELECT user_id
                    FROM bot_messages
                    GROUP BY user_id
                    ORDER BY MAX(created_at) DESC
                    LIMIT {}
                    "#,
                limit
            ))
            .await?;

        let mut results = Vec::new();

        for user_id in users {
            let history = self.get_conversation_history(user_id, 50).await?;

            if history.is_empty() {
                continue;
            }

            match self.evaluate_session(user_id, &history).await {
                Ok(result) => {
                    println!("\n--- ОТЧЕТ ПО СЕССИИ {} ---\n", result.session_id);
                    println!("{}", result.evaluation);
                    println!("\n-----------------------------------\n");
                    results.push(result);
                }
                Err(e) => {
                    warn!(user_id = user_id, error = %e, "Failed to evaluate session");
                }
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_transcript() {
        let messages = vec![
            DialogMessage {
                direction: MessageDirection::Outgoing,
                message_text: "Привет!".to_string(),
            },
            DialogMessage {
                direction: MessageDirection::Incoming,
                message_text: "Здравствуйте".to_string(),
            },
        ];

        let transcript = DialogEvaluator::build_transcript(&messages);
        assert!(transcript.contains("Бот: Привет!"));
        assert!(transcript.contains("Клиент: Здравствуйте"));
    }

    #[test]
    fn test_message_direction_from_outgoing() {
        let dir = MessageDirection::from("outgoing");
        assert!(matches!(dir, MessageDirection::Outgoing));
    }

    #[test]
    fn test_message_direction_from_outgoing_uppercase() {
        let dir = MessageDirection::from("OUTGOING");
        assert!(matches!(dir, MessageDirection::Outgoing));
    }

    #[test]
    fn test_message_direction_from_incoming() {
        let dir = MessageDirection::from("incoming");
        assert!(matches!(dir, MessageDirection::Incoming));
    }

    #[test]
    fn test_message_direction_from_unknown() {
        let dir = MessageDirection::from("unknown");
        assert!(matches!(dir, MessageDirection::Incoming)); // defaults to Incoming
    }

    #[test]
    fn test_message_direction_from_empty() {
        let dir = MessageDirection::from("");
        assert!(matches!(dir, MessageDirection::Incoming));
    }

    #[test]
    fn test_dialog_message_creation() {
        let msg = DialogMessage {
            direction: MessageDirection::Outgoing,
            message_text: "Test message".to_string(),
        };

        assert_eq!(msg.message_text, "Test message");
        assert!(matches!(msg.direction, MessageDirection::Outgoing));
    }

    #[test]
    fn test_dialog_message_clone() {
        let msg = DialogMessage {
            direction: MessageDirection::Incoming,
            message_text: "Original".to_string(),
        };

        let cloned = msg.clone();
        assert_eq!(cloned.message_text, "Original");
    }

    #[test]
    fn test_evaluation_result_creation() {
        let result = EvaluationResult {
            session_id: 12345,
            message_count: 10,
            evaluation: "Good performance".to_string(),
        };

        assert_eq!(result.session_id, 12345);
        assert_eq!(result.message_count, 10);
        assert_eq!(result.evaluation, "Good performance");
    }

    #[test]
    fn test_evaluation_result_clone() {
        let result = EvaluationResult {
            session_id: 100,
            message_count: 5,
            evaluation: "Test".to_string(),
        };

        let cloned = result.clone();
        assert_eq!(result.session_id, cloned.session_id);
        assert_eq!(result.evaluation, cloned.evaluation);
    }

    #[test]
    fn test_build_transcript_empty() {
        let messages: Vec<DialogMessage> = vec![];
        let transcript = DialogEvaluator::build_transcript(&messages);
        assert!(transcript.is_empty());
    }

    #[test]
    fn test_build_transcript_single_message() {
        let messages = vec![DialogMessage {
            direction: MessageDirection::Incoming,
            message_text: "Hello".to_string(),
        }];

        let transcript = DialogEvaluator::build_transcript(&messages);
        assert_eq!(transcript, "Клиент: Hello");
    }

    #[test]
    fn test_dialog_message_serialize() {
        let msg = DialogMessage {
            direction: MessageDirection::Outgoing,
            message_text: "Test".to_string(),
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"message_text\":\"Test\""));
    }

    #[test]
    fn test_dialog_message_deserialize() {
        let json = r#"{"direction":"Outgoing","message_text":"Hello"}"#;
        let msg: DialogMessage = serde_json::from_str(json).unwrap();

        assert_eq!(msg.message_text, "Hello");
        assert!(matches!(msg.direction, MessageDirection::Outgoing));
    }

    #[test]
    fn test_evaluation_result_serialize() {
        let result = EvaluationResult {
            session_id: 42,
            message_count: 3,
            evaluation: "Good".to_string(),
        };

        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"session_id\":42"));
        assert!(json.contains("\"message_count\":3"));
    }

    #[test]
    fn test_evaluation_result_deserialize() {
        let json = r#"{"session_id":100,"message_count":5,"evaluation":"Excellent"}"#;
        let result: EvaluationResult = serde_json::from_str(json).unwrap();

        assert_eq!(result.session_id, 100);
        assert_eq!(result.message_count, 5);
        assert_eq!(result.evaluation, "Excellent");
    }

    #[test]
    fn test_message_direction_serialize_incoming() {
        let dir = MessageDirection::Incoming;
        let json = serde_json::to_string(&dir).unwrap();
        assert_eq!(json, "\"Incoming\"");
    }

    #[test]
    fn test_message_direction_serialize_outgoing() {
        let dir = MessageDirection::Outgoing;
        let json = serde_json::to_string(&dir).unwrap();
        assert_eq!(json, "\"Outgoing\"");
    }

    #[test]
    fn test_build_transcript_multiline_message() {
        let messages = vec![DialogMessage {
            direction: MessageDirection::Outgoing,
            message_text: "Line 1\nLine 2".to_string(),
        }];

        let transcript = DialogEvaluator::build_transcript(&messages);
        assert!(transcript.contains("Line 1\nLine 2"));
    }

    fn evaluator() -> DialogEvaluator {
        DialogEvaluator::with_client(
            crate::test_support::unreachable_mysql_pool(),
            OpenAIClient::new("test-key").expect("client"),
        )
    }

    #[test]
    fn test_with_client_uses_default_model_until_overridden() {
        let evaluator = evaluator();
        assert_eq!(evaluator.model, "gpt-4o");

        let evaluator = evaluator.with_model("gpt-4o-mini");
        assert_eq!(evaluator.model, "gpt-4o-mini");
    }

    #[test]
    fn test_dialog_messages_maps_direction_and_keeps_order() {
        let rows = vec![
            ("outgoing".to_string(), "Здравствуйте!".to_string()),
            ("incoming".to_string(), "Помогите с долгом".to_string()),
        ];

        let messages = DialogEvaluator::dialog_messages(rows);

        assert_eq!(messages.len(), 2);
        assert!(matches!(messages[0].direction, MessageDirection::Outgoing));
        assert_eq!(messages[0].message_text, "Здравствуйте!");
        assert!(matches!(messages[1].direction, MessageDirection::Incoming));
        assert_eq!(messages[1].message_text, "Помогите с долгом");
    }

    #[test]
    fn test_evaluation_request_sends_prompt_then_transcript() {
        let messages = vec![
            DialogMessage {
                direction: MessageDirection::Outgoing,
                message_text: "Чем помочь?".to_string(),
            },
            DialogMessage {
                direction: MessageDirection::Incoming,
                message_text: "Нужна консультация".to_string(),
            },
        ];

        let request = DialogEvaluator::evaluation_request(&messages);

        assert_eq!(request.len(), 2);
        assert_eq!(request[0].role, "system");
        assert_eq!(request[0].content.as_deref(), Some(EVALUATION_PROMPT));
        assert_eq!(request[1].role, "user");
        assert_eq!(
            request[1].content.as_deref(),
            Some("Вот диалог для анализа:\n\nБот: Чем помочь?\nКлиент: Нужна консультация")
        );
    }

    #[tokio::test]
    async fn test_evaluate_session_without_messages_is_rejected() {
        let result = evaluator().evaluate_session(17, &[]).await;

        assert!(matches!(
            result,
            Err(Error::InvalidArgument(msg)) if msg == "Session 17 has no messages"
        ));
    }

    #[tokio::test]
    async fn test_get_conversation_history_unreachable_db_returns_mysql_error() {
        let result = evaluator().get_conversation_history(42, 50).await;

        assert!(matches!(result, Err(Error::MySqlError(_))));
    }

    #[tokio::test]
    async fn test_evaluate_recent_sessions_unreachable_db_returns_mysql_error() {
        let result = evaluator().evaluate_recent_sessions(5).await;

        assert!(matches!(result, Err(Error::MySqlError(_))));
    }

    #[test]
    fn test_dialog_evaluator_new_uses_openai_api_key_from_env() -> Result<()> {
        if crate::test_support::isolated(&[("OPENAI_API_KEY", Some("env-eval-key"))]) {
            let evaluator = DialogEvaluator::new(crate::test_support::unreachable_mysql_pool())?;
            assert_eq!(evaluator.model, "gpt-4o");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_evaluate_session_succeeds_with_mock_openai_and_logs() -> Result<()> {
        let _logs = crate::test_support::LogCapture::start();
        let server = httpmock::MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "choices": [{ "message": { "role": "assistant", "content": "Общая оценка: 9/10" } }]
            }));
        });

        let client = OpenAIClient::new("test-key")?.with_base_url(server.base_url());
        let evaluator =
            DialogEvaluator::with_client(crate::test_support::unreachable_mysql_pool(), client);
        assert!(evaluator.evaluate_session(1, &[]).await.is_err());

        let result = evaluator
            .evaluate_session(
                7,
                &[DialogMessage {
                    direction: MessageDirection::Incoming,
                    message_text: "Здравствуйте".to_string(),
                }],
            )
            .await?;

        assert_eq!(result.session_id, 7);
        assert_eq!(result.message_count, 1);
        assert_eq!(result.evaluation, "Общая оценка: 9/10");
        mock.assert_calls(1);
        Ok(())
    }
}
