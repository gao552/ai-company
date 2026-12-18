//! Reusable persistent Agent Client Protocol (ACP) stdio JSON-RPC client.
//!
//! Shared across ACP-capable local harnesses:
//! - DeepSeek Harness (`dsh --profile acp`)
//! - Antigravity (`agy acp --stdio`)
//! - Gemini CLI (`gemini --experimental-acp`)
//!
//! Uses a warm checkout pool (`AcpPool`): idle connections are reused with
//! ~0 ms startup latency (ideal for strictly serial meeting turns), while
//! concurrent jobs spawn additional isolated workers up to `max_idle` and
//! dropped/cancelled futures cleanly kill only their own worker process tree.
use crate::runtime::RuntimeImage;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

#[derive(Clone, Debug)]
pub struct AcpLaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub allow_permissions: bool,
    pub reasoning_effort: Option<String>,
    pub step_timeout: Duration,
}

#[derive(Clone, Debug)]
pub struct AcpPromptResult {
    pub text: String,
    pub completed: bool,
    pub stop_reason: String,
    pub context_used: Option<u64>,
}

struct ProcessTreeGuard {
    pid: Option<u32>,
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_process_tree(pid);
        }
    }
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

#[cfg(not(windows))]
fn kill_process_tree(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub struct AcpConn {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    allow_permissions: bool,
    step_timeout: Duration,
    _guard: ProcessTreeGuard,
}

impl AcpConn {
    pub async fn spawn(spec: &AcpLaunchSpec) -> Result<Self> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for key in &spec.env_remove {
            cmd.env_remove(key);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ACP server {}", spec.program.display()))?;
        let guard = ProcessTreeGuard { pid: child.id() };
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("missing ACP stdin pipe"))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("missing ACP stdout pipe"))?,
        );

        let mut conn = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            allow_permissions: spec.allow_permissions,
            step_timeout: spec.step_timeout,
            _guard: guard,
        };

        let init_timeout = Duration::from_secs(45).min(spec.step_timeout);
        let init_params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {}
        });
        let _ = timeout(
            init_timeout,
            conn.request("initialize", init_params, |_| {}),
        )
        .await
        .map_err(|_| anyhow!("ACP initialize timed out"))??;
        Ok(conn)
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn write_json(&mut self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_string(msg)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn handle_server_request(
        &mut self,
        req_id: &Value,
        method: &str,
        params: &Value,
    ) -> Result<()> {
        if method == "session/request_permission" {
            let preferred_kind = if self.allow_permissions {
                "allow_once"
            } else {
                "reject_once"
            };
            let option_id = params["options"]
                .as_array()
                .and_then(|opts| {
                    opts.iter()
                        .find(|o| o["kind"].as_str() == Some(preferred_kind))
                        .or_else(|| opts.last())
                        .and_then(|o| o["optionId"].as_str())
                })
                .unwrap_or(if self.allow_permissions {
                    "allow-once"
                } else {
                    "reject-once"
                });
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "outcome": {
                        "outcome": "selected",
                        "optionId": option_id
                    }
                }
            });
            self.write_json(&reply).await?;
        } else {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": format!("unsupported client method: {method}")
                }
            });
            self.write_json(&reply).await?;
        }
        Ok(())
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        mut on_notification: impl FnMut(&Value),
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await?;

        let mut line = String::new();
        loop {
            line.clear();
            let read = timeout(self.step_timeout, self.stdout.read_line(&mut line))
                .await
                .map_err(|_| anyhow!("ACP step idle timeout waiting for {method}"))??;
            if read == 0 {
                bail!("ACP server closed stdout while waiting for {method}");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(resp_id) = msg.get("id") {
                if let Some(req_method) = msg["method"].as_str() {
                    self.handle_server_request(resp_id, req_method, &msg["params"])
                        .await?;
                    continue;
                }
                if resp_id.as_u64() == Some(id) {
                    if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                        bail!("ACP {method} error: {err}");
                    }
                    return Ok(msg["result"].clone());
                }
                continue;
            }
            on_notification(&msg);
        }
    }

    async fn apply_reasoning_effort(
        &mut self,
        session_id: &str,
        config_options: &Value,
        effort: Option<&str>,
    ) -> Result<()> {
        let Some(effort) = effort.filter(|s| !s.trim().is_empty()) else {
            return Ok(());
        };
        let Some(opts) = config_options.as_array() else {
            return Ok(());
        };
        let target = opts.iter().find(|opt| {
            opt["category"].as_str() == Some("thought_level")
                || opt["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case("reasoning_effort"))
        });
        let Some(config_id) = target.and_then(|o| o["id"].as_str()) else {
            return Ok(());
        };
        let supported = target
            .and_then(|o| o["options"].as_array())
            .is_none_or(|choices| choices.iter().any(|c| c["value"].as_str() == Some(effort)));
        if !supported {
            return Ok(());
        }
        let _ = self
            .request(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": effort
                }),
                |_| {},
            )
            .await?;
        Ok(())
    }

    pub async fn new_session(&mut self, cwd: &Path, effort: Option<&str>) -> Result<String> {
        let result = self
            .request(
                "session/new",
                json!({
                    "cwd": cwd.to_string_lossy(),
                    "mcpServers": []
                }),
                |_| {},
            )
            .await?;
        let session_id = result["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("ACP session/new missing sessionId"))?
            .to_owned();
        self.apply_reasoning_effort(&session_id, &result["configOptions"], effort)
            .await?;
        Ok(session_id)
    }

    pub async fn resume_session(
        &mut self,
        session_id: &str,
        cwd: &Path,
        effort: Option<&str>,
    ) -> Result<String> {
        let result = self
            .request(
                "session/resume",
                json!({
                    "sessionId": session_id,
                    "cwd": cwd.to_string_lossy(),
                    "mcpServers": []
                }),
                |_| {},
            )
            .await?;
        let sid = result["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(session_id)
            .to_owned();
        self.apply_reasoning_effort(&sid, &result["configOptions"], effort)
            .await?;
        Ok(sid)
    }

    pub async fn prompt(
        &mut self,
        session_id: &str,
        text: &str,
        images: &[RuntimeImage],
        mut on_tool: impl FnMut(String),
    ) -> Result<AcpPromptResult> {
        let mut blocks = vec![json!({"type": "text", "text": text})];
        for img in images {
            blocks.push(json!({
                "type": "image",
                "mimeType": img.mime_type,
                "data": img.base64_data
            }));
        }
        let mut output_text = String::new();
        let mut context_used = None;
        let result = self
            .request(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "prompt": blocks
                }),
                |msg| {
                    if msg["method"].as_str() != Some("session/update") {
                        return;
                    }
                    let update = &msg["params"]["update"];
                    match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => {
                            if let Some(chunk) = update["content"]["text"].as_str() {
                                output_text.push_str(chunk);
                            }
                        }
                        Some("tool_call") => {
                            let name = update["title"]
                                .as_str()
                                .or_else(|| update["kind"].as_str())
                                .unwrap_or("tool");
                            on_tool(name.to_owned());
                        }
                        Some("usage_update") => {
                            if let Some(used) = update["used"].as_u64() {
                                context_used = Some(used);
                            }
                        }
                        _ => {}
                    }
                },
            )
            .await?;

        let stop_reason = result["stopReason"].as_str().unwrap_or_default().to_owned();
        let completed = stop_reason == "end_turn";
        Ok(AcpPromptResult {
            text: output_text,
            completed,
            stop_reason,
            context_used,
        })
    }

    pub async fn close_session(&mut self, session_id: &str) {
        let _ = timeout(
            Duration::from_secs(5),
            self.request("session/close", json!({"sessionId": session_id}), |_| {}),
        )
        .await;
    }
}

/// Checkout pool of warm persistent ACP connections sharing one `AcpLaunchSpec`.
pub struct AcpPool {
    spec: AcpLaunchSpec,
    max_idle: usize,
    idle: Mutex<Vec<AcpConn>>,
}

impl AcpPool {
    pub fn new(spec: AcpLaunchSpec, max_idle: usize) -> Self {
        Self {
            spec,
            max_idle: max_idle.max(1),
            idle: Mutex::new(Vec::new()),
        }
    }

    pub async fn checkout(&self) -> Result<AcpConn> {
        {
            let mut guard = self.idle.lock().await;
            while let Some(mut conn) = guard.pop() {
                if conn.is_alive() {
                    return Ok(conn);
                }
            }
        }
        AcpConn::spawn(&self.spec).await
    }

    pub async fn checkin(&self, mut conn: AcpConn) {
        if !conn.is_alive() {
            return;
        }
        let mut guard = self.idle.lock().await;
        if guard.len() < self.max_idle {
            guard.push(conn);
        }
    }

    pub fn reasoning_effort(&self) -> Option<&str> {
        self.spec.reasoning_effort.as_deref()
    }
}
