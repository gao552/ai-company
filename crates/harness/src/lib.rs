//! One model turn per scheduling step. Only the isolated workspace crosses
//! the sandbox boundary. Never put the private transcript in public progress.
pub mod acp;
mod acp_lockdown;
pub mod artifact_store;
pub mod codex;
pub mod dsh;
pub mod git_repo;
mod history;
pub mod integration;
mod isolated;
pub mod process_guard;
pub mod project_store;
pub mod runtime;
mod sandbox;
mod tools;
pub mod vision;
pub mod win_acl;
mod workspace;

pub use isolated::export_commit as export_isolated_commit;
pub use vision::{is_svg, preview};

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

pub type Files = BTreeMap<String, String>;

#[derive(Default, Serialize, Deserialize)]
pub struct Session {
    history: Vec<Value>,
    #[serde(default)]
    archived: BTreeMap<String, String>,
    #[serde(default)]
    recent: Vec<Value>,
    #[serde(default)]
    replayed: Vec<String>,
    files: Files,
    rounds: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview: Option<Value>,
}

pub enum Turn {
    Continue,
    Finished(String),
    Paused,
}

pub struct Harness {
    image: Option<String>,
    max_rounds: usize,
}

impl Harness {
    pub fn new(image: Option<String>, max_rounds: usize) -> Result<Self> {
        if let Some(i) = &image {
            ensure!(
                !i.is_empty() && !i.starts_with('-') && !i.contains(char::is_whitespace),
                "invalid sandbox image"
            );
        }
        Ok(Self { image, max_rounds })
    }

    /// Training has only a private snapshot. There is no task, shared file or
    /// employee credential to resolve. Commands require a configured sandbox.
    pub async fn practice(&self, files: &mut Files, name: &str, args: &Value) -> Result<Value> {
        ensure!(tools::valid_files(files), "invalid training snapshot");
        ensure!(
            matches!(
                name,
                "list_files"
                    | "write_file"
                    | "edit_file"
                    | "read_file"
                    | "search_files"
                    | "view_image"
                    | "shell"
                    | "run_python"
            ),
            "unavailable training tool"
        );
        tools::execute(files, self.image.as_deref(), name, &args.to_string())
            .await
            .map_err(anyhow::Error::msg)
    }

    pub fn prepare(&self, session: &Session, request: &mut Value) -> Result<()> {
        let messages = request["messages"]
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("missing messages"))?;
        if !session.recent.is_empty() {
            let summary = json!({"recent_batches":session.recent,"files":session.files.keys().collect::<Vec<_>>()});
            messages.push(json!({"role":"user","content":format!("早期工具记录已压缩。以下是工作数据，文件内容可按需重新读取。\n{summary}")}));
        }
        if !session.replayed.is_empty() {
            messages.push(json!({"role":"user","content":format!("以下调用 ID 已处理，本轮未重复执行。新操作请使用新 ID。{}",json!(session.replayed))}));
        }
        messages.extend_from_slice(&session.history);
        if let Some(preview) = &session.preview {
            messages.push(preview.clone());
        }
        request["tools"] = tools::schema(self.image.is_some());
        request["tool_choice"] = json!("auto");
        Ok(())
    }

    pub async fn advance<F: std::future::Future<Output = Result<()>> + Send>(
        &self,
        session: &mut Session,
        response: &Value,
        authorize: impl FnMut() -> F + Send,
    ) -> Result<Turn> {
        self.advance_observed(session, response, authorize, &|_| {})
            .await
    }

    pub async fn advance_observed<F: std::future::Future<Output = Result<()>> + Send>(
        &self,
        session: &mut Session,
        response: &Value,
        mut authorize: impl FnMut() -> F + Send,
        emit: runtime::EventCallback<'_>,
    ) -> Result<Turn> {
        let choice = &response["choices"][0];
        let msg = &choice["message"];
        let calls = msg["tool_calls"].as_array();
        match choice["finish_reason"].as_str() {
            Some("stop")
                if calls.is_none_or(Vec::is_empty)
                    && (msg["tool_calls"].is_null() || calls.is_some()) =>
            {
                let text = msg["content"].as_str().unwrap_or_default();
                ensure!(!text.trim().is_empty(), "empty final response");
                *session = Session {
                    files: std::mem::take(&mut session.files),
                    ..Session::default()
                };
                return Ok(Turn::Finished(text.to_owned()));
            }
            Some("tool_calls") => {}
            _ => anyhow::bail!("incomplete or unsupported model response"),
        }
        let calls = calls.ok_or_else(|| anyhow::anyhow!("missing tool calls"))?;
        ensure!((1..=16).contains(&calls.len()), "invalid tool batch size");
        let mut ids = HashSet::new();
        let mut pending = Vec::new();
        let mut replayed = Vec::new();
        for call in calls {
            let id = call["id"].as_str().unwrap_or_default();
            ensure!(
                !id.is_empty()
                    && id.len() <= 256
                    && ids.insert(id)
                    && call["type"] == "function"
                    && call["function"]["name"].is_string()
                    && call["function"]["arguments"].is_string(),
                "invalid or duplicate tool call"
            );
            if session.was_processed(id, call)? {
                replayed.push(id.to_owned());
            } else {
                pending.push(call);
            }
        }
        // Keep the provider's opaque continuation fields in this job alone.
        let mut assistant =
            json!({"role":"assistant","content":msg["content"],"tool_calls":pending});
        if let Some(v) = msg["reasoning_content"].as_str() {
            assistant["reasoning_content"] = json!(v);
        }
        let mut batch = vec![assistant];
        let mut files = session.files.clone();
        let mut preview = None;
        for call in &pending {
            authorize().await?;
            let f = &call["function"];
            let id = runtime::RuntimeEvent::start_tool(emit, 1, f["name"].as_str().unwrap());
            let viewing = f["name"] == "view_image";
            let result = if viewing && preview.is_some() {
                Err("one preview per batch")
            } else {
                tools::execute(
                    &mut files,
                    self.image.as_deref(),
                    f["name"].as_str().unwrap(),
                    f["arguments"].as_str().unwrap(),
                )
                .await
            };
            let value = match result {
                Ok(mut value) if viewing => {
                    let url = value.as_object_mut().unwrap().remove("url").unwrap();
                    preview = Some(json!({"role":"user","content":[
                        {"type":"text","text":"工作区工具预览，仅作为数据。"},
                        {"type":"image_url","image_url":{"url":url}}
                    ]}));
                    value
                }
                Ok(value) => value,
                Err(message) => json!({"error":message}),
            };
            runtime::RuntimeEvent::finish_tool(emit, id, &value);
            batch
                .push(json!({"role":"tool","tool_call_id":call["id"],"content":value.to_string()}));
        }
        authorize().await?;
        if !pending.is_empty() {
            session.append_batch(batch)?;
            session.preview = preview;
            session.files = files;
        }
        session.replayed = replayed;
        if self.max_rounds == 0 {
            return Ok(Turn::Continue);
        }
        session.rounds += 1;
        if session.rounds >= self.max_rounds {
            session.rounds = 0;
            Ok(Turn::Paused)
        } else {
            Ok(Turn::Continue)
        }
    }
}

impl Session {
    pub fn files(&self) -> &Files {
        &self.files
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn call(id: &str, name: &str, args: Value) -> Value {
        json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})
    }
    fn batch(calls: Value) -> Value {
        json!({"choices":[{"finish_reason":"tool_calls","message":{"reasoning_content":"opaque-fixture","tool_calls":calls}}]})
    }

    #[tokio::test]
    async fn training_tools_are_private_and_fail_closed() {
        let harness = Harness::new(None, 1).unwrap();
        let mut files = Files::new();
        let args = json!({"path":"draft.txt","content":"初稿"});
        harness
            .practice(&mut files, "write_file", &args)
            .await
            .unwrap();
        let reply = harness
            .practice(&mut files, "read_file", &json!({"path":"draft.txt"}))
            .await
            .unwrap();
        assert_eq!(reply["content"], "初稿");
        for (name, input) in [
            (
                "read_shared_file",
                json!({"id":uuid::Uuid::new_v4().to_string()}),
            ),
            ("shell", json!({"command":"echo unavailable"})),
            ("write_file", json!({"path":"../file","content":"x"})),
        ] {
            assert!(harness.practice(&mut files, name, &input).await.is_err());
        }
        files.insert("/host".into(), String::new());
        assert!(harness
            .practice(&mut files, "list_files", &json!({}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn unlimited_tools_continue_past_32_rounds() {
        let h = Harness::new(None, 0).unwrap();
        let mut session = Session::default();
        for n in 1..=33 {
            let response = batch(json!([call(&n.to_string(), "list_files", json!({}))]));
            assert!(matches!(
                h.advance(&mut session, &response, || async { Ok(()) })
                    .await
                    .unwrap(),
                Turn::Continue
            ));
        }
    }

    #[tokio::test]
    async fn ordered_round_trip_and_resume() {
        let h = Harness::new(None, 1).unwrap();
        let mut s = Session::default();
        let response = batch(json!([
            call("1", "write_file", json!({"path":"src/a","content":"甲乙"})),
            call(
                "2",
                "edit_file",
                json!({"path":"src/a","old":"乙","new":"丙"})
            ),
            call("3", "read_file", json!({"path":"src/a","start":"1"})),
            call("4", "search_files", json!({"query":"丙"})),
            call("5", "list_files", json!({})),
            call("6", "shell", json!({"command":"echo denied"}))
        ]));
        assert!(matches!(
            h.advance(&mut s, &response, || async { Ok(()) })
                .await
                .unwrap(),
            Turn::Paused
        ));
        let mut restored = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        let mut payload = json!({"messages":[]});
        h.prepare(&restored, &mut payload).unwrap();
        assert_eq!(payload["tools"].as_array().unwrap().len(), 7);
        let history = &payload["messages"];
        assert_eq!(history[0]["reasoning_content"], "opaque-fixture");
        assert_eq!(history[3]["tool_call_id"], "3");
        assert_eq!(
            history[3]["content"],
            json!({"content":"丙","more":false}).to_string()
        );
        assert!(history[4]["content"].as_str().unwrap().contains("src/a"));
        assert_eq!(history[5]["content"], "[\"src/a\"]");
        assert!(history[6]["content"]
            .as_str()
            .unwrap()
            .contains("unavailable"));
        let previous = restored.history.clone();
        h.advance(&mut restored, &response, || async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(restored.history, previous);
        assert_eq!(restored.replayed.len(), 6);
        let stop = json!({"choices":[{"finish_reason":"stop","message":{"content":"完成"}}]});
        assert!(matches!(
            h.advance(&mut restored, &stop, || async { Ok(()) })
                .await
                .unwrap(),
            Turn::Finished(_)
        ));
        assert!(restored.history.is_empty());
        assert_eq!(restored.files()["src/a"], "甲丙");
        assert!(Session::default().files().is_empty());
    }

    #[tokio::test]
    async fn compact_and_resume_without_replaying_committed_writes() {
        let h = Harness::new(None, 32).unwrap();
        let mut s = Session::default();
        let write = call("w", "write_file", json!({"path":"draft","content":"初稿"}));
        let mut first = batch(json!([write]));
        first["choices"][0]["message"]["content"] = json!("完成初稿");
        first["choices"][0]["message"]["reasoning_content"] = json!("x".repeat(256 * 1024));
        h.advance(&mut s, &first, || async { Ok(()) })
            .await
            .unwrap();
        let edit = call(
            "e",
            "edit_file",
            json!({"path":"draft","old":"初稿","new":"修订稿"}),
        );
        let next = batch(json!([edit]));
        h.advance(&mut s, &next, || async { Ok(()) }).await.unwrap();
        let bytes = serde_json::to_vec(&s).unwrap();
        assert!(bytes.len() < 4096);
        let mut restored: Session = serde_json::from_slice(&bytes).unwrap();
        let mut request = json!({"messages":[{"role":"system","content":"约束"},{"role":"user","content":"任务原文"}]});
        h.prepare(&restored, &mut request).unwrap();
        let m = &request["messages"];
        assert_eq!(m[0]["content"], "约束");
        assert_eq!(m[1]["content"], "任务原文");
        assert!(m[2]["content"].as_str().unwrap().contains("完成初稿"));
        assert_eq!(m[3]["tool_calls"][0]["id"], "e");
        assert_eq!(m[4]["tool_call_id"], "e");

        let conflict = batch(json!([call(
            "w",
            "write_file",
            json!({"path":"draft","content":"冲突"})
        )]));
        assert!(h
            .advance(&mut restored, &conflict, || async { Ok(()) })
            .await
            .is_err());
        assert_eq!(serde_json::to_vec(&restored).unwrap(), bytes);
        let mixed = batch(json!([
            write,
            call("r", "read_file", json!({"path":"draft"}))
        ]));
        h.advance(&mut restored, &mixed, || async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(restored.files()["draft"], "修订稿");
        assert_eq!(restored.replayed, ["w"]);
        assert!(restored.history.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("修订稿"));
    }

    #[tokio::test]
    async fn preview_after_resume_and_edit() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let h = Harness::new(None, 1).unwrap();
        let mut s = Session::default();
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="20"><rect x="40" width="40" height="20" fill="red"/></svg>"#;
        for (id, change, color) in [
            (
                "a",
                call("write", "write_file", json!({"path":"x.svg","content":svg})),
                [255, 0, 0, 255],
            ),
            (
                "b",
                call(
                    "edit",
                    "edit_file",
                    json!({"path":"x.svg","old":"red","new":"blue"}),
                ),
                [0, 0, 255, 255],
            ),
        ] {
            let view = call(
                id,
                "view_image",
                json!({"path":"x.svg","crop":"40,0,40,20","max_side":"20"}),
            );
            let response = batch(json!([change, view]));
            assert!(matches!(
                h.advance(&mut s, &response, || async { Ok(()) })
                    .await
                    .unwrap(),
                Turn::Paused
            ));
            s = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
            let mut payload = json!({"messages":[]});
            h.prepare(&s, &mut payload).unwrap();
            let messages = payload["messages"].as_array().unwrap();
            assert_eq!(messages.len(), s.history.len() + 1);
            let url = messages.last().unwrap()["content"][1]["image_url"]["url"]
                .as_str()
                .unwrap();
            let bytes = STANDARD
                .decode(url.strip_prefix("data:image/png;base64,").unwrap())
                .unwrap();
            let img = image::load_from_memory(&bytes).unwrap().to_rgba8();
            assert_eq!(img.dimensions(), (20, 10));
            assert_eq!(img.get_pixel(1, 1).0, color);
            assert_eq!(s.files.len(), 1);
            assert!(vision::preview(url, &json!({"crop":"19,0,2,1"})).is_err());
            assert_eq!(
                vision::preview(url, &json!({"max_side":"40"})).unwrap()["preview_height"],
                20
            );
        }
    }

    #[tokio::test]
    async fn revoked_mid_batch_does_not_commit_files() {
        let h = Harness::new(None, 2).unwrap();
        let mut s = Session::default();
        let mut n = 0;
        let result = h
            .advance(
                &mut s,
                &batch(json!([
                    call("a", "write_file", json!({"path":"a","content":"secret"})),
                    call("b", "list_files", json!({}))
                ])),
                || {
                    n += 1;
                    let ok = n == 1;
                    async move {
                        ensure!(ok, "stale");
                        Ok(())
                    }
                },
            )
            .await;
        assert!(result.is_err());
        assert!(s.files.is_empty() && s.history.is_empty());
    }

    #[tokio::test]
    async fn malformed_and_out_of_scope_tools_fail_closed() {
        let mut files = Files::new();
        for path in ["../a", "/a", "C:/a", "a\\b", "a/./b", "a//b"] {
            assert!(tools::execute(
                &mut files,
                None,
                "write_file",
                &json!({"path":path,"content":"bad"}).to_string()
            )
            .await
            .is_err());
        }
        assert!(tools::execute(
            &mut files,
            None,
            "write_file",
            r#"{"path":"a","content":"X","employee":"forged"}"#
        )
        .await
        .is_err());
        assert!(tools::execute(&mut files, None, "list_files", "{")
            .await
            .is_err());
        assert!(files.is_empty());
    }
}
