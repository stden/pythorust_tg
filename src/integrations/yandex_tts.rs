//! Yandex SpeechKit TTS (Text-to-Speech) Client.

use std::collections::HashMap;
use std::env;
use std::path::Path;

use reqwest::Client;
use serde::Deserialize;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

use crate::{Error, Result};

const TTS_URL: &str = "https://tts.api.cloud.yandex.net/speech/v1/tts:synthesize";
const STT_URL: &str = "https://stt.api.cloud.yandex.net/speech/v1/stt:recognize";

/// Russian voice IDs published by Yandex SpeechKit (passed verbatim to the API).
/// Descriptions are kept generic (gender/timbre), not personal names.
pub const VOICES_RU: &[(&str, &str)] = &[
    ("alena", "female, neutral"),
    ("filipp", "male"),
    ("ermil", "male"),
    ("jane", "female"),
    ("madirus", "male"),
    ("omazh", "female"),
    ("zahar", "male"),
    ("dasha", "female"),
    ("julia", "female"),
    ("lera", "female"),
    ("masha", "female"),
    ("marina", "female"),
    ("alexander", "male"),
    ("kirill", "male"),
    ("anton", "male"),
];

/// TTS emotion.
#[derive(Debug, Clone, Copy)]
pub enum Emotion {
    Neutral,
    Good,
    Evil,
}

impl Emotion {
    fn as_str(&self) -> &'static str {
        match self {
            Emotion::Neutral => "neutral",
            Emotion::Good => "good",
            Emotion::Evil => "evil",
        }
    }
}

/// Audio format.
#[derive(Debug, Clone, Copy)]
pub enum AudioFormat {
    Lpcm,
    OggOpus,
    Mp3,
}

impl AudioFormat {
    fn as_str(&self) -> &'static str {
        match self {
            AudioFormat::Lpcm => "lpcm",
            AudioFormat::OggOpus => "oggopus",
            AudioFormat::Mp3 => "mp3",
        }
    }
}

/// STT topic.
#[derive(Debug, Clone, Copy)]
pub enum STTTopic {
    General,
    Maps,
    Dates,
    Names,
    Numbers,
}

impl STTTopic {
    fn as_str(&self) -> &'static str {
        match self {
            STTTopic::General => "general",
            STTTopic::Maps => "maps",
            STTTopic::Dates => "dates",
            STTTopic::Names => "names",
            STTTopic::Numbers => "numbers",
        }
    }
}

/// Yandex TTS client.
#[derive(Debug, Clone)]
pub struct YandexTTSClient {
    http: Client,
    api_key: Option<String>,
    iam_token: Option<String>,
    folder_id: String,
    tts_url: String,
    stt_url: String,
}

impl YandexTTSClient {
    /// Create client from environment variables.
    pub fn from_env() -> Result<Self> {
        let api_key = env::var("YANDEX_API_KEY").ok();
        let iam_token = env::var("YANDEX_IAM_TOKEN").ok();
        let folder_id = env::var("YANDEX_FOLDER_ID")
            .map_err(|_| Error::InvalidArgument("YANDEX_FOLDER_ID не установлен".to_string()))?;

        if api_key.is_none() && iam_token.is_none() {
            return Err(Error::InvalidArgument(
                "Установите YANDEX_API_KEY или YANDEX_IAM_TOKEN".to_string(),
            ));
        }

        let http = super::build_http_client(Client::builder())?;

        Ok(Self {
            http,
            api_key,
            iam_token,
            folder_id,
            tts_url: TTS_URL.to_string(),
            stt_url: STT_URL.to_string(),
        })
    }

    /// Create client with credentials.
    pub fn new(
        api_key: Option<String>,
        iam_token: Option<String>,
        folder_id: String,
    ) -> Result<Self> {
        if api_key.is_none() && iam_token.is_none() {
            return Err(Error::InvalidArgument(
                "Нужен API_KEY или IAM_TOKEN".to_string(),
            ));
        }

        let http = super::build_http_client(Client::builder())?;

        Ok(Self {
            http,
            api_key,
            iam_token,
            folder_id,
            tts_url: TTS_URL.to_string(),
            stt_url: STT_URL.to_string(),
        })
    }

    /// Override API endpoints (primarily for tests).
    pub fn with_urls<S1: Into<String>, S2: Into<String>>(
        mut self,
        tts_url: S1,
        stt_url: S2,
    ) -> Self {
        self.tts_url = tts_url.into();
        self.stt_url = stt_url.into();
        self
    }

    fn get_auth_header(&self) -> String {
        if let Some(ref token) = self.iam_token {
            format!("Bearer {}", token)
        } else if let Some(ref key) = self.api_key {
            format!("Api-Key {}", key)
        } else {
            String::new()
        }
    }

    /// Synthesize speech.
    pub async fn text_to_speech(
        &self,
        text: &str,
        output_path: &Path,
        voice: &str,
        emotion: Emotion,
        speed: f32,
        format: AudioFormat,
    ) -> Result<()> {
        let mut params = HashMap::new();
        params.insert("text", text.to_string());
        params.insert("lang", "ru-RU".to_string());
        params.insert("voice", voice.to_string());
        params.insert("emotion", emotion.as_str().to_string());
        params.insert("speed", speed.to_string());
        params.insert("format", format.as_str().to_string());
        params.insert("folderId", self.folder_id.clone());

        let response = self
            .http
            .post(&self.tts_url)
            .header("Authorization", self.get_auth_header())
            .form(&params)
            .send()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Yandex TTS request failed: {}", e)))?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::InvalidArgument(format!(
                "Yandex TTS error {}: {}",
                status, text
            )));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to read audio: {}", e)))?;

        let mut file = File::create(output_path)
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to create file: {}", e)))?;

        file.write_all(&bytes)
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to write file: {}", e)))?;

        Ok(())
    }

    /// Recognize speech.
    pub async fn speech_to_text(
        &self,
        audio_path: &Path,
        language: &str,
        topic: STTTopic,
    ) -> Result<String> {
        let audio_data = tokio::fs::read(audio_path)
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to read audio file: {}", e)))?;

        let response = self
            .http
            .post(&self.stt_url)
            .header("Authorization", self.get_auth_header())
            .query(&[
                ("lang", language),
                ("topic", topic.as_str()),
                ("folderId", &self.folder_id),
            ])
            .body(audio_data)
            .send()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Yandex STT request failed: {}", e)))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to read response: {}", e)))?;

        if !status.is_success() {
            return Err(Error::InvalidArgument(format!(
                "Yandex STT error {}: {}",
                status, text
            )));
        }

        let result: STTResponse = serde_json::from_str(&text)
            .map_err(|e| Error::InvalidArgument(format!("Invalid STT response: {}", e)))?;

        Ok(result.result.unwrap_or_default())
    }

    /// Synthesize speech with SSML.
    pub async fn text_to_speech_ssml(
        &self,
        ssml: &str,
        output_path: &Path,
        voice: &str,
    ) -> Result<()> {
        let mut params = HashMap::new();
        params.insert("ssml", ssml.to_string());
        params.insert("lang", "ru-RU".to_string());
        params.insert("voice", voice.to_string());
        params.insert("format", "mp3".to_string());
        params.insert("folderId", self.folder_id.clone());

        let response = self
            .http
            .post(&self.tts_url)
            .header("Authorization", self.get_auth_header())
            .form(&params)
            .send()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Yandex TTS request failed: {}", e)))?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::InvalidArgument(format!(
                "Yandex TTS error {}: {}",
                status, text
            )));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to read audio: {}", e)))?;

        let mut file = File::create(output_path)
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to create file: {}", e)))?;

        file.write_all(&bytes)
            .await
            .map_err(|e| Error::InvalidArgument(format!("Failed to write file: {}", e)))?;

        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct STTResponse {
    result: Option<String>,
}

/// List available voices.
pub fn list_voices() {
    println!("Доступные голоса для русского языка:");
    println!("{}", "-".repeat(40));
    for (voice_id, description) in VOICES_RU {
        println!("  {}: {}", voice_id, description);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{isolated, truncated_endpoint};
    use httpmock::prelude::*;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::fs;

    #[test]
    fn test_emotion_as_str() {
        assert_eq!(Emotion::Neutral.as_str(), "neutral");
        assert_eq!(Emotion::Good.as_str(), "good");
        assert_eq!(Emotion::Evil.as_str(), "evil");
    }

    #[test]
    fn test_audio_format_as_str() {
        assert_eq!(AudioFormat::Lpcm.as_str(), "lpcm");
        assert_eq!(AudioFormat::OggOpus.as_str(), "oggopus");
        assert_eq!(AudioFormat::Mp3.as_str(), "mp3");
    }

    #[test]
    fn test_stt_topic_as_str() {
        assert_eq!(STTTopic::General.as_str(), "general");
        assert_eq!(STTTopic::Maps.as_str(), "maps");
        assert_eq!(STTTopic::Dates.as_str(), "dates");
        assert_eq!(STTTopic::Names.as_str(), "names");
        assert_eq!(STTTopic::Numbers.as_str(), "numbers");
    }

    #[test]
    fn test_voice_listing_has_unique_ids_and_descriptions() {
        let mut ids = std::collections::HashSet::new();
        assert!(VOICES_RU.len() >= 10);
        for &(id, description) in VOICES_RU {
            assert!(!id.is_empty() && ids.insert(id));
            assert!(!description.trim().is_empty());
        }
        list_voices();
    }

    #[test]
    fn test_new_requires_credentials() {
        let result = YandexTTSClient::new(None, None, "folder".to_string());
        assert!(result.is_err());
    }

    #[test]
    fn test_new_with_api_key() {
        let result = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string());
        assert!(result.is_ok());
    }

    #[test]
    fn test_new_with_iam_token() {
        let result = YandexTTSClient::new(None, Some("token".to_string()), "folder".to_string());
        assert!(result.is_ok());
    }

    #[test]
    fn test_get_auth_header_with_iam_token() {
        let client = YandexTTSClient::new(
            Some("key".to_string()),
            Some("token".to_string()),
            "folder".to_string(),
        )
        .unwrap();
        // IAM token takes precedence
        assert_eq!(client.get_auth_header(), "Bearer token");
    }

    #[test]
    fn test_get_auth_header_with_api_key() {
        let mut client =
            YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string()).unwrap();
        assert_eq!(client.get_auth_header(), "Api-Key key");
        client.api_key = None;
        assert!(client.get_auth_header().is_empty());
    }

    #[test]
    fn test_emotion_clone() {
        let e = Emotion::Neutral;
        let cloned = e;
        assert_eq!(e.as_str(), cloned.as_str());
    }

    #[test]
    fn test_audio_format_clone() {
        let f = AudioFormat::Mp3;
        let cloned = f;
        assert_eq!(f.as_str(), cloned.as_str());
    }

    #[test]
    fn test_stt_topic_clone() {
        let t = STTTopic::General;
        let cloned = t;
        assert_eq!(t.as_str(), cloned.as_str());
    }

    #[test]
    fn from_env_requires_folder_id() {
        if !isolated(&[
            ("YANDEX_API_KEY", Some("key")),
            ("YANDEX_IAM_TOKEN", None),
            ("YANDEX_FOLDER_ID", None),
        ]) {
            return;
        }

        let err = YandexTTSClient::from_env().unwrap_err();
        assert!(format!("{err}").contains("YANDEX_FOLDER_ID"));
    }

    #[test]
    fn from_env_requires_credentials() {
        if !isolated(&[
            ("YANDEX_API_KEY", None),
            ("YANDEX_IAM_TOKEN", None),
            ("YANDEX_FOLDER_ID", Some("folder")),
        ]) {
            return;
        }

        let err = YandexTTSClient::from_env().unwrap_err();
        assert!(format!("{err}").contains("YANDEX_API_KEY"));
    }

    #[test]
    fn test_from_env_prefers_iam_token_over_api_key() -> Result<()> {
        if !isolated(&[
            ("YANDEX_API_KEY", Some("fallback")),
            ("YANDEX_IAM_TOKEN", Some("token")),
            ("YANDEX_FOLDER_ID", Some("test-folder")),
        ]) {
            return Ok(());
        }
        let client = YandexTTSClient::from_env()?;
        assert_eq!(client.folder_id, "test-folder");
        assert_eq!(client.get_auth_header(), "Bearer token");
        Ok(())
    }

    #[tokio::test]
    async fn test_speech_transport_errors_preserve_existing_output() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.ogg");
        let output = dir.path().join("output.mp3");
        fs::write(&input, b"recording").await?;
        fs::write(&output, b"previous audio").await?;
        for (endpoint, tts_error, stt_error) in [
            (
                "invalid".to_owned(),
                "Yandex TTS request failed",
                "Yandex STT request failed",
            ),
            (
                truncated_endpoint(3).await?,
                "Failed to read audio",
                "Failed to read response",
            ),
        ] {
            let client = YandexTTSClient::new(Some("key".into()), None, "folder".into())?
                .with_urls(&endpoint, &endpoint);
            for result in [
                client
                    .text_to_speech(
                        "hi",
                        &output,
                        "jane",
                        Emotion::Neutral,
                        1.0,
                        AudioFormat::Mp3,
                    )
                    .await,
                client
                    .text_to_speech_ssml("<speak>hi</speak>", &output, "jane")
                    .await,
            ] {
                let err = result.unwrap_err();
                assert!(err.to_string().contains(tts_error), "{err}");
                assert_eq!(fs::read(&output).await?, b"previous audio");
            }
            let err = client
                .speech_to_text(&input, "ru-RU", STTTopic::General)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(stt_error), "{err}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_ssml_rejection_does_not_create_output() -> Result<()> {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/tts").body_includes("ssml=");
            then.status(400).body("bad markup");
        });
        let client = YandexTTSClient::new(Some("key".into()), None, "folder".into())?
            .with_urls(server.url("/tts"), server.url("/stt"));
        let dir = tempdir()?;
        let output = dir.path().join("audio.mp3");
        let err = client
            .text_to_speech_ssml("<speak>", &output, "jane")
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("400") && message.contains("bad markup"));
        assert!(!output.exists());
        Ok(())
    }

    #[tokio::test]
    async fn test_speech_file_errors_are_distinct_from_service_errors() -> Result<()> {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/tts");
            then.status(200).body("audio data");
        });
        let client = YandexTTSClient::new(Some("key".into()), None, "folder".into())?
            .with_urls(server.url("/tts"), server.url("/stt"));
        let dir = tempdir()?;
        let err = client
            .speech_to_text(&dir.path().join("missing.ogg"), "ru-RU", STTTopic::General)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to read audio file"));
        for result in [
            client
                .text_to_speech(
                    "hi",
                    dir.path(),
                    "jane",
                    Emotion::Neutral,
                    1.0,
                    AudioFormat::Mp3,
                )
                .await,
            client
                .text_to_speech_ssml("<speak>hi</speak>", dir.path(), "jane")
                .await,
        ] {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("Failed to create file"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_speech_and_ssml_report_disk_full_after_creating_output() -> Result<()> {
        use std::os::unix::fs::FileTypeExt;

        let full = Path::new("/dev/full");
        assert!(full.metadata()?.file_type().is_char_device());
        // Tokio buffers the first write. The next one must observe ENOSPC.
        let audio_len = File::open(full).await?.max_buf_size() + 1;
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/tts");
            then.status(200).body(vec![0; audio_len]);
        });
        let client = YandexTTSClient::new(Some("key".into()), None, "folder".into())?
            .with_urls(server.url("/tts"), server.url("/stt"));
        for result in [
            client
                .text_to_speech("hi", full, "jane", Emotion::Neutral, 1.0, AudioFormat::Mp3)
                .await,
            client
                .text_to_speech_ssml("<speak>hi</speak>", full, "jane")
                .await,
        ] {
            let err = result.unwrap_err();
            assert!(err.to_string().contains("Failed to write file"), "{err}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn text_to_speech_writes_bytes_to_output_file() {
        let server = MockServer::start_async().await;
        let synth_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/tts")
                .header("Authorization", "Api-Key key")
                .is_true(|req| {
                    let body = String::from_utf8_lossy(req.body().as_ref());
                    body.contains("text=Hello")
                        && body.contains("lang=ru-RU")
                        && body.contains("voice=alena")
                        && body.contains("emotion=good")
                        && body.contains("speed=1.1")
                        && body.contains("format=mp3")
                        && body.contains("folderId=folder")
                });
            then.status(200).body("abc");
        });

        let client = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string())
            .unwrap()
            .with_urls(server.url("/tts"), server.url("/stt"));

        let dir = tempdir().expect("tempdir");
        let out_path = dir.path().join("out.mp3");

        client
            .text_to_speech(
                "Hello",
                &out_path,
                "alena",
                Emotion::Good,
                1.1,
                AudioFormat::Mp3,
            )
            .await
            .unwrap();

        let bytes = fs::read(&out_path).await.expect("read file");
        assert_eq!(bytes, b"abc");
        synth_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn text_to_speech_returns_error_on_non_success_status() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/tts");
            then.status(400).body("bad");
        });

        let client = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string())
            .unwrap()
            .with_urls(server.url("/tts"), server.url("/stt"));

        let dir = tempdir().expect("tempdir");
        let out_path = dir.path().join("out.mp3");

        let err = client
            .text_to_speech(
                "Hello",
                &out_path,
                "alena",
                Emotion::Neutral,
                1.0,
                AudioFormat::Mp3,
            )
            .await
            .unwrap_err();

        assert!(format!("{err}").contains("Yandex TTS error"));
        assert!(format!("{err}").contains("bad"));
    }

    #[tokio::test]
    async fn speech_to_text_returns_result_text() {
        let server = MockServer::start_async().await;
        let stt_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/stt")
                .header("Authorization", "Api-Key key");
            then.status(200).json_body(json!({ "result": "hello" }));
        });

        let client = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string())
            .unwrap()
            .with_urls(server.url("/tts"), server.url("/stt"));

        let dir = tempdir().expect("tempdir");
        let audio_path = dir.path().join("audio.ogg");
        fs::write(&audio_path, b"audio").await.expect("write audio");

        let text = client
            .speech_to_text(&audio_path, "ru-RU", STTTopic::General)
            .await
            .unwrap();

        assert_eq!(text, "hello");
        stt_mock.assert_calls(1);
    }

    #[tokio::test]
    async fn speech_to_text_returns_empty_when_result_missing() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/stt");
            then.status(200).json_body(json!({}));
        });

        let client = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string())
            .unwrap()
            .with_urls(server.url("/tts"), server.url("/stt"));

        let dir = tempdir().expect("tempdir");
        let audio_path = dir.path().join("audio.ogg");
        fs::write(&audio_path, b"audio").await.expect("write audio");

        let text = client
            .speech_to_text(&audio_path, "ru-RU", STTTopic::General)
            .await
            .unwrap();
        assert!(text.is_empty());
    }

    #[tokio::test]
    async fn speech_to_text_returns_error_on_invalid_json() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/stt");
            then.status(200).body("not-json");
        });

        let client = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string())
            .unwrap()
            .with_urls(server.url("/tts"), server.url("/stt"));

        let dir = tempdir().expect("tempdir");
        let audio_path = dir.path().join("audio.ogg");
        fs::write(&audio_path, b"audio").await.expect("write audio");

        let err = client
            .speech_to_text(&audio_path, "ru-RU", STTTopic::General)
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("Invalid STT response"));
    }

    #[tokio::test]
    async fn speech_to_text_returns_error_on_non_success_status() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/stt");
            then.status(500).body("boom");
        });

        let client = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string())
            .unwrap()
            .with_urls(server.url("/tts"), server.url("/stt"));

        let dir = tempdir().expect("tempdir");
        let audio_path = dir.path().join("audio.ogg");
        fs::write(&audio_path, b"audio").await.expect("write audio");

        let err = client
            .speech_to_text(&audio_path, "ru-RU", STTTopic::General)
            .await
            .unwrap_err();

        assert!(format!("{err}").contains("Yandex STT error"));
        assert!(format!("{err}").contains("boom"));
    }

    #[tokio::test]
    async fn text_to_speech_ssml_writes_bytes_to_output_file() {
        let server = MockServer::start_async().await;
        let synth_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/tts")
                .header("Authorization", "Api-Key key")
                .is_true(|req| {
                    let body = String::from_utf8_lossy(req.body().as_ref());
                    body.contains("ssml=%3Cspeak%3Ehi%3C%2Fspeak%3E")
                        && body.contains("lang=ru-RU")
                        && body.contains("voice=alena")
                        && body.contains("format=mp3")
                        && body.contains("folderId=folder")
                });
            then.status(200).body("ssml-bytes");
        });

        let client = YandexTTSClient::new(Some("key".to_string()), None, "folder".to_string())
            .unwrap()
            .with_urls(server.url("/tts"), server.url("/stt"));

        let dir = tempdir().expect("tempdir");
        let out_path = dir.path().join("out.mp3");

        client
            .text_to_speech_ssml("<speak>hi</speak>", &out_path, "alena")
            .await
            .unwrap();

        let bytes = fs::read(&out_path).await.expect("read file");
        assert_eq!(bytes, b"ssml-bytes");
        synth_mock.assert_calls(1);
    }
}
