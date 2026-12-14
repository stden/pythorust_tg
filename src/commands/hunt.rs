//! User hunting/recruitment - Find users matching specific criteria in chats
//!
//! Search for potential candidates based on message content, activity, interests

use crate::error::Result;
use crate::session::{get_client, SessionLock};
use chrono::{DateTime, Duration, Utc};
use grammers_client::peer::Peer;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Criteria for hunting/filtering users
#[derive(Debug, Clone, Default)]
pub struct HuntCriteria {
    /// Keywords to search in messages (any match)
    pub keywords: Vec<String>,
    /// Keywords that must ALL be present
    pub required_keywords: Vec<String>,
    /// Keywords to exclude
    pub exclude_keywords: Vec<String>,
    /// Minimum activity (messages in period)
    pub min_messages: usize,
    /// Look at messages from last N days
    pub days_back: i64,
    /// Regex patterns to match
    pub patterns: Vec<String>,
    /// Only users with bio containing keywords
    pub bio_keywords: Vec<String>,
}

/// Information about a found user
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HuntResult {
    pub user_id: i64,
    pub username: Option<String>,
    pub full_name: String,
    pub message_count: usize,
    pub matching_messages: Vec<String>,
    pub keywords_found: Vec<String>,
    pub last_active: DateTime<Utc>,
    pub score: f64,
}

/// Hunt for users in a chat matching criteria
pub async fn hunt_users(
    chat_name: &str,
    criteria: HuntCriteria,
    max_messages: usize,
) -> Result<Vec<HuntResult>> {
    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    print!("{}", criteria_summary(chat_name, &criteria));

    let chat = crate::chat::find_chat(&client, chat_name).await?;

    // Calculate time cutoff
    let cutoff = Utc::now() - Duration::days(criteria.days_back.max(1));

    // Collect user data
    let mut hunt = Hunt::new(&criteria);
    let mut iter = client.iter_messages(crate::chat::peer_ref(&chat).await?);
    let mut count = 0;

    while let Some(msg_result) = iter.next().await.transpose() {
        if count >= max_messages {
            break;
        }
        count += 1;

        if let Ok(msg) = msg_result {
            let msg_time: DateTime<Utc> = crate::chat::message_date(&msg);
            if msg_time < cutoff {
                break;
            }

            let text = msg.text().trim();
            if text.is_empty() {
                continue;
            }

            // Skip non-user senders
            let Some(sender) = user_sender(msg.sender()) else {
                continue;
            };
            hunt.record(sender, text, msg_time);
        }
    }

    let results = hunt.into_results();
    println!("✅ Found {} matching users", results.len());
    Ok(results)
}

/// Header printed before a hunt: the chat and the non-empty keyword lists.
fn criteria_summary(chat_name: &str, criteria: &HuntCriteria) -> String {
    let mut summary = format!("🎯 Hunting users in '{}' with criteria:\n", chat_name);
    if !criteria.keywords.is_empty() {
        summary.push_str(&format!("   Keywords: {:?}\n", criteria.keywords));
    }
    if !criteria.required_keywords.is_empty() {
        summary.push_str(&format!("   Required: {:?}\n", criteria.required_keywords));
    }
    if !criteria.exclude_keywords.is_empty() {
        summary.push_str(&format!("   Exclude: {:?}\n", criteria.exclude_keywords));
    }
    summary
}

/// Id, username and full name of a user sender; `None` for chats and channels.
fn user_sender(sender: Option<&Peer>) -> Option<(i64, Option<String>, String)> {
    let Some(Peer::User(user)) = sender else {
        return None;
    };
    Some((
        user.raw.id(),
        user.username().map(String::from),
        user.full_name(),
    ))
}

/// Users seen during a hunt, with the messages that matched the criteria.
struct Hunt<'a> {
    criteria: &'a HuntCriteria,
    patterns: Vec<Regex>,
    users: HashMap<i64, UserData>,
}

impl<'a> Hunt<'a> {
    fn new(criteria: &'a HuntCriteria) -> Self {
        // Invalid patterns are ignored.
        let patterns = criteria
            .patterns
            .iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect();
        Self {
            criteria,
            patterns,
            users: HashMap::new(),
        }
    }

    /// Count a non-empty message from `sender` when it passes the criteria.
    fn record(
        &mut self,
        (user_id, username, full_name): (i64, Option<String>, String),
        text: &str,
        msg_time: DateTime<Utc>,
    ) {
        let criteria = self.criteria;
        let matches = check_message_match(text, criteria, &self.patterns);
        // Without keywords or patterns every active user is collected.
        let collect_all = criteria.keywords.is_empty() && criteria.patterns.is_empty();
        if matches.is_empty() && !collect_all {
            return;
        }

        // Check exclusion keywords
        let text_lower = text.to_lowercase();
        if criteria
            .exclude_keywords
            .iter()
            .any(|k| text_lower.contains(&k.to_lowercase()))
        {
            return;
        }

        let entry = self.users.entry(user_id).or_insert_with(|| UserData {
            user_id,
            username,
            full_name,
            messages: Vec::new(),
            keywords_found: Vec::new(),
            last_active: msg_time,
        });

        if msg_time > entry.last_active {
            entry.last_active = msg_time;
        }

        // Store matching message (truncated)
        let truncated: String = text.chars().take(200).collect();
        entry.messages.push(truncated);
        entry.keywords_found.extend(matches);
    }

    /// Users active enough and mentioning every required keyword, best score first.
    fn into_results(self) -> Vec<HuntResult> {
        let criteria = self.criteria;
        let mut results: Vec<HuntResult> = self
            .users
            .into_values()
            .filter(|u| u.messages.len() >= criteria.min_messages.max(1))
            .filter(|u| {
                // Check required keywords - user must have mentioned ALL of them
                criteria.required_keywords.iter().all(|req| {
                    u.keywords_found
                        .iter()
                        .any(|k| k.to_lowercase() == req.to_lowercase())
                })
            })
            .map(|u| {
                let score = calculate_score(&u, criteria);
                HuntResult {
                    user_id: u.user_id,
                    username: u.username,
                    full_name: u.full_name,
                    message_count: u.messages.len(),
                    matching_messages: u.messages.into_iter().take(5).collect(),
                    keywords_found: u
                        .keywords_found
                        .into_iter()
                        .collect::<std::collections::HashSet<_>>()
                        .into_iter()
                        .collect(),
                    last_active: u.last_active,
                    score,
                }
            })
            .collect();

        sort_by_score(&mut results);
        results
    }
}

/// Sort by score, highest first.
fn sort_by_score(results: &mut [HuntResult]) {
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

struct UserData {
    user_id: i64,
    username: Option<String>,
    full_name: String,
    messages: Vec<String>,
    keywords_found: Vec<String>,
    last_active: DateTime<Utc>,
}

fn check_message_match(text: &str, criteria: &HuntCriteria, patterns: &[Regex]) -> Vec<String> {
    let mut matches = Vec::new();
    let text_lower = text.to_lowercase();

    // Check keywords
    for keyword in &criteria.keywords {
        if text_lower.contains(&keyword.to_lowercase()) {
            matches.push(keyword.clone());
        }
    }

    // Check required keywords
    for keyword in &criteria.required_keywords {
        if text_lower.contains(&keyword.to_lowercase()) {
            matches.push(keyword.clone());
        }
    }

    // Check regex patterns
    for pattern in patterns {
        if let Some(mat) = pattern.find(text) {
            matches.push(mat.as_str().to_string());
        }
    }

    matches
}

fn calculate_score(user: &UserData, criteria: &HuntCriteria) -> f64 {
    let mut score = 0.0;

    // More messages = higher score
    score += (user.messages.len() as f64).ln() * 10.0;

    // More keywords found = higher score
    score += user.keywords_found.len() as f64 * 5.0;

    // Recent activity bonus
    let days_since_active = (Utc::now() - user.last_active).num_days();
    if days_since_active < 1 {
        score += 20.0;
    } else if days_since_active < 7 {
        score += 10.0;
    }

    // Required keywords bonus
    let required_found = criteria
        .required_keywords
        .iter()
        .filter(|req| {
            user.keywords_found
                .iter()
                .any(|k| k.to_lowercase() == req.to_lowercase())
        })
        .count();
    score += required_found as f64 * 15.0;

    score
}

/// Print hunt results in a readable format
pub fn print_results(results: &[HuntResult], limit: usize) {
    print!("{}", format_results(results, limit));
}

/// Report text for the first `limit` results, exactly as [`print_results`] prints it.
fn format_results(results: &[HuntResult], limit: usize) -> String {
    let mut out = format!("\n🎯 Hunt Results ({} users found)\n\n", results.len());

    for (i, user) in results.iter().take(limit).enumerate() {
        let username = user
            .username
            .as_ref()
            .map(|u| format!("@{}", u))
            .unwrap_or_else(|| format!("id:{}", user.user_id));

        out.push_str(&format!(
            "{}. {} ({}) - Score: {:.1}\n",
            i + 1,
            user.full_name,
            username,
            user.score
        ));
        out.push_str(&format!(
            "   📊 Messages: {}, Keywords: {:?}\n",
            user.message_count, user.keywords_found
        ));
        out.push_str(&format!(
            "   🕐 Last active: {}\n",
            user.last_active.format("%d.%m.%Y %H:%M")
        ));

        if let Some(sample) = user.matching_messages.first() {
            out.push_str("   💬 Sample message:\n");
            out.push_str(&format!(
                "      \"{}...\"\n",
                sample.chars().take(100).collect::<String>()
            ));
        }
        out.push('\n');
    }

    out
}

/// Export results to CSV
pub fn export_csv(results: &[HuntResult]) -> String {
    let mut csv =
        String::from("user_id,username,full_name,message_count,score,last_active,keywords\n");

    for result in results {
        csv.push_str(&format!(
            "{},\"{}\",\"{}\",{},{:.1},{},\"{}\"\n",
            result.user_id,
            result.username.as_deref().unwrap_or(""),
            result.full_name.replace('"', "'"),
            result.message_count,
            result.score,
            result.last_active.format("%Y-%m-%d %H:%M"),
            result.keywords_found.join("; ")
        ));
    }

    csv
}

/// Search multiple chats for users matching criteria
pub async fn hunt_multiple_chats(
    chat_names: &[&str],
    criteria: HuntCriteria,
    max_messages_per_chat: usize,
) -> Result<Vec<HuntResult>> {
    let mut all_results: HashMap<i64, HuntResult> = HashMap::new();

    for chat_name in chat_names {
        println!("\n📡 Scanning chat: {}", chat_name);
        match hunt_users(chat_name, criteria.clone(), max_messages_per_chat).await {
            Ok(results) => merge_best(&mut all_results, results),
            Err(e) => {
                eprintln!("⚠️ Error scanning {}: {}", chat_name, e);
            }
        }
    }

    let mut results: Vec<HuntResult> = all_results.into_values().collect();
    sort_by_score(&mut results);

    Ok(results)
}

/// Keep the best-scoring result per user.
fn merge_best(best_by_user: &mut HashMap<i64, HuntResult>, results: Vec<HuntResult>) {
    for result in results {
        let entry = best_by_user.entry(result.user_id).or_insert(result.clone());
        if result.score > entry.score {
            *entry = result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{chat_peer, offline_telegram_client, tl_channel, tl_user, user_peer};
    use grammers_tl_types as tl;

    fn ann() -> (i64, Option<String>, String) {
        (1, Some("ann".to_string()), "Ann Lee".to_string())
    }

    fn bob() -> (i64, Option<String>, String) {
        (2, None, "Bob".to_string())
    }

    fn result(user_id: i64, score: f64) -> HuntResult {
        HuntResult {
            user_id,
            username: None,
            full_name: format!("User {user_id}"),
            message_count: 1,
            matching_messages: Vec::new(),
            keywords_found: Vec::new(),
            last_active: Utc::now(),
            score,
        }
    }

    fn sorted(mut words: Vec<String>) -> Vec<String> {
        words.sort();
        words
    }

    #[test]
    fn test_check_message_match_keywords() {
        let criteria = HuntCriteria {
            keywords: vec!["курьер".to_string(), "доставка".to_string()],
            ..Default::default()
        };

        let matches = check_message_match("Ищу работу курьером", &criteria, &[]);
        assert!(matches.contains(&"курьер".to_string()));

        let matches = check_message_match("Привет мир", &criteria, &[]);
        assert!(matches.is_empty());
    }

    #[test]
    fn test_check_message_match_patterns() {
        let criteria = HuntCriteria::default();
        let patterns = vec![Regex::new(r"\d{3,}[₽$€]").unwrap()];

        let matches = check_message_match("Зарплата 50000₽", &criteria, &patterns);
        assert!(!matches.is_empty());
    }

    #[test]
    fn test_export_csv() {
        let results = vec![HuntResult {
            user_id: 123,
            username: Some("testuser".to_string()),
            full_name: "Test User".to_string(),
            message_count: 10,
            matching_messages: vec!["Hello".to_string()],
            keywords_found: vec!["keyword".to_string()],
            last_active: Utc::now(),
            score: 50.0,
        }];

        let csv = export_csv(&results);
        assert!(csv.contains("testuser"));
        assert!(csv.contains("Test User"));
    }

    #[test]
    fn test_criteria_summary_lists_only_non_empty_lists() {
        let criteria = HuntCriteria {
            keywords: vec!["rust".to_string()],
            exclude_keywords: vec!["spam".to_string()],
            ..Default::default()
        };

        assert_eq!(
            criteria_summary("devs", &criteria),
            "🎯 Hunting users in 'devs' with criteria:\n   Keywords: [\"rust\"]\n   Exclude: [\"spam\"]\n"
        );
        let required = HuntCriteria {
            required_keywords: vec!["go".to_string()],
            ..Default::default()
        };
        assert!(criteria_summary("devs", &required).ends_with("   Required: [\"go\"]\n"));
    }

    #[test]
    fn test_user_sender_accepts_only_users() {
        let client = offline_telegram_client();
        let user = user_peer(
            &client,
            tl::types::User {
                first_name: Some("Ann".to_string()),
                username: Some("ann".to_string()),
                ..tl_user(5)
            },
        );
        let channel = chat_peer(&client, tl_channel(6, "News"));

        assert_eq!(
            user_sender(Some(&user)),
            Some((5, Some("ann".to_string()), "Ann".to_string()))
        );
        assert_eq!(user_sender(Some(&channel)), None);
        assert_eq!(user_sender(None), None);
    }

    #[test]
    fn test_hunt_without_keywords_collects_every_active_user() {
        let criteria = HuntCriteria::default();
        let mut hunt = Hunt::new(&criteria);
        let earlier = Utc::now() - Duration::days(3);
        let later = Utc::now() - Duration::hours(1);

        hunt.record(ann(), "first", earlier);
        hunt.record(ann(), "second", later);
        hunt.record(ann(), "third", earlier);
        hunt.record(bob(), "hello", later);

        let results = hunt.into_results();
        assert_eq!(results.len(), 2);
        let ann = results.iter().find(|r| r.user_id == 1).expect("ann");
        assert_eq!(ann.message_count, 3);
        assert_eq!(ann.username.as_deref(), Some("ann"));
        assert_eq!(ann.full_name, "Ann Lee");
        assert_eq!(ann.last_active, later);
        assert_eq!(ann.matching_messages, vec!["first", "second", "third"]);
        assert!(results[0].score >= results[1].score);
    }

    #[test]
    fn test_hunt_with_keywords_skips_non_matching_and_excluded_messages() {
        let criteria = HuntCriteria {
            keywords: vec!["Rust".to_string()],
            exclude_keywords: vec!["SPAM".to_string()],
            ..Default::default()
        };
        let mut hunt = Hunt::new(&criteria);
        let now = Utc::now();

        hunt.record(ann(), "I love rust", now);
        hunt.record(ann(), "nothing relevant", now);
        hunt.record(bob(), "rust spam offer", now);

        let results = hunt.into_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].user_id, 1);
        assert_eq!(results[0].matching_messages, vec!["I love rust"]);
        assert_eq!(results[0].keywords_found, vec!["Rust"]);
    }

    #[test]
    fn test_hunt_keeps_first_five_messages_truncated_to_200_chars() {
        let criteria = HuntCriteria::default();
        let mut hunt = Hunt::new(&criteria);
        let long = "я".repeat(250);
        for _ in 0..7 {
            hunt.record(ann(), &long, Utc::now());
        }

        let results = hunt.into_results();

        assert_eq!(results[0].message_count, 7);
        assert_eq!(results[0].matching_messages.len(), 5);
        assert_eq!(results[0].matching_messages[0], "я".repeat(200));
    }

    #[test]
    fn test_hunt_requires_min_messages_and_all_required_keywords() {
        let criteria = HuntCriteria {
            required_keywords: vec!["rust".to_string(), "remote".to_string()],
            min_messages: 2,
            ..Default::default()
        };
        let mut hunt = Hunt::new(&criteria);
        let now = Utc::now();

        hunt.record(ann(), "Rust job", now);
        hunt.record(ann(), "Remote please", now);
        hunt.record(bob(), "rust and remote", now);

        let results = hunt.into_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].user_id, 1);
        assert_eq!(
            sorted(results[0].keywords_found.clone()),
            vec!["remote", "rust"]
        );
    }

    #[test]
    fn test_hunt_ignores_invalid_patterns() {
        let criteria = HuntCriteria {
            patterns: vec!["(".to_string(), r"\d{3}".to_string()],
            ..Default::default()
        };
        let mut hunt = Hunt::new(&criteria);

        hunt.record(ann(), "call 555", Utc::now());
        hunt.record(bob(), "no digits", Utc::now());

        assert_eq!(hunt.patterns.len(), 1);
        let results = hunt.into_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].keywords_found, vec!["555"]);
    }

    #[test]
    fn test_calculate_score_rewards_activity_keywords_and_recency() {
        let criteria = HuntCriteria {
            required_keywords: vec!["rust".to_string()],
            ..Default::default()
        };
        let user = |days_ago: i64, keywords: &[&str]| UserData {
            user_id: 1,
            username: None,
            full_name: String::new(),
            messages: vec![String::new(); 2],
            keywords_found: keywords.iter().map(|k| k.to_string()).collect(),
            last_active: Utc::now() - Duration::days(days_ago),
        };
        let base = 2f64.ln() * 10.0;

        assert!((calculate_score(&user(0, &[]), &criteria) - (base + 20.0)).abs() < 1e-9);
        assert!((calculate_score(&user(3, &[]), &criteria) - (base + 10.0)).abs() < 1e-9);
        assert!((calculate_score(&user(30, &[]), &criteria) - base).abs() < 1e-9);
        assert!(
            (calculate_score(&user(30, &["Rust"]), &criteria) - (base + 5.0 + 15.0)).abs() < 1e-9
        );
    }

    #[test]
    fn test_format_results_renders_limited_entries() {
        let last_active = DateTime::parse_from_rfc3339("2024-03-05T10:30:00Z")
            .expect("valid date")
            .with_timezone(&Utc);
        let results = vec![
            HuntResult {
                username: Some("ann".to_string()),
                full_name: "Ann".to_string(),
                message_count: 3,
                matching_messages: vec!["x".repeat(150)],
                keywords_found: vec!["rust".to_string()],
                last_active,
                ..result(1, 42.04)
            },
            HuntResult {
                last_active,
                ..result(2, 10.0)
            },
            result(3, 1.0),
        ];

        let report = format_results(&results, 2);

        let expected = format!(
            "\n🎯 Hunt Results (3 users found)\n\n\
             1. Ann (@ann) - Score: 42.0\n\
             \x20  📊 Messages: 3, Keywords: [\"rust\"]\n\
             \x20  🕐 Last active: 05.03.2024 10:30\n\
             \x20  💬 Sample message:\n\
             \x20     \"{}...\"\n\
             \n\
             2. User 2 (id:2) - Score: 10.0\n\
             \x20  📊 Messages: 1, Keywords: []\n\
             \x20  🕐 Last active: 05.03.2024 10:30\n\
             \n",
            "x".repeat(100)
        );
        assert_eq!(report, expected);
        print_results(&[], 0);
    }

    #[test]
    fn test_merge_best_keeps_highest_score_per_user() {
        let mut best = HashMap::new();

        merge_best(&mut best, vec![result(1, 5.0), result(2, 7.0)]);
        merge_best(&mut best, vec![result(1, 9.0), result(2, 3.0)]);

        assert_eq!(best[&1].score, 9.0);
        assert_eq!(best[&2].score, 7.0);
    }

    #[test]
    fn test_sort_by_score_orders_descending() {
        let mut results = vec![result(1, 1.0), result(2, 3.0), result(3, 2.0)];

        sort_by_score(&mut results);

        let ids: Vec<i64> = results.iter().map(|r| r.user_id).collect();
        assert_eq!(ids, vec![2, 3, 1]);
    }

    #[tokio::test]
    async fn test_hunt_multiple_chats_without_chats_returns_nothing() {
        let results = hunt_multiple_chats(&[], HuntCriteria::default(), 10)
            .await
            .expect("no chats to scan");

        assert!(results.is_empty());
    }
}
