//! Utilities for listing dialogs.
//!
//! Quick view of current dialogs with metadata and export
//! to multiple formats (table/JSON/YAML).

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::session::{get_client, SessionLock};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::list_chats::{fetch_dialogs, ChatInfo};

const DEFAULT_PARALLEL_FETCH: usize = 8;
const _: () = assert!(DEFAULT_PARALLEL_FETCH > 0);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct DialogInfo {
    pub title: String,
    pub id: i64,
    pub chat_type: String,
    pub unread: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy)]
enum OutputFormat {
    Table,
    Json,
    Yaml,
}

impl OutputFormat {
    fn parse(raw: &str) -> Result<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "table" | "pretty" => Ok(Self::Table),
            "json" => Ok(Self::Json),
            "yaml" | "yml" => Ok(Self::Yaml),
            other => Err(Error::InvalidArgument(format!(
                "Unsupported format '{}'. Use table|json|yaml",
                other
            ))),
        }
    }
}

/// Main CLI entry point.
pub async fn run(limit: usize, format: &str, output: Option<PathBuf>) -> Result<()> {
    let fmt = OutputFormat::parse(format)?;

    let _lock = SessionLock::acquire()?;
    let client = get_client().await?;

    let chats = fetch_dialogs(&client, limit, DEFAULT_PARALLEL_FETCH).await?;
    let mut dialogs: Vec<DialogInfo> = chats.into_iter().map(dialog_info).collect();
    sort_dialogs(&mut dialogs);

    output_dialogs(&dialogs, fmt, output.as_deref())
}

fn dialog_info(chat: ChatInfo) -> DialogInfo {
    DialogInfo {
        title: chat.title,
        id: chat.id,
        chat_type: chat.chat_type,
        unread: chat.unread,
        last_message: Some(chat.last_message),
    }
}

/// Print the dialogs and, when `output` is set, save them there in the same format.
fn output_dialogs(dialogs: &[DialogInfo], fmt: OutputFormat, output: Option<&Path>) -> Result<()> {
    print!("{}", console_output(dialogs, fmt)?);

    if let Some(path) = output {
        persist(path, fmt, dialogs)?;
        println!("Сохранено: {}", path.display());
    }

    Ok(())
}

fn sort_dialogs(dialogs: &mut [DialogInfo]) {
    dialogs.sort_by(|a, b| match (&a.last_message, &b.last_message) {
        (Some(a_ts), Some(b_ts)) => b_ts.cmp(a_ts),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
}

/// Console text: a table gets a dialog count header, JSON and YAML a trailing newline.
fn console_output(dialogs: &[DialogInfo], fmt: OutputFormat) -> Result<String> {
    let rendered = render(dialogs, fmt)?;
    Ok(match fmt {
        OutputFormat::Table => format!("Диалоги: {}\n\n{}", dialogs.len(), rendered),
        OutputFormat::Json | OutputFormat::Yaml => format!("{rendered}\n"),
    })
}

fn render(dialogs: &[DialogInfo], fmt: OutputFormat) -> Result<String> {
    match fmt {
        OutputFormat::Table => Ok(render_table(dialogs)),
        OutputFormat::Json => serde_json::to_string_pretty(dialogs)
            .map_err(|e| Error::SerializationError(e.to_string())),
        OutputFormat::Yaml => {
            serde_yaml::to_string(dialogs).map_err(|e| Error::SerializationError(e.to_string()))
        }
    }
}

fn persist(path: &Path, fmt: OutputFormat, dialogs: &[DialogInfo]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    fs::write(path, render(dialogs, fmt)?)?;
    Ok(())
}

fn render_table(dialogs: &[DialogInfo]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<4} {:<16} {:<9} {:<12} {}\n",
        "#", "ID", "Тип", "Непрочитано", "Последнее сообщение | Заголовок"
    ));
    out.push_str(&"-".repeat(80));
    out.push('\n');

    for (idx, dialog) in dialogs.iter().enumerate() {
        let ts = dialog
            .last_message
            .map(|d| d.format("%d.%m.%Y %H:%M").to_string())
            .unwrap_or_else(|| "-".to_string());

        out.push_str(&format!(
            "{:<4} {:<16} {:<9} {:<12} {} | {}\n",
            idx + 1,
            dialog.id,
            dialog.chat_type,
            dialog.unread,
            ts,
            dialog.title
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_format_parse_table() {
        assert!(matches!(
            OutputFormat::parse("table"),
            Ok(OutputFormat::Table)
        ));
        assert!(matches!(
            OutputFormat::parse("pretty"),
            Ok(OutputFormat::Table)
        ));
        assert!(matches!(
            OutputFormat::parse("TABLE"),
            Ok(OutputFormat::Table)
        ));
    }

    #[test]
    fn output_format_parse_json() {
        assert!(matches!(
            OutputFormat::parse("json"),
            Ok(OutputFormat::Json)
        ));
        assert!(matches!(
            OutputFormat::parse("JSON"),
            Ok(OutputFormat::Json)
        ));
    }

    #[test]
    fn output_format_parse_yaml() {
        assert!(matches!(
            OutputFormat::parse("yaml"),
            Ok(OutputFormat::Yaml)
        ));
        assert!(matches!(OutputFormat::parse("yml"), Ok(OutputFormat::Yaml)));
        assert!(matches!(
            OutputFormat::parse("YAML"),
            Ok(OutputFormat::Yaml)
        ));
    }

    #[test]
    fn output_format_parse_invalid() {
        assert!(OutputFormat::parse("xml").is_err());
        assert!(OutputFormat::parse("csv").is_err());
    }

    #[test]
    fn sort_dialogs_by_last_message() {
        let t1 = Utc::now();
        let t2 = t1 - chrono::Duration::hours(1);

        let mut dialogs = vec![
            DialogInfo {
                title: "Older".to_string(),
                id: 1,
                chat_type: "user".to_string(),
                unread: 0,
                last_message: Some(t2),
            },
            DialogInfo {
                title: "Newer".to_string(),
                id: 2,
                chat_type: "user".to_string(),
                unread: 0,
                last_message: Some(t1),
            },
            DialogInfo {
                title: "NoMessage".to_string(),
                id: 3,
                chat_type: "user".to_string(),
                unread: 0,
                last_message: None,
            },
        ];

        sort_dialogs(&mut dialogs);

        assert_eq!(dialogs[0].title, "Newer");
        assert_eq!(dialogs[1].title, "Older");
        assert_eq!(dialogs[2].title, "NoMessage");
    }

    #[test]
    fn render_table_contains_headers() {
        let dialogs = vec![DialogInfo {
            title: "Test Chat".to_string(),
            id: 123,
            chat_type: "group".to_string(),
            unread: 5,
            last_message: Some(Utc::now()),
        }];

        let table = render_table(&dialogs);
        assert!(table.contains("#"));
        assert!(table.contains("ID"));
        assert!(table.contains("Test Chat"));
        assert!(table.contains("123"));
    }

    #[test]
    fn dialog_info_serialization() {
        let dialog = DialogInfo {
            title: "Test".to_string(),
            id: 1,
            chat_type: "channel".to_string(),
            unread: 10,
            last_message: None,
        };

        let json = serde_json::to_string(&dialog).unwrap();
        assert!(json.contains("Test"));
        assert!(json.contains("channel"));
        assert!(!json.contains("last_message")); // skip_serializing_if = None
    }

    // --- group C2 tests ---

    use chrono::TimeZone;

    fn sample_dialogs() -> Vec<DialogInfo> {
        vec![
            DialogInfo {
                title: "News".to_string(),
                id: 10,
                chat_type: "channel".to_string(),
                unread: 2,
                last_message: Utc.with_ymd_and_hms(2024, 5, 1, 9, 30, 0).single(),
            },
            DialogInfo {
                title: "Quiet".to_string(),
                id: 11,
                chat_type: "user".to_string(),
                unread: 0,
                last_message: None,
            },
        ]
    }

    #[tokio::test]
    async fn test_run_rejects_unknown_format_before_touching_the_session() {
        let err = run(5, "xml", None).await.expect_err("xml is unsupported");

        assert!(matches!(err, Error::InvalidArgument(ref msg) if msg.contains("'xml'")));
    }

    #[test]
    fn test_dialog_info_from_chat_keeps_every_field() {
        let last_message = Utc.with_ymd_and_hms(2024, 5, 1, 9, 30, 0).unwrap();

        let info = dialog_info(ChatInfo {
            title: "News".to_string(),
            id: 10,
            last_message,
            unread: 2,
            chat_type: "channel".to_string(),
        });

        assert_eq!(info.title, "News");
        assert_eq!(info.id, 10);
        assert_eq!(info.chat_type, "channel");
        assert_eq!(info.unread, 2);
        assert_eq!(info.last_message, Some(last_message));
    }

    #[test]
    fn test_sort_dialogs_keeps_undated_dialogs_in_place_relative_to_each_other() {
        let mut dialogs = sample_dialogs();
        dialogs.reverse();
        dialogs.push(DialogInfo {
            title: "Silent".to_string(),
            ..sample_dialogs().remove(1)
        });

        sort_dialogs(&mut dialogs);

        let titles: Vec<&str> = dialogs.iter().map(|d| d.title.as_str()).collect();
        assert_eq!(titles, ["News", "Quiet", "Silent"]);
    }

    #[test]
    fn test_console_output_table_has_count_header_and_dash_for_missing_date() {
        let output = console_output(&sample_dialogs(), OutputFormat::Table).unwrap();

        assert!(output.starts_with("Диалоги: 2\n\n#"));
        assert!(output.contains("01.05.2024 09:30 | News\n"));
        assert!(output.ends_with("- | Quiet\n"));
    }

    #[test]
    fn test_console_output_json_and_yaml_end_with_newline() {
        let json = console_output(&sample_dialogs(), OutputFormat::Json).unwrap();
        let yaml = console_output(&sample_dialogs(), OutputFormat::Yaml).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["title"], "News");
        assert!(parsed[1].get("last_message").is_none());
        assert!(json.ends_with("}\n]\n"));
        assert!(yaml.starts_with("- title: News\n"));
        assert!(yaml.ends_with("\n\n"));
    }

    #[test]
    fn test_output_dialogs_saves_each_format_under_new_directories() {
        let dir = tempfile::tempdir().unwrap();
        let dialogs = sample_dialogs();

        for (fmt, name) in [
            (OutputFormat::Table, "table.txt"),
            (OutputFormat::Json, "dialogs.json"),
            (OutputFormat::Yaml, "dialogs.yml"),
        ] {
            let path = dir.path().join("nested").join(name);
            output_dialogs(&dialogs, fmt, Some(&path)).unwrap();

            let saved = fs::read_to_string(&path).unwrap();
            assert_eq!(saved, render(&dialogs, fmt).unwrap());
        }
    }

    #[test]
    fn test_output_dialogs_reports_unwritable_path() {
        let dir = tempfile::tempdir().unwrap();

        let err = output_dialogs(&sample_dialogs(), OutputFormat::Yaml, Some(dir.path()))
            .expect_err("a directory is not a file");

        assert!(matches!(err, Error::IoError(_)), "{err:?}");
    }
}
