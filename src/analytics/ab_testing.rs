//! A/B testing for prompt experiments.
//!
//! Minimal A/B test manager for prompt experiments.
//! Responsibilities:
//! - Persist variant assignment per session
//! - Provide prompt/temperature for the assigned variant
//! - Mark conversions for basic offline reporting

use mysql_async::{prelude::*, Pool};
use rand::RngExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{Error, Result};

/// Prompt variant configuration for A/B testing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptVariant {
    pub name: String,
    pub prompt: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_weight")]
    pub weight: f64,
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    #[serde(default)]
    pub model: Option<String>,
}

fn default_weight() -> f64 {
    1.0
}

fn default_temperature() -> f32 {
    0.7
}

impl PromptVariant {
    /// Create a new prompt variant.
    pub fn new(name: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            prompt: prompt.into(),
            description: String::new(),
            weight: 1.0,
            temperature: 0.7,
            model: None,
        }
    }

    /// Set the weight for this variant.
    pub fn with_weight(mut self, weight: f64) -> Self {
        self.weight = weight;
        self
    }

    /// Set the temperature for this variant.
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = temperature;
        self
    }

    /// Set the model for this variant.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// A/B test manager for prompt experiments.
pub struct ABTestManager {
    pool: Pool,
    bot_name: String,
    experiment_name: String,
    variants: Vec<PromptVariant>,
    phone_regex: Regex,
}

impl ABTestManager {
    /// Create a new A/B test manager.
    pub async fn new(
        pool: Pool,
        bot_name: impl Into<String>,
        experiment_name: impl Into<String>,
        variants: Vec<PromptVariant>,
    ) -> Result<Self> {
        let manager = Self::without_table(pool, bot_name, experiment_name, variants)?;
        manager.ensure_table().await?;
        Ok(manager)
    }

    /// Validate variants and build the manager without touching the database.
    fn without_table(
        pool: Pool,
        bot_name: impl Into<String>,
        experiment_name: impl Into<String>,
        variants: Vec<PromptVariant>,
    ) -> Result<Self> {
        if variants.is_empty() {
            return Err(Error::InvalidArgument(
                "At least one prompt variant is required".to_string(),
            ));
        }

        Ok(Self {
            pool,
            bot_name: bot_name.into(),
            experiment_name: experiment_name.into(),
            variants,
            phone_regex: Regex::new(r"(?:\+?\d[\d\s\-\(\)]{8,}\d)").expect("Invalid phone regex"),
        })
    }

    /// Create experiments table if it does not exist.
    async fn ensure_table(&self) -> Result<()> {
        let mut conn = self.pool.get_conn().await?;
        let ddl = include_str!("../../migrations/002_create_bot_tables.sql")
            .split_inclusive(';')
            .map(str::trim)
            .find(|stmt| stmt.starts_with("CREATE TABLE IF NOT EXISTS bot_experiments"))
            .ok_or_else(|| Error::MySqlError("missing bot_experiments migration".into()))?;
        conn.query_drop(ddl).await?;
        Ok(())
    }

    /// Choose a variant using weighted random selection.
    fn choose_variant(&self) -> &PromptVariant {
        let total_weight: f64 = self.variants.iter().map(|v| v.weight).sum();
        self.variant_at_weight(rand::rng().random_range(0.0..total_weight))
    }

    fn variant_at_weight(&self, mut pick: f64) -> &PromptVariant {
        for variant in &self.variants {
            if variant.weight == 0.0 {
                continue;
            }
            pick -= variant.weight;
            if pick <= 0.0 {
                return variant;
            }
        }

        self.variants.last().expect("variants not empty")
    }

    /// Fetch saved variant name for a session/user if present.
    async fn fetch_assigned_variant(
        &self,
        session_id: Option<i64>,
        user_id: Option<i64>,
    ) -> Result<Option<String>> {
        let mut conn = self.pool.get_conn().await?;

        let (sql, params) = self.assigned_variant_query(session_id, user_id);
        let result: Option<String> = conn.exec_first(&sql, params).await?;
        Ok(result)
    }

    /// SQL and parameters for the latest assignment matching the given session/user.
    fn assigned_variant_query(
        &self,
        session_id: Option<i64>,
        user_id: Option<i64>,
    ) -> (String, Vec<mysql_async::Value>) {
        let mut sql = String::from(
            "SELECT variant FROM bot_experiments WHERE bot_name = ? AND experiment_name = ?",
        );
        let mut params: Vec<mysql_async::Value> = vec![
            self.bot_name.clone().into(),
            self.experiment_name.clone().into(),
        ];

        if let Some(sid) = session_id {
            sql.push_str(" AND session_id = ?");
            params.push(sid.into());
        }
        if let Some(uid) = user_id {
            sql.push_str(" AND user_id = ?");
            params.push(uid.into());
        }
        sql.push_str(" ORDER BY assigned_at DESC LIMIT 1");

        (sql, params)
    }

    /// Get variant by name.
    fn variant_by_name(&self, name: &str) -> Result<&PromptVariant> {
        self.variants
            .iter()
            .find(|v| v.name == name)
            .ok_or_else(|| Error::InvalidArgument(format!("Unknown variant: {}", name)))
    }

    /// Returns an assigned variant, creating one if needed.
    pub async fn get_or_assign_variant(
        &self,
        user_id: i64,
        session_id: Option<i64>,
    ) -> Result<PromptVariant> {
        // Check existing assignment
        if let Some(existing) = self
            .fetch_assigned_variant(session_id, Some(user_id))
            .await?
        {
            return Ok(self.variant_by_name(&existing)?.clone());
        }

        // Choose and save new variant
        let chosen = self.choose_variant();
        let mut conn = self.pool.get_conn().await?;

        conn.exec_drop(
            r#"
            INSERT INTO bot_experiments
            (bot_name, experiment_name, session_id, user_id, variant)
            VALUES (?, ?, ?, ?, ?)
            "#,
            (
                &self.bot_name,
                &self.experiment_name,
                session_id,
                user_id,
                &chosen.name,
            ),
        )
        .await?;

        info!(
            variant = %chosen.name,
            user_id = user_id,
            session_id = ?session_id,
            experiment = %self.experiment_name,
            "Assigned variant"
        );

        Ok(chosen.clone())
    }

    /// Mark conversion for the given session if an assignment exists.
    pub async fn mark_conversion(
        &self,
        session_id: Option<i64>,
        reason: Option<&str>,
        conversion_value: Option<i32>,
    ) -> Result<()> {
        let session_id = match session_id {
            Some(id) => id,
            None => return Ok(()),
        };

        let mut conn = self.pool.get_conn().await?;
        conn.exec_drop(
            r#"
            UPDATE bot_experiments
            SET conversion = 1,
                conversion_reason = COALESCE(?, conversion_reason),
                conversion_value = COALESCE(?, conversion_value),
                closed_at = COALESCE(closed_at, CURRENT_TIMESTAMP)
            WHERE session_id = ? AND bot_name = ? AND experiment_name = ?
            "#,
            (
                reason,
                conversion_value,
                session_id,
                &self.bot_name,
                &self.experiment_name,
            ),
        )
        .await?;

        Ok(())
    }

    /// Detect simple conversion intents (phone/CTA) in user text.
    pub fn detect_conversion(&self, text: &str) -> Option<&'static str> {
        if text.is_empty() {
            return None;
        }

        // Check for phone number
        if self.phone_regex.is_match(text) {
            return Some("phone_shared");
        }

        // Check for purchase intent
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

        for kw in &intent_keywords {
            if normalized.contains(kw) {
                return Some("purchase_intent");
            }
        }

        // Check for checkout details
        let delivery_keywords = ["доставка", "оплата", "адрес", "курьер", "самовывоз"];
        if delivery_keywords.iter().any(|w| normalized.contains(w))
            && (normalized.contains("давай") || normalized.contains("офор"))
        {
            return Some("checkout_details");
        }

        None
    }

    /// Detect conversion and mark if found.
    pub async fn detect_and_mark_conversion(
        &self,
        session_id: Option<i64>,
        text: &str,
    ) -> Result<Option<&'static str>> {
        let reason = self.detect_conversion(text);
        if let Some(r) = reason {
            self.mark_conversion(session_id, Some(r), None).await?;
        }
        Ok(reason)
    }

    /// Close assignment for a session.
    pub async fn close_assignment(&self, session_id: Option<i64>) -> Result<()> {
        let session_id = match session_id {
            Some(id) => id,
            None => return Ok(()),
        };

        let mut conn = self.pool.get_conn().await?;
        conn.exec_drop(
            r#"
            UPDATE bot_experiments
            SET closed_at = COALESCE(closed_at, CURRENT_TIMESTAMP)
            WHERE session_id = ? AND bot_name = ? AND experiment_name = ?
            "#,
            (session_id, &self.bot_name, &self.experiment_name),
        )
        .await?;

        Ok(())
    }
}

/// Metrics for A/B test reporting.
#[derive(Debug, Clone, Serialize)]
pub struct ABTestMetrics {
    pub variant: String,
    pub sessions: u64,
    pub conversions: u64,
    pub conversion_rate: f64,
    pub conversion_value_sum: Option<i64>,
    pub avg_conversion_value: Option<f64>,
    pub reason_breakdown: std::collections::HashMap<String, u64>,
}

type VariantStatsRow = (String, u64, Option<u64>, Option<i64>, Option<u64>);
type ReasonCountRow = (String, String, u64);

/// Fetch A/B test metrics from database.
pub async fn fetch_ab_metrics(
    pool: &Pool,
    bot_name: &str,
    experiment: &str,
    days: Option<u32>,
) -> Result<Vec<ABTestMetrics>> {
    let mut conn = pool.get_conn().await?;

    let params = metrics_params(bot_name, experiment, days);
    let rows: Vec<VariantStatsRow> = conn.exec(variant_stats_sql(days), params.clone()).await?;
    let reasons: Vec<ReasonCountRow> = conn.exec(reasons_sql(days), params).await?;

    Ok(build_ab_metrics(rows, reasons))
}

/// Restricts experiment rows to the last `?` days.
const DAYS_FILTER: &str = " AND assigned_at >= DATE_SUB(NOW(), INTERVAL ? DAY)";

/// Parameters shared by the variant-stats and reasons queries.
fn metrics_params(bot_name: &str, experiment: &str, days: Option<u32>) -> Vec<mysql_async::Value> {
    let mut params: Vec<mysql_async::Value> = vec![bot_name.into(), experiment.into()];
    params.extend(days.map(mysql_async::Value::from));
    params
}

/// SQL for per-variant session/conversion stats.
fn variant_stats_sql(days: Option<u32>) -> String {
    let mut sql = String::from(
        r#"
        SELECT variant,
               COUNT(*) AS sessions,
               SUM(conversion) AS conversions,
               SUM(conversion_value) AS conversion_value_sum,
               SUM(conversion_value IS NOT NULL) AS conversions_with_value
        FROM bot_experiments
        WHERE bot_name = ? AND experiment_name = ?
        "#,
    );
    if days.is_some() {
        sql.push_str(DAYS_FILTER);
    }
    sql.push_str(" GROUP BY variant ORDER BY variant");
    sql
}

/// SQL for the conversion-reason breakdown per variant.
fn reasons_sql(days: Option<u32>) -> String {
    let mut sql = String::from(
        r#"
        SELECT variant, conversion_reason, COUNT(*) AS cnt
        FROM bot_experiments
        WHERE bot_name = ? AND experiment_name = ? AND conversion = 1 AND conversion_reason IS NOT NULL
        "#,
    );
    if days.is_some() {
        sql.push_str(DAYS_FILTER);
    }
    sql.push_str(" GROUP BY variant, conversion_reason");
    sql
}

/// Combine per-variant stats rows with their conversion-reason counts.
fn build_ab_metrics(
    rows: Vec<VariantStatsRow>,
    reasons: Vec<ReasonCountRow>,
) -> Vec<ABTestMetrics> {
    // Build reason map
    let mut reason_map: std::collections::HashMap<String, std::collections::HashMap<String, u64>> =
        std::collections::HashMap::new();
    for (variant, reason, cnt) in reasons {
        reason_map.entry(variant).or_default().insert(reason, cnt);
    }

    // Build metrics
    rows.into_iter()
        .map(|(variant, sessions, conversions, value_sum, with_value)| {
            let conversions = conversions.unwrap_or(0);
            let conversion_rate = if sessions > 0 {
                (conversions as f64 / sessions as f64) * 100.0
            } else {
                0.0
            };
            let avg_conversion_value = with_value.and_then(|wv| {
                if wv > 0 {
                    value_sum.map(|vs| vs as f64 / wv as f64)
                } else {
                    None
                }
            });

            ABTestMetrics {
                variant: variant.clone(),
                sessions,
                conversions,
                conversion_rate,
                conversion_value_sum: value_sum,
                avg_conversion_value,
                reason_breakdown: reason_map.remove(&variant).unwrap_or_default(),
            }
        })
        .collect()
}

/// Print A/B test report to stdout.
pub fn print_ab_report(
    metrics: &[ABTestMetrics],
    bot_name: &str,
    experiment: &str,
    days: Option<u32>,
) {
    print!("{}", format_ab_report(metrics, bot_name, experiment, days));
}

/// Render the A/B test report as newline-terminated text.
fn format_ab_report(
    metrics: &[ABTestMetrics],
    bot_name: &str,
    experiment: &str,
    days: Option<u32>,
) -> String {
    let header = if let Some(d) = days {
        format!(
            "🧪 A/B отчет для {} / {} (последние {} дн.)",
            bot_name, experiment, d
        )
    } else {
        format!("🧪 A/B отчет для {} / {}", bot_name, experiment)
    };
    let mut lines = vec![header.clone(), "-".repeat(header.chars().count())];

    if metrics.is_empty() {
        lines.push("Нет данных в bot_experiments по заданным фильтрам.".to_string());
        return lines.join("\n") + "\n";
    }

    lines.push(format!(
        "{:22} {:>8} {:>6} {:>7} {:>10}",
        "Variant", "Sessions", "Conv", "Rate %", "Avg value"
    ));

    for m in metrics {
        let avg_text = m
            .avg_conversion_value
            .map(|v| format!("{:.2}", v))
            .unwrap_or_else(|| "-".to_string());

        lines.push(format!(
            "{:22} {:>8} {:>6} {:>7.2} {:>10}",
            m.variant.chars().take(22).collect::<String>(),
            m.sessions,
            m.conversions,
            m.conversion_rate,
            avg_text
        ));

        if !m.reason_breakdown.is_empty() {
            let reasons: Vec<String> = m
                .reason_breakdown
                .iter()
                .map(|(r, c)| format!("{}:{}", r, c))
                .collect();
            lines.push(format!("  reasons: {}", reasons.join(", ")));
        }
    }

    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prompt_variant_builder() {
        let variant = PromptVariant::new("test", "Test prompt")
            .with_weight(2.0)
            .with_temperature(0.9)
            .with_model("gpt-4o");

        assert_eq!(variant.name, "test");
        assert_eq!(variant.weight, 2.0);
        assert_eq!(variant.temperature, 0.9);
        assert_eq!(variant.model, Some("gpt-4o".to_string()));
    }

    #[test]
    fn test_prompt_variant_defaults() {
        let variant = PromptVariant::new("control", "Default prompt");

        assert_eq!(variant.name, "control");
        assert_eq!(variant.prompt, "Default prompt");
        assert_eq!(variant.weight, 1.0);
        assert_eq!(variant.temperature, 0.7);
        assert!(variant.model.is_none());
        assert!(variant.description.is_empty());
    }

    fn manager(variants: Vec<PromptVariant>) -> ABTestManager {
        ABTestManager::without_table(
            crate::test_support::unreachable_mysql_pool(),
            "sales_bot",
            "greeting",
            variants,
        )
        .expect("manager")
    }

    fn control_manager() -> ABTestManager {
        manager(vec![PromptVariant::new("control", "Default prompt")])
    }

    fn value(v: impl Into<mysql_async::Value>) -> mysql_async::Value {
        v.into()
    }

    #[test]
    fn test_detect_conversion_phone_shared() {
        let m = control_manager();

        assert_eq!(
            m.detect_conversion("мой номер +7 (999) 123-45-67"),
            Some("phone_shared")
        );
        assert_eq!(m.detect_conversion("89991234567"), Some("phone_shared"));
    }

    #[test]
    fn test_detect_conversion_purchase_intent_ignores_case() {
        let m = control_manager();

        assert_eq!(m.detect_conversion("Беру!"), Some("purchase_intent"));
        assert_eq!(
            m.detect_conversion("ХОЧУ КУПИТЬ тариф"),
            Some("purchase_intent")
        );
        assert_eq!(
            m.detect_conversion("давайте оформим заказ"),
            Some("purchase_intent")
        );
    }

    #[test]
    fn test_detect_conversion_checkout_details_need_action_word() {
        let m = control_manager();

        assert_eq!(
            m.detect_conversion("Давай доставка курьером"),
            Some("checkout_details")
        );
        assert_eq!(
            m.detect_conversion("оформите самовывоз"),
            Some("checkout_details")
        );
        assert_eq!(m.detect_conversion("Как работает оплата?"), None);
    }

    #[test]
    fn test_detect_conversion_plain_or_empty_text() {
        let m = control_manager();

        assert_eq!(m.detect_conversion(""), None);
        assert_eq!(m.detect_conversion("привет, расскажите подробнее"), None);
    }

    #[test]
    fn test_without_table_rejects_empty_variants() {
        let result = ABTestManager::without_table(
            crate::test_support::unreachable_mysql_pool(),
            "bot",
            "exp",
            Vec::new(),
        );

        assert!(matches!(result, Err(Error::InvalidArgument(msg)) if msg.contains("At least one")));
    }

    #[tokio::test]
    async fn test_new_validates_variants_before_touching_db() {
        let pool = crate::test_support::unreachable_mysql_pool();

        let result = ABTestManager::new(pool, "bot", "exp", Vec::new()).await;

        assert!(matches!(result, Err(Error::InvalidArgument(_))));
    }

    #[tokio::test]
    async fn test_new_unreachable_db_returns_mysql_error() {
        let pool = crate::test_support::unreachable_mysql_pool();
        let variants = vec![PromptVariant::new("control", "Default prompt")];

        let result = ABTestManager::new(pool, "bot", "exp", variants).await;

        assert!(matches!(result, Err(Error::MySqlError(_))));
    }

    #[test]
    fn test_choose_variant_single_variant_always_chosen() {
        let m = control_manager();

        assert_eq!(m.choose_variant().name, "control");
    }

    #[test]
    fn test_choose_variant_never_picks_zero_weight_tail() {
        let m = manager(vec![
            PromptVariant::new("a", "A"),
            PromptVariant::new("b", "B").with_weight(0.0),
        ]);

        // The pick is drawn from [0, 1) and the first weight is 1, so "a" always wins.
        for _ in 0..100 {
            assert_eq!(m.choose_variant().name, "a");
        }
    }

    #[test]
    fn test_choose_variant_skips_zero_weight_head() {
        let m = manager(vec![
            PromptVariant::new("a", "A").with_weight(0.0),
            PromptVariant::new("b", "B"),
        ]);

        assert_eq!(m.variant_at_weight(0.0).name, "b");
        for _ in 0..100 {
            assert_eq!(m.choose_variant().name, "b");
        }
    }

    #[test]
    fn test_variant_weight_boundaries_preserve_paused_assignments() {
        let m = manager(vec![
            PromptVariant::new("control", "Hello"),
            PromptVariant::new("paused", "Hi").with_weight(0.0),
            PromptVariant::new("new", "Welcome").with_weight(2.0),
        ]);
        assert_eq!(m.variant_at_weight(0.0).name, "control");
        assert_eq!(m.variant_at_weight(1.0).name, "control");
        assert_eq!(m.variant_at_weight(1.0 + f64::EPSILON).name, "new");
        assert_eq!(m.variant_at_weight(2.5).name, "new");
        assert_eq!(m.variant_by_name("paused").unwrap().prompt, "Hi");
    }

    #[test]
    fn test_variant_by_name_known_and_unknown() {
        let m = manager(vec![
            PromptVariant::new("control", "Default prompt"),
            PromptVariant::new("bold", "Bold prompt").with_temperature(1.1),
        ]);

        let bold = m.variant_by_name("bold").expect("known variant");
        assert_eq!(bold.prompt, "Bold prompt");
        assert!(matches!(
            m.variant_by_name("missing"),
            Err(Error::InvalidArgument(msg)) if msg == "Unknown variant: missing"
        ));
    }

    #[test]
    fn test_assigned_variant_query_adds_only_given_filters() {
        let m = control_manager();

        let (sql, params) = m.assigned_variant_query(Some(5), Some(42));
        assert!(sql.contains("AND session_id = ? AND user_id = ?"));
        assert!(sql.ends_with(" ORDER BY assigned_at DESC LIMIT 1"));
        assert_eq!(
            params,
            vec![
                value("sales_bot"),
                value("greeting"),
                value(5i64),
                value(42i64)
            ]
        );

        let (sql, params) = m.assigned_variant_query(None, Some(42));
        assert!(!sql.contains("session_id"));
        assert!(sql.contains("AND user_id = ?"));
        assert_eq!(params.len(), 3);

        let (sql, params) = m.assigned_variant_query(None, None);
        assert!(!sql.contains("session_id") && !sql.contains("user_id"));
        assert_eq!(params, vec![value("sales_bot"), value("greeting")]);
    }

    #[tokio::test]
    async fn test_get_or_assign_variant_unreachable_db_returns_mysql_error() {
        let result = control_manager().get_or_assign_variant(42, Some(1)).await;

        assert!(matches!(result, Err(Error::MySqlError(_))));
    }

    #[tokio::test]
    async fn test_session_updates_without_session_skip_db() {
        // The pool is unreachable: any database access would return an error.
        let m = control_manager();

        assert!(m
            .mark_conversion(None, Some("phone_shared"), Some(100))
            .await
            .is_ok());
        assert!(m.close_assignment(None).await.is_ok());
    }

    #[tokio::test]
    async fn test_session_updates_unreachable_db_return_mysql_error() {
        let m = control_manager();

        let marked = m.mark_conversion(Some(7), Some("phone_shared"), None).await;
        let closed = m.close_assignment(Some(7)).await;

        assert!(matches!(marked, Err(Error::MySqlError(_))));
        assert!(matches!(closed, Err(Error::MySqlError(_))));
    }

    #[tokio::test]
    async fn test_detect_and_mark_conversion_without_intent_skips_db() {
        let result = control_manager()
            .detect_and_mark_conversion(Some(7), "просто вопрос")
            .await;

        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn test_detect_and_mark_conversion_without_session_returns_reason() {
        let result = control_manager()
            .detect_and_mark_conversion(None, "беру")
            .await;

        assert!(matches!(result, Ok(Some("purchase_intent"))));
    }

    #[tokio::test]
    async fn test_detect_and_mark_conversion_db_error_propagates() {
        let result = control_manager()
            .detect_and_mark_conversion(Some(7), "беру")
            .await;

        // Marking needs the database, which is unreachable here.
        assert!(matches!(result, Err(Error::MySqlError(_))));
    }

    #[tokio::test]
    async fn test_fetch_ab_metrics_unreachable_db_returns_mysql_error() {
        let pool = crate::test_support::unreachable_mysql_pool();

        let result = fetch_ab_metrics(&pool, "bot", "exp", Some(7)).await;

        assert!(matches!(result, Err(Error::MySqlError(_))));
    }

    #[test]
    fn test_metrics_params_append_days_when_given() {
        assert_eq!(
            metrics_params("bot", "exp", Some(7)),
            vec![value("bot"), value("exp"), value(7u32)]
        );
        assert_eq!(
            metrics_params("bot", "exp", None),
            vec![value("bot"), value("exp")]
        );
    }

    #[test]
    fn test_metrics_sql_filters_days_only_when_given() {
        for days in [Some(30), None] {
            let expected_params = metrics_params("bot", "exp", days).len();
            for sql in [variant_stats_sql(days), reasons_sql(days)] {
                assert_eq!(sql.contains(DAYS_FILTER), days.is_some(), "{sql}");
                assert_eq!(sql.matches('?').count(), expected_params, "{sql}");
            }
        }
        assert!(variant_stats_sql(None).ends_with(" GROUP BY variant ORDER BY variant"));
        assert!(reasons_sql(None).ends_with(" GROUP BY variant, conversion_reason"));
    }

    #[test]
    fn test_build_ab_metrics_computes_rates_values_and_reasons() {
        let rows = vec![
            ("control".to_string(), 10, Some(2), Some(300), Some(2)),
            ("empty".to_string(), 0, None, None, None),
            ("no_value".to_string(), 4, Some(1), None, Some(0)),
        ];
        let reasons = vec![
            ("control".to_string(), "phone_shared".to_string(), 1),
            ("control".to_string(), "purchase_intent".to_string(), 1),
            ("orphan".to_string(), "phone_shared".to_string(), 5),
        ];

        let metrics = build_ab_metrics(rows, reasons);

        assert_eq!(metrics.len(), 3);
        let control = &metrics[0];
        assert_eq!(control.variant, "control");
        assert_eq!(control.conversions, 2);
        assert!((control.conversion_rate - 20.0).abs() < 1e-9);
        assert_eq!(control.conversion_value_sum, Some(300));
        assert_eq!(control.avg_conversion_value, Some(150.0));
        assert_eq!(
            control.reason_breakdown,
            std::collections::HashMap::from([
                ("phone_shared".to_string(), 1),
                ("purchase_intent".to_string(), 1),
            ])
        );

        let empty = &metrics[1];
        assert_eq!((empty.sessions, empty.conversions), (0, 0));
        assert_eq!(empty.conversion_rate, 0.0);
        assert_eq!(empty.avg_conversion_value, None);
        assert!(empty.reason_breakdown.is_empty());

        let no_value = &metrics[2];
        assert!((no_value.conversion_rate - 25.0).abs() < 1e-9);
        assert_eq!(no_value.avg_conversion_value, None);
    }

    #[test]
    fn test_ab_test_metrics_creation() {
        let metrics = ABTestMetrics {
            variant: "control".to_string(),
            sessions: 100,
            conversions: 10,
            conversion_rate: 10.0,
            conversion_value_sum: Some(1500),
            avg_conversion_value: Some(150.0),
            reason_breakdown: std::collections::HashMap::new(),
        };

        assert_eq!(metrics.variant, "control");
        assert_eq!(metrics.sessions, 100);
        assert_eq!(metrics.conversions, 10);
        assert!((metrics.conversion_rate - 10.0).abs() < 0.001);
        assert_eq!(metrics.conversion_value_sum, Some(1500));
        assert_eq!(metrics.avg_conversion_value, Some(150.0));
    }

    #[test]
    fn test_ab_test_metrics_with_reason_breakdown() {
        let mut reasons = std::collections::HashMap::new();
        reasons.insert("phone_shared".to_string(), 5);
        reasons.insert("purchase_intent".to_string(), 3);

        let metrics = ABTestMetrics {
            variant: "test_a".to_string(),
            sessions: 50,
            conversions: 8,
            conversion_rate: 16.0,
            conversion_value_sum: None,
            avg_conversion_value: None,
            reason_breakdown: reasons,
        };

        assert_eq!(metrics.reason_breakdown.len(), 2);
        assert_eq!(metrics.reason_breakdown.get("phone_shared"), Some(&5));
        assert_eq!(metrics.reason_breakdown.get("purchase_intent"), Some(&3));
    }

    #[test]
    fn test_print_ab_report_empty_metrics() {
        let metrics: Vec<ABTestMetrics> = vec![];
        // Should not panic when printing empty metrics
        print_ab_report(&metrics, "test_bot", "test_experiment", Some(7));
    }

    #[test]
    fn test_format_ab_report_empty_metrics() {
        let report = format_ab_report(&[], "test_bot", "test_experiment", Some(7));

        let lines: Vec<&str> = report.lines().collect();
        assert_eq!(
            lines[0],
            "🧪 A/B отчет для test_bot / test_experiment (последние 7 дн.)"
        );
        assert_eq!(lines[1], "-".repeat(lines[0].chars().count()));
        assert_eq!(
            lines[2],
            "Нет данных в bot_experiments по заданным фильтрам."
        );
        assert_eq!(lines.len(), 3);
        assert!(report.ends_with('\n'));
    }

    #[test]
    fn test_format_ab_report_lists_variants_with_reasons() {
        let metrics = vec![
            ABTestMetrics {
                variant: "control".to_string(),
                sessions: 100,
                conversions: 10,
                conversion_rate: 10.0,
                conversion_value_sum: Some(1000),
                avg_conversion_value: Some(100.0),
                reason_breakdown: std::collections::HashMap::from([(
                    "phone_shared".to_string(),
                    3,
                )]),
            },
            ABTestMetrics {
                variant: "treatment_with_a_very_long_name".to_string(),
                sessions: 100,
                conversions: 15,
                conversion_rate: 15.0,
                conversion_value_sum: None,
                avg_conversion_value: None,
                reason_breakdown: std::collections::HashMap::new(),
            },
        ];

        let report = format_ab_report(&metrics, "test_bot", "test_experiment", None);

        let lines: Vec<&str> = report.lines().collect();
        assert_eq!(lines[0], "🧪 A/B отчет для test_bot / test_experiment");
        assert_eq!(
            lines[2].split_whitespace().collect::<Vec<_>>(),
            ["Variant", "Sessions", "Conv", "Rate", "%", "Avg", "value"]
        );
        assert_eq!(
            lines[3].split_whitespace().collect::<Vec<_>>(),
            ["control", "100", "10", "10.00", "100.00"]
        );
        assert_eq!(lines[4], "  reasons: phone_shared:3");
        // Variant names are cut to the 22-character column.
        assert_eq!(
            lines[5].split_whitespace().collect::<Vec<_>>(),
            ["treatment_with_a_very_", "100", "15", "15.00", "-"]
        );
        assert_eq!(lines.len(), 6);
    }

    #[test]
    fn test_format_ab_report_truncates_cyrillic_variant_to_22_chars() {
        // Byte 22 of this name falls inside the letter "т".
        let metrics = vec![ABTestMetrics {
            variant: "тест_вариант_длинный_оченьочень".to_string(),
            sessions: 1,
            conversions: 0,
            conversion_rate: 0.0,
            conversion_value_sum: None,
            avg_conversion_value: None,
            reason_breakdown: std::collections::HashMap::new(),
        }];

        let report = format_ab_report(&metrics, "test_bot", "test_experiment", None);

        let row = report.lines().nth(3).unwrap_or_default();
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            ["тест_вариант_длинный_о", "1", "0", "0.00", "-"]
        );
    }

    #[test]
    fn test_default_weight() {
        assert_eq!(default_weight(), 1.0);
    }

    #[test]
    fn test_default_temperature() {
        assert_eq!(default_temperature(), 0.7);
    }

    #[test]
    fn test_prompt_variant_serialize() {
        let variant = PromptVariant::new("test", "Test prompt")
            .with_weight(1.5)
            .with_model("gpt-4");

        let json = serde_json::to_string(&variant).unwrap();
        assert!(json.contains("\"name\":\"test\""));
        assert!(json.contains("\"weight\":1.5"));
    }

    #[test]
    fn test_prompt_variant_deserialize() {
        let json = r#"{
            "name": "test",
            "prompt": "Test prompt",
            "weight": 2.0,
            "temperature": 0.8
        }"#;

        let variant: PromptVariant = serde_json::from_str(json).unwrap();
        assert_eq!(variant.name, "test");
        assert_eq!(variant.prompt, "Test prompt");
        assert_eq!(variant.weight, 2.0);
        assert_eq!(variant.temperature, 0.8);
        assert!(variant.model.is_none());
    }

    #[test]
    fn test_prompt_variant_deserialize_with_defaults() {
        let json = r#"{
            "name": "minimal",
            "prompt": "Minimal prompt"
        }"#;

        let variant: PromptVariant = serde_json::from_str(json).unwrap();
        assert_eq!(variant.name, "minimal");
        assert_eq!(variant.weight, 1.0); // default
        assert_eq!(variant.temperature, 0.7); // default
    }

    #[test]
    fn test_prompt_variant_clone() {
        let variant = PromptVariant::new("original", "Original prompt").with_weight(2.0);
        let cloned = variant.clone();

        assert_eq!(variant.name, cloned.name);
        assert_eq!(variant.weight, cloned.weight);
    }

    #[test]
    fn test_ab_metrics_serialization() {
        let metrics = ABTestMetrics {
            variant: "test".to_string(),
            sessions: 100,
            conversions: 10,
            conversion_rate: 10.0,
            conversion_value_sum: Some(1000),
            avg_conversion_value: Some(100.0),
            reason_breakdown: std::collections::HashMap::new(),
        };

        let json = serde_json::to_string(&metrics).unwrap();
        assert!(json.contains("\"variant\":\"test\""));
        assert!(json.contains("\"sessions\":100"));
        assert!(json.contains("\"conversions\":10"));
    }
}
