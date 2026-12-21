use crate::runtime::{gateway, Settings};
use ai_company_application::knowledge::Embeddings;
use hyper::Uri;
use serde_json::json;
use std::{env, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::watch,
};

const LOCAL_MODEL: &str = "bge-small-zh-v1.5-onnx-int8-75c43b06";

struct Gateway {
    uri: Uri,
    model: String,
    key: Option<String>,
}

pub(crate) fn load() -> Option<Arc<dyn Embeddings>> {
    let setting = |name| env::var(name).ok().filter(|s| !s.trim().is_empty());
    let url = setting("RUNTIME_EMBEDDING_URL");
    let model = setting("RUNTIME_EMBEDDING_MODEL");
    if url.as_deref() == Some("off") {
        return None;
    }
    if url.is_none() && model.is_none() {
        let (ready, receiver) = watch::channel(None);
        tokio::spawn(async move {
            if let Err(error) = run_local(&ready).await {
                ready.send_replace(None);
                tracing::warn!(%error, "local embedding service unavailable, keyword search remains available");
            }
        });
        return Some(Arc::new(Local(receiver)));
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

struct Local(watch::Receiver<Option<Arc<Gateway>>>);

#[async_trait::async_trait]
impl Embeddings for Local {
    fn model(&self) -> &str {
        LOCAL_MODEL
    }

    async fn embed(&self, inputs: &[String]) -> Option<Vec<Vec<f32>>> {
        let mut receiver = self.0.clone();
        let gateway =
            tokio::time::timeout(Duration::from_secs(30), receiver.wait_for(Option::is_some))
                .await
                .ok()?
                .ok()?
                .clone()?;
        gateway.embed(inputs).await
    }
}

async fn run_local(ready: &watch::Sender<Option<Arc<Gateway>>>) -> anyhow::Result<()> {
    let python = env::var_os("AI_COMPANY_EMBEDDING_PYTHON")
        .unwrap_or_else(|| if cfg!(windows) { "python" } else { "python3" }.into());
    let mut cmd = Command::new(python);
    cmd.args([
        "-I",
        "-B",
        "-u",
        "-X",
        "utf8",
        "-c",
        include_str!("embedding.py"),
        LOCAL_MODEL,
    ])
    .arg(std::process::id().to_string())
    .env_clear()
    .stdin(if cfg!(windows) {
        Stdio::null()
    } else {
        Stdio::piped()
    })
    .stdout(Stdio::piped())
    .kill_on_drop(true);
    for var in [
        "PATH",
        "SystemRoot",
        "WINDIR",
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "XDG_CACHE_HOME",
        "TEMP",
        "TMP",
        "TMPDIR",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
    ] {
        if let Some(value) = env::var_os(var) {
            cmd.env(var, value);
        }
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd.spawn()?;
    // Preserve the Unix lifetime pipe across Child::wait. Windows watches the PID.
    let _lifetime = child.stdin.take();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .await?;
    let (port, key): (u16, String) = serde_json::from_str(&line)?;
    let uri = gateway(&format!("http://127.0.0.1:{port}/v1/embeddings"))?;
    ready.send_replace(Some(Arc::new(Gateway {
        uri,
        model: LOCAL_MODEL.into(),
        key: Some(key),
    })));
    tracing::info!(pid = child.id(), port, "local CPU embedding service ready");
    let status = child.wait().await?;
    anyhow::bail!("local embedding process exited with {status}")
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
