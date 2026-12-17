//! Export utilities for saving chat messages to files

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use chrono::{DateTime, Utc};
use grammers_client::message::Message;
use grammers_client::peer::Peer;

use crate::config::{Config, KNOWN_SENDERS, MEDIA_REACTION_THRESHOLD, MEDIA_REACTION_THRESHOLD_TG};
use crate::error::Result;

/// Start each export with a private copy so new senders are scoped to one chat.
pub(crate) fn sender_cache(known: &HashMap<i64, &str>) -> HashMap<i64, String> {
    known
        .iter()
        .map(|(&id, &name)| (id, name.to_owned()))
        .collect()
}

/// The read command skips low-engagement media. The tg command marks it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportMode {
    Read,
    Tg,
}

/// Export context for writing messages to a file
pub struct ExportWriter {
    writer: BufWriter<File>,
    sender_cache: HashMap<i64, String>,
}

impl ExportWriter {
    /// Create a new export writer
    pub fn new(chat_name: &str) -> Result<Self> {
        let filename = format!("{}.md", chat_name);
        let file = File::create(&filename)?;
        let writer = BufWriter::new(file);

        Ok(Self {
            writer,
            sender_cache: sender_cache(&KNOWN_SENDERS),
        })
    }

    /// Write the header for the export file
    pub fn write_header(&mut self, prompt: &str) -> Result<()> {
        writeln!(self.writer, "{}", prompt)?;
        Ok(())
    }

    /// Get or resolve sender name
    pub fn get_sender_name(&mut self, sender_id: i64, message: &Message) -> String {
        if let Some(name) = self.sender_cache.get(&sender_id) {
            return name.clone();
        }

        // Try to get sender from message
        let name = if let Some(sender) = message.sender() {
            match sender {
                Peer::User(user) => {
                    let name = user.full_name();
                    if name.is_empty() {
                        user.username()
                            .map(|u| format!("@{}", u))
                            .unwrap_or_else(|| "Неизвестный".to_string())
                    } else {
                        name
                    }
                }
                Peer::Group(g) => g.title().unwrap_or("Group").to_string(),
                Peer::Channel(c) => c.title().to_string(),
            }
        } else {
            "Неизвестный отправитель".to_string()
        };

        self.sender_cache.insert(sender_id, name.clone());
        name
    }

    /// Write a single message to the file
    pub fn write_message(
        &mut self,
        sender_name: &str,
        text: &str,
        emojis: &str,
        timestamp: Option<DateTime<Utc>>,
        media_path: Option<&str>,
    ) -> Result<()> {
        let line = if let Some(ts) = timestamp {
            let ts_str = ts.format("%d.%m.%Y %H:%M:%S").to_string();
            if let Some(path) = media_path {
                format!("{} {}: {} {} {}", ts_str, sender_name, text, emojis, path)
            } else {
                format!("{}: {} {}", sender_name, text, emojis)
            }
        } else if let Some(path) = media_path {
            format!("{}: {} {} {}", sender_name, text, emojis, path)
        } else {
            format!("{}: {} {}", sender_name, text, emojis)
        };

        writeln!(self.writer, "{}", line.trim())?;
        Ok(())
    }

    /// Render a media reference. The caller handles any attachment download.
    pub(crate) fn write_media(
        &mut self,
        chat_name: &str,
        sender: &str,
        message: &Message,
        reactions: i32,
        emojis: &str,
        mode: ExportMode,
    ) -> Result<()> {
        let timestamp = message.date();
        let text = message.text();
        match mode {
            ExportMode::Read
                if reactions < MEDIA_REACTION_THRESHOLD || Config::is_github_actions() =>
            {
                return Ok(())
            }
            ExportMode::Tg if reactions < MEDIA_REACTION_THRESHOLD_TG => {
                return self.write_message(sender, text, emojis, Some(timestamp), Some("[Media]"));
            }
            _ => {}
        }
        create_media_dir(chat_name)?;
        let file_path = format!("{}/media_{}.bin", chat_name, message.id());
        if mode == ExportMode::Tg {
            let time = timestamp.format("%d.%m.%Y %H:%M:%S");
            println!("{time} {sender}: {text} {emojis} --->");
            println!("{time} {sender}: {text} {emojis} {file_path}");
        }
        self.write_message(sender, text, emojis, Some(timestamp), Some(&file_path))
    }

    /// Flush and close the writer
    pub fn finish(mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}

/// Create media directory for a chat
pub fn create_media_dir(chat_name: &str) -> Result<()> {
    fs::create_dir_all(chat_name)?;
    Ok(())
}

/// Check if media directory exists
pub fn media_dir_exists(chat_name: &str) -> bool {
    Path::new(chat_name).is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::isolated;
    use chrono::{TimeZone, Utc};

    #[test]
    fn test_sender_cache_is_private_to_the_export() {
        let names = HashMap::from([(11, "Ada")]);
        let mut first = sender_cache(&names);
        first.insert(22, "Team".into());
        let next = sender_cache(&names);
        assert_eq!(next[&11], "Ada");
        assert!(!next.contains_key(&22));
    }

    #[tokio::test]
    async fn test_media_thresholds_are_inclusive() -> anyhow::Result<()> {
        if !isolated(&[("GITHUB_ACTIONS", None)]) {
            return Ok(());
        }
        let data = crate::history::fixture::sample().await;
        let media = &data.messages[4];
        for (chat, mode, limit) in [
            ("read", ExportMode::Read, MEDIA_REACTION_THRESHOLD),
            ("tg", ExportMode::Tg, MEDIA_REACTION_THRESHOLD_TG),
        ] {
            let mut writer = ExportWriter::new(chat)?;
            writer.write_media(chat, "Ada", media, limit - 1, "", mode)?;
            assert!(!media_dir_exists(chat));
            writer.write_media(chat, "Ada", media, limit, "🔥", mode)?;
            writer.finish()?;
            assert!(media_dir_exists(chat));
            let output = fs::read_to_string(format!("{chat}.md"))?;
            assert!(output.ends_with(&format!("🔥 {chat}/media_2.bin\n")));
            assert_eq!(output.contains("[Media]"), mode == ExportMode::Tg);
        }
        Ok(())
    }

    #[test]
    fn writes_header_and_messages() -> crate::error::Result<()> {
        if !isolated(&[]) {
            return Ok(());
        }

        let mut writer = ExportWriter::new("chat_test")?;
        writer.write_header("Prompt line")?;

        let timestamp = Utc
            .with_ymd_and_hms(2024, 11, 22, 10, 30, 5)
            .single()
            .expect("timestamp");
        writer.write_message(
            "EntityA",
            "Hello",
            "🔥",
            Some(timestamp),
            Some("media/photo.jpg"),
        )?;
        writer.write_message("EntityB", "No media", "", None, None)?;
        writer.finish()?;

        let contents = std::fs::read_to_string("chat_test.md")?;
        assert!(contents.starts_with("Prompt line\n"));
        assert!(contents.contains("22.11.2024 10:30:05 EntityA: Hello 🔥 media/photo.jpg"));
        assert!(contents.contains("EntityB: No media"));

        Ok(())
    }

    #[test]
    fn media_dir_helpers_create_directories() -> crate::error::Result<()> {
        if !isolated(&[]) {
            return Ok(());
        }

        assert!(!media_dir_exists("media_chat"));
        create_media_dir("media_chat")?;
        assert!(media_dir_exists("media_chat"));

        Ok(())
    }

    #[test]
    fn write_message_with_media_without_timestamp() -> crate::error::Result<()> {
        if !isolated(&[]) {
            return Ok(());
        }

        let mut writer = ExportWriter::new("media_only")?;
        writer.write_header("Header")?;
        writer.write_message("User", "Attachment", "😀", None, Some("media/clip.mp4"))?;
        writer.finish()?;

        let output = std::fs::read_to_string("media_only.md")?;
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines[0], "Header");
        assert_eq!(lines[1], "User: Attachment 😀 media/clip.mp4");

        Ok(())
    }

    #[test]
    fn write_message_with_timestamp_without_media() -> crate::error::Result<()> {
        if !isolated(&[]) {
            return Ok(());
        }

        let mut writer = ExportWriter::new("timestamp_only")?;
        writer.write_header("Header")?;

        let ts = Utc
            .with_ymd_and_hms(2024, 12, 1, 8, 15, 0)
            .single()
            .expect("timestamp");
        writer.write_message("User", "Ping", "", Some(ts), None)?;
        writer.finish()?;

        let output = std::fs::read_to_string("timestamp_only.md")?;
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines[0], "Header");
        assert_eq!(lines[1], "User: Ping");

        Ok(())
    }

    #[test]
    fn create_media_dir_builds_nested_paths() -> crate::error::Result<()> {
        if !isolated(&[]) {
            return Ok(());
        }

        assert!(!media_dir_exists("nested/dir"));
        create_media_dir("nested/dir")?;
        assert!(media_dir_exists("nested/dir"));
        assert!(media_dir_exists("nested"));

        Ok(())
    }

    #[test]
    fn write_message_trims_excess_whitespace() -> crate::error::Result<()> {
        if !isolated(&[]) {
            return Ok(());
        }

        let mut writer = ExportWriter::new("trim_spaces")?;
        writer.write_header("Header")?;
        writer.write_message("User", "Hello  ", "  ", None, None)?;
        writer.finish()?;

        let output = std::fs::read_to_string("trim_spaces.md")?;
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines[0], "Header");
        assert_eq!(lines[1], "User: Hello");

        Ok(())
    }
}
