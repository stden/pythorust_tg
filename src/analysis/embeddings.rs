//! Embedding generation service using OpenAI

use anyhow::Result;
use async_openai::{
    config::OpenAIConfig,
    types::embeddings::{CreateEmbeddingRequestArgs, EmbeddingInput},
    Client as OpenAIClient,
};
use tracing::{debug, info};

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

        let config = OpenAIConfig::new().with_api_key(api_key);
        let client = OpenAIClient::with_config(config);

        Ok(Self {
            client,
            model: "text-embedding-3-small".to_string(),
        })
    }

    /// Create with custom model
    pub fn with_model(model: impl Into<String>) -> Result<Self> {
        let mut service = Self::new()?;
        service.model = model.into();
        Ok(service)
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
            .map(|t| {
                let trimmed = t.trim();
                trimmed[..trimmed.floor_char_boundary(8000)].to_string()
            })
            .filter(|t| !t.is_empty())
            .collect();

        if processed.is_empty() {
            return Ok(vec![Vec::new(); texts.len()]);
        }

        let request = CreateEmbeddingRequestArgs::default()
            .model(&self.model)
            .input(EmbeddingInput::StringArray(processed.clone()))
            .build()?;

        let response = self.client.embeddings().create(request).await?;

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
    use httpmock::prelude::*;
    use serde_json::json;

    fn make_service(model: &str) -> EmbeddingService {
        let client = OpenAIClient::with_config(OpenAIConfig::new().with_api_key("test_key"));
        EmbeddingService {
            client,
            model: model.to_string(),
        }
    }

    fn mock_response(server: &MockServer, model: &str, input: &[&str], data: serde_json::Value) {
        server.mock(|when, then| {
            when.method(POST).path("/v1/embeddings").json_body(json!({
                "model": model, "input": input
            }));
            then.status(200).json_body(json!({
                "object": "list", "model": model, "data": data,
                "usage": {"prompt_tokens": 2, "total_tokens": 2}
            }));
        });
    }

    fn mock_service(
        server: &MockServer,
        input: &[&str],
        data: serde_json::Value,
    ) -> EmbeddingService {
        mock_response(server, "test-model", input, data);
        let config = OpenAIConfig::new()
            .with_api_base(server.url("/v1"))
            .with_api_key("test_key");
        EmbeddingService {
            client: OpenAIClient::with_config(config),
            model: "test-model".into(),
        }
    }

    #[tokio::test]
    async fn test_embed_batch_skips_blank_inputs_and_preserves_positions() -> Result<()> {
        let server = MockServer::start_async().await;
        let data = json!([
            {"object": "embedding", "index": 0, "embedding": [0.25, 0.75]},
            {"object": "embedding", "index": 1, "embedding": [1.0, 0.0]}
        ]);
        let service = mock_service(&server, &["привет", "мир"], data);
        let texts = ["  привет\n".into(), " \t".into(), "мир".into(), "".into()];
        let vectors = service.embed_batch(&texts).await?;
        assert_eq!(vectors, [vec![0.25, 0.75], vec![], vec![1.0, 0.0], vec![]]);
        Ok(())
    }

    #[tokio::test]
    async fn test_embed_truncates_at_utf8_boundary() -> Result<()> {
        let server = MockServer::start_async().await;
        let data = json!([{"object": "embedding", "index": 0, "embedding": [0.5]}]);
        // The emoji straddles the 8,000-byte limit.
        let prefix = "a".repeat(7999);
        let service = mock_service(&server, &[&prefix], data);
        let vector = service.embed(&format!("{prefix}🙂")).await?;
        assert_eq!(vector, [0.5]);
        Ok(())
    }

    #[tokio::test]
    async fn test_embed_rejects_empty_provider_response() {
        let server = MockServer::start_async().await;
        let service = mock_service(&server, &["Hello"], json!([]));
        let error = service.embed("Hello").await.unwrap_err();
        assert_eq!(error.to_string(), "No embedding returned");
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

    #[test]
    fn test_new_rejects_missing_api_key() {
        if crate::test_support::isolated(&[("OPENAI_API_KEY", None)]) {
            for result in [
                EmbeddingService::new(),
                EmbeddingService::with_model("custom"),
            ] {
                assert!(matches!(result, Err(e) if e.to_string().contains("OPENAI_API_KEY")));
            }
        }
    }

    #[tokio::test]
    async fn test_embed_single_with_default_model() -> Result<()> {
        if !crate::test_support::isolated(&[("OPENAI_API_KEY", Some("test"))]) {
            return Ok(());
        }
        let server = MockServer::start_async().await;
        std::env::set_var("OPENAI_BASE_URL", server.url("/v1"));
        let data = json!([{"object": "embedding", "index": 0, "embedding": vec![0.25; 1536]}]);
        mock_response(&server, "text-embedding-3-small", &["Hello, world!"], data);
        let service = EmbeddingService::default();
        let embedding = service.embed("Hello, world!").await?;
        assert_eq!(embedding, vec![0.25; service.dimension()]);
        Ok(())
    }

    #[tokio::test]
    async fn test_embed_batch_with_custom_model() -> Result<()> {
        if !crate::test_support::isolated(&[("OPENAI_API_KEY", Some("test"))]) {
            return Ok(());
        }
        let server = MockServer::start_async().await;
        std::env::set_var("OPENAI_BASE_URL", server.url("/v1"));
        let data = json!([
            {"object": "embedding", "index": 0, "embedding": [0.1, 0.9]},
            {"object": "embedding", "index": 1, "embedding": [0.7, 0.3]}
        ]);
        mock_response(&server, "custom", &["Hello", "World"], data);
        let service = EmbeddingService::with_model("custom")?;
        let texts = vec!["Hello".to_string(), "World".to_string()];
        let embeddings = service.embed_batch(&texts).await?;
        assert_eq!(embeddings, [vec![0.1, 0.9], vec![0.7, 0.3]]);
        Ok(())
    }
}
