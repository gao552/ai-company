use crate::runtime::{gateway, Settings};
use ai_company_application::knowledge::Embeddings;
use hyper::Uri;
use serde_json::json;
use std::{env, sync::Arc, time::Duration};

struct Gateway {
    uri: Uri,
    model: String,
    key: Option<String>,
}

pub(crate) fn load() -> Option<Arc<dyn Embeddings>> {
    let setting = |name| env::var(name).ok().filter(|s| !s.trim().is_empty());
    let url = setting("RUNTIME_EMBEDDING_URL");
    let model = setting("RUNTIME_EMBEDDING_MODEL");
    if url.is_none() && model.is_none() {
        return None;
    }
    let (Some(uri), Some(model)) = (url.and_then(|url| gateway(&url).ok()), model) else {
        tracing::warn!(
            "semantic search disabled: check RUNTIME_EMBEDDING_URL and RUNTIME_EMBEDDING_MODEL"
        );
        return None;
    };
    Some(Arc::new(Gateway {
        uri,
        model,
        key: setting("RUNTIME_EMBEDDING_KEY"),
    }))
}

#[async_trait::async_trait]
impl Embeddings for Gateway {
    fn model(&self) -> &str {
        &self.model
    }

    async fn embed(&self, inputs: &[String]) -> Option<Vec<Vec<f32>>> {
        let request = json!({"model":self.model,"input":inputs});
        let mut response = tokio::time::timeout(
            Duration::from_secs(15),
            Settings::post_json(&self.uri, self.key.as_deref(), &request),
        )
        .await
        .ok()?
        .ok()?;
        // Providers can return a batch in a different order than the request.
        let rows = response.get_mut("data")?.as_array_mut()?;
        if rows.len() != inputs.len() {
            return None;
        }
        rows.sort_by_key(|r| r["index"].as_u64());
        rows.iter_mut()
            .enumerate()
            .map(|(i, row)| {
                if row["index"].as_u64()? != i as u64 {
                    return None;
                }
                serde_json::from_value(row.get_mut("embedding")?.take()).ok()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use serde_json::Value;

    #[tokio::test]
    async fn embedding_gateway_matches_batch_indices_and_rejects_duplicate_rows() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/v1/embeddings", post(
            |headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer test-token");
                assert_eq!(body["model"], "local");
                if body["input"] == json!(["异常"]) {
                    return Json(json!([]));
                }
                let index = if body["input"] == json!(["雨夜","灯箱"]) { 1 } else { 0 };
                Json(json!({"data":[{"index":index,"embedding":[3,4]},{"index":0,"embedding":[1,2]}]}))
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Gateway {
            uri: gateway(&format!("http://{addr}/v1/embeddings")).unwrap(),
            model: "local".into(),
            key: Some("test-token".into()),
        };
        let batch = client.embed(&["雨夜".into(), "灯箱".into()]).await.unwrap();
        assert_eq!(batch, [vec![1., 2.], vec![3., 4.]]);
        assert!(client.embed(&["甲".into(), "乙".into()]).await.is_none());
        assert!(client.embed(&["异常".into()]).await.is_none());
        server.abort();
    }
}
