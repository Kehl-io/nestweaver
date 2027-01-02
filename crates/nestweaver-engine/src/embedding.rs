use nestweaver_schema::embedding::EmbeddingResponse;
use std::path::Path;

pub async fn generate_embedding(
    endpoint: &str,
    model: &str,
    text: &str,
) -> Result<Vec<f32>, anyhow::Error> {
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/v1/embeddings", endpoint.trim_end_matches('/')))
        .json(&serde_json::json!({
            "model": model,
            "input": text,
        }))
        .send()
        .await?
        .error_for_status()?
        .json::<EmbeddingResponse>()
        .await?;

    response
        .into_ordered(1)?
        .pop()
        .ok_or_else(|| anyhow::anyhow!("missing embedding"))
}

/// Batch-embed multiple texts in a single API call. The endpoint must be
/// OpenAI-compatible (`POST /v1/embeddings` with `input` as an array).
/// Returns one embedding per input text, in the same order.
pub async fn generate_embeddings_batch(
    endpoint: &str,
    model: &str,
    texts: &[&str],
) -> Result<Vec<Vec<f32>>, anyhow::Error> {
    if texts.is_empty() {
        return Ok(vec![]);
    }
    let url = format!("{}/v1/embeddings", endpoint.trim_end_matches('/'));
    let client = reqwest::Client::new();

    #[derive(serde::Serialize)]
    struct Req<'a> {
        model: &'a str,
        input: Vec<&'a str>,
    }
    let mut builder = client.post(&url).json(&Req {
        model,
        input: texts.to_vec(),
    });
    // Optional bearer auth (keyed gateways like OpenAI). From an env var only, so
    // the key is never persisted to config/graph/snapshot.
    if let Ok(key) = std::env::var("NESTWEAVER_EMBED_API_KEY")
        && !key.is_empty()
    {
        builder = builder.bearer_auth(key);
    }
    let response: EmbeddingResponse = builder.send().await?.error_for_status()?.json().await?;
    Ok(response.into_ordered(texts.len())?)
}

pub fn cache_embedding(
    cache_dir: &Path,
    hash: &str,
    embedding: &[f32],
) -> Result<(), anyhow::Error> {
    std::fs::create_dir_all(cache_dir)?;
    let json = serde_json::to_string(embedding)?;
    std::fs::write(cache_dir.join(format!("{}.emb.json", hash)), json)?;
    Ok(())
}

pub fn load_cached_embedding(cache_dir: &Path, hash: &str) -> Option<Vec<f32>> {
    let path = cache_dir.join(format!("{}.emb.json", hash));
    let data = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn generate_embedding_returns_vector() {
        let mock_server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/embeddings"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{"embedding": vec![0.1f32; 768]}]
                })),
            )
            .mount(&mock_server)
            .await;

        let vec = generate_embedding(&mock_server.uri(), "test-model", "test text")
            .await
            .unwrap();
        assert_eq!(vec.len(), 768);
    }

    #[tokio::test]
    async fn provider_indices_are_checked_before_returning_vectors() {
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let server = MockServer::start().await;
        let uri = server.uri();
        for (data, valid) in [
            (
                json!([{"index":1,"embedding":[0.,3.]},{"index":0,"embedding":[2.,0.]}]),
                true,
            ),
            (
                json!([{"index":0,"embedding":[0.,3.]},{"index":0,"embedding":[2.,0.]}]),
                false,
            ),
        ] {
            server.reset().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":data})))
                .mount(&server)
                .await;

            let result = generate_embeddings_batch(&uri, "test", &["a", "b"]).await;
            if valid {
                assert_eq!(result.unwrap(), [vec![2., 0.], vec![0., 3.]]);
            } else {
                assert!(result.is_err());
            }
            // A scalar request must reject extra rows, even if the first is valid.
            assert!(generate_embedding(&uri, "test", "a").await.is_err());

            #[cfg(feature = "embed")]
            {
                let config = nestweaver_embed::EmbedConfig {
                    external_endpoint: Some(uri.clone()),
                    ..Default::default()
                };
                let result = tokio::task::spawn_blocking(move || {
                    nestweaver_embed::EmbedModel::load(&config)?.embed(&["a", "b"])
                })
                .await
                .unwrap();
                if valid {
                    // The blocking client normalizes after reordering.
                    assert_eq!(result.unwrap(), [vec![1., 0.], vec![0., 1.]]);
                } else {
                    assert!(result.is_err());
                }
            }
        }
    }

    #[test]
    fn cache_and_load_embedding() {
        let dir = tempfile::tempdir().unwrap();
        let emb = vec![0.1f32, 0.2, 0.3];
        cache_embedding(dir.path(), "abc", &emb).unwrap();
        let loaded = load_cached_embedding(dir.path(), "abc").unwrap();
        assert_eq!(loaded, emb);
    }

    #[test]
    fn load_missing_embedding_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_cached_embedding(dir.path(), "missing"), None);
    }
}
