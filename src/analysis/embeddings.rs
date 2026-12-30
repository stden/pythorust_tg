//! Embedding generation service using OpenAI

use anyhow::{ensure, Result};
use async_openai::{
    config::OpenAIConfig,
    types::embeddings::{CreateEmbeddingRequestArgs, EmbeddingInput},
    Client as OpenAIClient,
};
use tracing::{debug, info};

pub(crate) const DEFAULT_MODEL: &str = "text-embedding-3-small";
pub(crate) const PREPROCESSING: &str = "trim-utf8-8000-v1";

/// Service for generating text embeddings
pub struct EmbeddingService {
    client: OpenAIClient<OpenAIConfig>,
    model: String,
}

impl EmbeddingService {
    /// Create a new embedding service
    pub fn new() -> Result<Self> {
        let api_key = std::env::var("OPENAI_API_KEY")
            .map_err(|_| anyhow::anyhow!("OPENAI_API_KEY not set"))?;

        ensure!(!api_key.trim().is_empty(), "OPENAI_API_KEY is empty");
        let mut service =
            Self::with_config(OpenAIConfig::new().with_api_key(api_key), DEFAULT_MODEL);
        service.client = service
            .client
            .with_http_client(crate::integrations::http::builder().build()?);
        Ok(service)
    }

    /// Create from an explicit OpenAI configuration (custom API base, key, ...).
    pub(crate) fn with_config(config: OpenAIConfig, model: impl Into<String>) -> Self {
        Self {
            client: OpenAIClient::with_config(config),
            model: model.into(),
        }
    }

    /// Create with custom model
    pub fn with_model(model: impl Into<String>) -> Result<Self> {
        let mut service = Self::new()?;
        service.model = model.into();
        Ok(service)
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    /// Generate embedding for a single text
    pub async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let embeddings = self.embed_batch(&[text.to_string()]).await?;
        embeddings
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No embedding returned"))
    }

    /// Generate embeddings for multiple texts in batch
    pub async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        debug!("Generating embeddings for {} texts", texts.len());

        // Filter out empty texts and truncate long ones
        let processed: Vec<String> = texts
            .iter()
            .map(|t| crate::text::prefix_bytes(t.trim(), 8000).to_owned())
            .filter(|t| !t.is_empty())
            .collect();

        if processed.is_empty() {
            return Ok(vec![Vec::new(); texts.len()]);
        }

        let count = processed.len();
        let request = CreateEmbeddingRequestArgs::default()
            .model(&self.model)
            .input(EmbeddingInput::StringArray(processed))
            .build()?;

        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let waiting = super::metrics::LATENCY
            .with_label_values(&["embedding_wait"])
            .start_timer();
        let _slot = tokio::time::timeout(std::time::Duration::from_secs(15), SLOTS.acquire())
            .await
            .map_err(|_| anyhow::anyhow!("embedding capacity timeout"))??;
        waiting.observe_duration();
        let timer = super::metrics::LATENCY
            .with_label_values(&["embedding_request"])
            .start_timer();
        let mut response = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            self.client.embeddings().create(request),
        )
        .await
        .map_err(|_| anyhow::anyhow!("embedding operation deadline exceeded"))??;
        timer.observe_duration();
        ensure!(
            response.model == self.model,
            "provider returned unexpected embedding model {}",
            response.model
        );
        ensure!(
            response.data.len() == count,
            "No embedding returned for one or more inputs: expected {count}, received {}",
            response.data.len()
        );
        response.data.sort_unstable_by_key(|e| e.index);
        for (index, entry) in response.data.iter().enumerate() {
            ensure!(
                entry.index as usize == index
                    && !entry.embedding.is_empty()
                    && entry.embedding.iter().all(|v| v.is_finite()),
                "invalid embedding response at index {index}"
            );
        }

        info!(
            "Generated {} embeddings, tokens used: {}",
            response.data.len(),
            response.usage.total_tokens
        );

        // Map back to original indices (empty texts get empty vectors)
        let mut result = Vec::with_capacity(texts.len());
        let mut embed_iter = response.data.into_iter();

        for text in texts {
            if text.trim().is_empty() {
                result.push(Vec::new());
            } else if let Some(embed) = embed_iter.next() {
                result.push(embed.embedding);
            }
        }

        Ok(result)
    }

    /// Get the embedding dimension for the current model
    pub fn dimension(&self) -> usize {
        match self.model.as_str() {
            "text-embedding-3-small" => 1536,
            "text-embedding-3-large" => 3072,
            "text-embedding-ada-002" => 1536,
            _ => 1536, // default
        }
    }
}

impl Default for EmbeddingService {
    fn default() -> Self {
        Self::new().expect("Failed to create embedding service")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::WithoutOpenAiKey;
    use httpmock::prelude::*;
    use serde_json::json;

    fn make_service(model: &str) -> EmbeddingService {
        EmbeddingService::with_config(OpenAIConfig::new().with_api_key("test_key"), model)
    }

    fn mock_service(server: &MockServer) -> EmbeddingService {
        EmbeddingService::with_config(
            OpenAIConfig::new()
                .with_api_key("test_key")
                .with_api_base(server.base_url()),
            "text-embedding-3-small",
        )
    }

    fn embeddings_response(vectors: &[Vec<f32>]) -> serde_json::Value {
        let data: Vec<serde_json::Value> = vectors
            .iter()
            .enumerate()
            .map(|(index, embedding)| {
                json!({ "object": "embedding", "index": index, "embedding": embedding })
            })
            .collect();
        json!({
            "object": "list",
            "data": data,
            "model": "text-embedding-3-small",
            "usage": { "prompt_tokens": 3, "total_tokens": 3 }
        })
    }

    fn request_inputs(req: &httpmock::HttpMockRequest) -> Vec<String> {
        let body: serde_json::Value =
            serde_json::from_slice(req.body_ref()).expect("JSON request body");
        body["input"]
            .as_array()
            .expect("input array")
            .iter()
            .map(|v| v.as_str().expect("string input").to_string())
            .collect()
    }

    #[test]
    fn test_new_without_api_key_returns_error() {
        let _no_key = WithoutOpenAiKey::new();

        let err = EmbeddingService::new()
            .err()
            .expect("missing key must fail");
        assert!(err.to_string().contains("OPENAI_API_KEY not set"));
        assert!(EmbeddingService::with_model("text-embedding-3-large").is_err());
    }

    #[test]
    #[should_panic(expected = "Failed to create embedding service")]
    fn test_default_without_api_key_panics() {
        let _no_key = WithoutOpenAiKey::new();
        let _ = EmbeddingService::default();
    }

    #[tokio::test]
    async fn test_embed_batch_maps_embeddings_back_to_input_positions() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/embeddings")
                .header("authorization", "Bearer test_key")
                .json_body_includes(r#"{"model":"text-embedding-3-small"}"#)
                .is_true(|req| request_inputs(req) == ["first", "second"]);
            then.status(200)
                .json_body(embeddings_response(&[vec![0.1, 0.2], vec![0.3, 0.4]]));
        });
        let texts = vec![
            "  first  ".to_string(),
            "   ".to_string(),
            "second".to_string(),
        ];

        let embeddings = mock_service(&server).embed_batch(&texts).await.unwrap();

        mock.assert_calls(1);
        assert_eq!(embeddings, vec![vec![0.1, 0.2], Vec::new(), vec![0.3, 0.4]]);
    }

    #[tokio::test]
    async fn test_embed_batch_reorders_by_provider_index_and_rejects_partial_result() {
        let server = MockServer::start_async().await;
        let mut response = embeddings_response(&[vec![1.0], vec![2.0]]);
        response["data"].as_array_mut().unwrap().reverse();
        server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.status(200).json_body(response);
        });
        let service = mock_service(&server);
        let mut docs = vec!["one".to_owned(), "two".to_owned()];
        assert_eq!(
            service.embed_batch(&docs).await.unwrap(),
            vec![vec![1.0], vec![2.0]]
        );
        docs.push("three".to_owned());
        assert!(service.embed_batch(&docs).await.is_err());
    }

    #[tokio::test]
    async fn test_embed_batch_truncates_long_texts() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/embeddings")
                .is_true(|req| request_inputs(req).first().map(String::len) == Some(8000));
            then.status(200)
                .json_body(embeddings_response(&[vec![1.0]]));
        });

        let embeddings = mock_service(&server)
            .embed_batch(&["a".repeat(9000)])
            .await
            .unwrap();

        mock.assert_calls(1);
        assert_eq!(embeddings, vec![vec![1.0]]);
    }

    #[tokio::test]
    async fn test_embed_batch_truncates_multibyte_text_on_char_boundary() {
        // 1 ASCII byte + 4001 two-byte Cyrillic chars: byte 8000 falls inside a character.
        let text = format!("a{}", "я".repeat(4001));
        assert!(!text.is_char_boundary(8000));
        let expected = format!("a{}", "я".repeat(3999));
        let server = MockServer::start_async().await;
        let expected_input = expected.clone();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/embeddings")
                .is_true(move |req| request_inputs(req) == [expected_input.clone()]);
            then.status(200)
                .json_body(embeddings_response(&[vec![1.0]]));
        });

        let embeddings = mock_service(&server).embed_batch(&[text]).await.unwrap();

        mock.assert_calls(1);
        assert_eq!(expected.len(), 7999);
        assert_eq!(embeddings, vec![vec![1.0]]);
    }

    #[tokio::test]
    async fn test_embed_returns_single_vector() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST)
                .path("/embeddings")
                .is_true(|req| request_inputs(req) == ["Hello, world!"]);
            then.status(200)
                .json_body(embeddings_response(&[vec![0.5, 0.25, 0.125]]));
        });

        let embedding = mock_service(&server).embed("Hello, world!").await.unwrap();

        assert_eq!(embedding, vec![0.5, 0.25, 0.125]);
    }

    #[tokio::test]
    async fn test_embed_errors_when_api_returns_no_vectors() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.status(200).json_body(embeddings_response(&[]));
        });

        let err = mock_service(&server).embed("hello").await.unwrap_err();

        assert!(err.to_string().contains("No embedding returned"));
    }

    #[tokio::test]
    async fn test_embed_batch_propagates_api_error() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method(POST).path("/embeddings");
            then.status(400).json_body(json!({
                "error": {
                    "message": "Invalid model",
                    "type": "invalid_request_error",
                    "param": null,
                    "code": null
                }
            }));
        });

        let err = mock_service(&server)
            .embed_batch(&["hello".to_string()])
            .await
            .unwrap_err();

        mock.assert_calls(1);
        assert!(err.to_string().contains("Invalid model"));
    }

    #[test]
    fn dimension_returns_expected_values() {
        let default = make_service("text-embedding-3-small");
        assert_eq!(default.dimension(), 1536);

        let large = make_service("text-embedding-3-large");
        assert_eq!(large.dimension(), 3072);

        let ada = make_service("text-embedding-ada-002");
        assert_eq!(ada.dimension(), 1536);

        let custom = make_service("custom-model");
        assert_eq!(custom.dimension(), 1536);
    }

    #[tokio::test]
    async fn embed_batch_short_circuits_on_empty_texts() {
        let service = make_service("text-embedding-3-small");

        let embeddings = service
            .embed_batch(&["   ".to_string(), "\n".to_string()])
            .await
            .unwrap();

        assert_eq!(embeddings.len(), 2);
        assert!(embeddings.iter().all(|e| e.is_empty()));
    }

    #[tokio::test]
    async fn embed_batch_empty_input_returns_empty() {
        let service = make_service("text-embedding-3-small");

        let embeddings = service.embed_batch(&[]).await.unwrap();

        assert!(embeddings.is_empty());
    }

    #[tokio::test]
    async fn embed_batch_tabs_and_newlines_count_as_empty() {
        let service = make_service("text-embedding-3-small");

        let embeddings = service
            .embed_batch(&["\t\t".to_string(), "\r\n".to_string(), " \n ".to_string()])
            .await
            .unwrap();

        assert_eq!(embeddings.len(), 3);
        for e in &embeddings {
            assert!(e.is_empty());
        }
    }

    #[test]
    fn dimension_unknown_model_returns_default() {
        let service = make_service("totally-unknown-model-xyz");
        assert_eq!(service.dimension(), 1536);
    }

    #[test]
    fn dimension_empty_model_returns_default() {
        let service = make_service("");
        assert_eq!(service.dimension(), 1536);
    }

    #[test]
    fn embedding_service_model_field() {
        let service = make_service("my-custom-model");
        assert_eq!(service.model, "my-custom-model");
    }

    #[test]
    fn text_embedding_3_small_dimension() {
        let service = make_service("text-embedding-3-small");
        assert_eq!(service.dimension(), 1536);
    }

    #[test]
    fn text_embedding_3_large_dimension() {
        let service = make_service("text-embedding-3-large");
        assert_eq!(service.dimension(), 3072);
    }

    #[test]
    fn text_embedding_ada_002_dimension() {
        let service = make_service("text-embedding-ada-002");
        assert_eq!(service.dimension(), 1536);
    }

    #[tokio::test]
    #[ignore] // Requires API key
    async fn test_embed_single() {
        dotenvy::dotenv().ok();
        let service = EmbeddingService::new().unwrap();
        let embedding = service.embed("Hello, world!").await.unwrap();
        assert_eq!(embedding.len(), 1536);
    }

    #[tokio::test]
    #[ignore] // Requires API key
    async fn test_embed_batch() {
        dotenvy::dotenv().ok();
        let service = EmbeddingService::new().unwrap();
        let texts = vec!["Hello".to_string(), "World".to_string()];
        let embeddings = service.embed_batch(&texts).await.unwrap();
        assert_eq!(embeddings.len(), 2);
    }
}
