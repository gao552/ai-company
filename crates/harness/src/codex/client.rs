//! A single child owns exactly one turn. Dropping a scheduled turn closes its
//! Job Object, including command processes, without touching other employees.
use super::*;
use crate::process_guard::ProcessTreeGuard;
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

pub(super) struct Client {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
    _tree: ProcessTreeGuard,
    _child: Child,
}

impl Client {
    pub async fn start(
        runtime: &CodexRuntime,
        cwd: &Path,
        team: Option<&Path>,
        exec: bool,
    ) -> Result<Self> {
        let mut cmd = Command::new(&runtime.exe);
        cmd.args(["app-server", "--stdio"])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env_clear();
        // Do not pass company database, gateway or scheduler secrets to Codex.
        for key in [
            "PATH",
            "PATHEXT",
            "USERPROFILE",
            "USERNAME",
            "LOCALAPPDATA",
            "APPDATA",
            "PROGRAMDATA",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
            "SYSTEMROOT",
            "WINDIR",
            "COMSPEC",
            "SYSTEMDRIVE",
            "HOME",
            "LANG",
            "LC_ALL",
            "TERM",
            "TMP",
            "TEMP",
            "TMPDIR",
            "CODEX_HOME",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
            "ALL_PROXY",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ] {
            if let Some(v) = env::var_os(key) {
                cmd.env(key, v);
            }
        }
        if let Some(home) = env::var_os("RUNTIME_CODEX_HOME").filter(|v| !v.is_empty()) {
            cmd.env("CODEX_HOME", home);
        }
        for setting in [
            // A lab workspace may be nested inside the host application repo.
            // Never collect instructions or configuration from its ancestors.
            "project_root_markers=[]",
            "features.apps=false",
            "features.plugins=false",
            "features.memories=false",
            "features.multi_agent=false",
            "features.multi_agent_v2=false",
            "web_search=disabled",
            "check_for_update_on_startup=false",
        ] {
            cmd.args(["-c", setting]);
        }
        if exec {
            // Only grant the department/group path resolved by the company.
            // An inherited DSH permission preset cannot expand these roots.
            let roots = match team {
                Some(dir) => format!("workspace_roots={{{}=true}},", serde_json::to_string(dir)?),
                None => String::new(),
            };
            let profile = format!(
                r#"permissions.ai_company={{{roots}filesystem={{":minimal"="read",":workspace_roots"={{"."="write",".git"="read",".codex"="read",".agents"="read","_inputs"="read","_shared"="read"}}}},network={{enabled=false}}}}"#
            );
            cmd.args(["-c", "default_permissions=ai_company", "-c", &profile]);
            #[cfg(windows)]
            cmd.args(["-c", "windows.sandbox=mxc"]);
        }
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd
            .spawn()
            .context("无法启动 Codex，请检查 RUNTIME_CODEX_EXE")?;
        let tree = ProcessTreeGuard::attach(child.id());
        let mut client = Self {
            input: child.stdin.take().context("missing Codex stdin")?,
            output: BufReader::new(child.stdout.take().context("missing Codex stdout")?),
            next_id: 0,
            _child: child,
            _tree: tree,
        };
        client
            .request(
                "initialize",
                json!({
                    "clientInfo":{"name":"ai_company","version":env!("CARGO_PKG_VERSION")},
                    "capabilities":{"experimentalApi":true}
                }),
            )
            .await?;
        client
            .send(json!({"method":"initialized","params":{}}))
            .await?;
        Ok(client)
    }

    async fn send(&mut self, data: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&data)?;
        bytes.push(b'\n');
        self.input.write_all(&bytes).await?;
        self.input.flush().await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        let mut buf = Vec::new();
        (&mut self.output)
            .take(32 * 1024 * 1024)
            .read_until(b'\n', &mut buf)
            .await?;
        ensure!(
            buf.last() == Some(&b'\n'),
            "Codex 通信中断或消息过大，请检查版本、登录和本地配置"
        );
        serde_json::from_slice(&buf).context("invalid Codex app-server response")
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        self.send(json!({"id":self.next_id,"method":method,"params":params}))
            .await?;
        loop {
            let mut msg = self.read().await?;
            if msg.get("id").is_none() {
                continue;
            }
            ensure!(
                msg.get("method").is_none() && msg["id"] == self.next_id,
                "Codex 请求了未经授权的操作"
            );
            // RPC errors can include prompts, paths or raw provider payloads.
            ensure!(
                msg.get("result").is_some(),
                "Codex {method} 失败（{}），请检查版本、账号与权限配置",
                msg["error"]["code"]
            );
            return Ok(msg["result"].take());
        }
    }

    pub async fn turn(
        &mut self,
        thread: &str,
        params: Value,
        req: &RuntimeRequest<'_>,
        emit: EventCallback<'_>,
    ) -> Result<RuntimeOutcome> {
        let started = Instant::now();
        let started_turn = self.request("turn/start", params).await?;
        let turn = started_turn["turn"]["id"]
            .as_str()
            .context("missing Codex turn id")?;
        let mut answer = String::new();
        let mut usage = RuntimeStepUsage {
            step: 1,
            ..Default::default()
        };
        loop {
            let msg = self.read().await?;
            let p = &msg["params"];
            let method = msg["method"].as_str().unwrap_or_default();
            if let Some(id) = msg.get("id") {
                ensure!(
                    method == "item/tool/call"
                        && p["threadId"] == thread
                        && p["turnId"] == turn
                        && req.tier == CapabilityTier::ReadOnlyInspect
                        && p["tool"] == "read_evidence",
                    "Codex 请求了未经授权的操作，已终止本轮"
                );
                emit(RuntimeEvent::ToolCall {
                    step: 1,
                    tool: "read_evidence".into(),
                });
                let result = match evidence(req.workspace_dir, &p["arguments"]) {
                    Ok(content) => json!({"success":true,"contentItems":[content]}),
                    Err(_) => {
                        json!({"success":false,"contentItems":[{"type":"inputText","text":"该文件不可读或超出快照限制"}]})
                    }
                };
                self.send(json!({"id":id,"result":result})).await?;
                continue;
            }
            if p["threadId"] != thread {
                continue;
            }
            if method == "turn/completed" && p["turn"]["id"] == turn {
                ensure!(
                    p["turn"]["status"] == "completed",
                    "Codex 未完成本轮工作，请检查登录、模型可用性和沙箱设置"
                );
                break;
            }
            if p["turnId"] != turn {
                continue;
            }
            let item = &p["item"];
            match method {
                "item/started" => {
                    if let Some(
                        name @ ("commandExecution"
                        | "fileChange"
                        | "imageView"
                        | "mcpToolCall"
                        | "webSearch"
                        | "collabAgentToolCall"),
                    ) = item["type"].as_str()
                    {
                        ensure!(
                            req.tier == CapabilityTier::WorkspaceExec,
                            "Codex 隔离模式意外使用了内置工具"
                        );
                        emit(RuntimeEvent::ToolCall {
                            step: 1,
                            tool: name.into(),
                        });
                    }
                }
                "item/completed"
                    if item["type"] == "agentMessage"
                        && (item["phase"].is_null() || item["phase"] == "final_answer") =>
                {
                    answer = item["text"].as_str().unwrap_or_default().to_owned();
                }
                "thread/tokenUsage/updated" => {
                    let last = &p["tokenUsage"]["last"];
                    usage.input_tokens += last["inputTokens"].as_u64().unwrap_or_default();
                    usage.output_tokens += last["outputTokens"].as_u64().unwrap_or_default();
                    for (field, key) in [
                        (&mut usage.reasoning_tokens, "reasoningOutputTokens"),
                        (&mut usage.cache_read_tokens, "cachedInputTokens"),
                    ] {
                        if let Some(n) = last[key].as_u64() {
                            *field.get_or_insert(0) += n;
                        }
                    }
                }
                _ => {}
            }
        }
        ensure!(!answer.trim().is_empty(), "Codex 未返回最终答复");
        usage.elapsed_ms = started.elapsed().as_millis();
        let outcome = RuntimeOutcome {
            text: answer,
            completed: true,
            input_tokens: usage.input_tokens.try_into()?,
            output_tokens: usage.output_tokens.try_into()?,
        };
        emit(RuntimeEvent::StepUsage(usage));
        Ok(outcome)
    }
}
