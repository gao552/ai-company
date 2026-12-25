//! A child owns a single turn or one employee's two-turn study window. Dropping
//! the client closes its Job Object without touching other employees.
use super::*;
use crate::process_guard::ProcessTreeGuard;
use std::{collections::HashSet, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

pub(super) struct Client {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
    pub(super) study: bool,
    previous_usage: Option<Value>,
    _tree: ProcessTreeGuard,
    _child: Child,
}

/// An optional observation can recover from an unsuccessful model response.
/// Never apply this marker to a protocol, permission or isolation failure.
#[derive(Debug)]
pub(super) struct TurnFailed(&'static str);

impl std::fmt::Display for TurnFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TurnFailed {}

fn recoverable_service_error(error: &Value) -> bool {
    let info = &error["codexErrorInfo"];
    if error.is_null()
        || matches!(
            info.as_str(),
            Some(
                "contextWindowExceeded"
                    | "rateLimitExceeded"
                    | "flexUnavailable"
                    | "serverOverloaded"
                    | "internalServerError"
            )
        )
    {
        return true;
    }
    // Unknown errors, authorization failures and sandbox denials must stop
    // the turn even when the model was only asked for an optional observation.
    [
        "httpConnectionFailed",
        "responseStreamConnectionFailed",
        "responseStreamDisconnected",
        "responseTooManyFailedAttempts",
    ]
    .iter()
    .any(|&key| {
        info[key].is_object() && {
            let code = &info[key]["httpStatusCode"];
            code.is_null() || matches!(code.as_u64(), Some(408 | 429 | 500..=599))
        }
    })
}

struct TurnUsage {
    since: Instant,
    seen_totals: HashSet<u64>,
    reported: bool,
    input: u64,
    output: u64,
}

fn counts(usage: &Value) -> Option<(u64, u64)> {
    Some((
        usage["inputTokens"].as_u64()?,
        usage["outputTokens"].as_u64()?,
    ))
}

// On a continued thread the CLI may replay the prior counters under the
// new turn ID when no fresh usage was received. Compare only native resumes
// and consecutive calls within a private study window.
fn resumed_replay(
    access: &Access<'_>,
    study: bool,
    previous: Option<&Value>,
    current: &Value,
) -> bool {
    (matches!(access, Access::Native) || (study && matches!(access, Access::None)))
        && previous.is_some_and(|old| {
            old["threadId"] == current["threadId"]
                && old["turnId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty() && id != current["turnId"])
                && counts(&old["tokenUsage"]["total"]).is_some()
                && old["tokenUsage"]["total"] == current["tokenUsage"]["total"]
                && old["tokenUsage"]["last"] == current["tokenUsage"]["last"]
        })
}

impl TurnUsage {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            seen_totals: HashSet::new(),
            reported: false,
            input: 0,
            output: 0,
        }
    }

    fn observe(&mut self, usage: &Value, emit: EventCallback<'_>) {
        // A resumed thread's cumulative total includes previous turns. Use it
        // only to identify replays. Two real calls can have identical "last".
        let total = &usage["total"];
        let marker = counts(total)
            .and_then(|(input, output)| input.checked_add(output))
            .or_else(|| total["totalTokens"].as_u64());
        if marker.is_some_and(|n| n > 0 && !self.seen_totals.insert(n)) {
            return;
        }
        self.reported = true;
        let mut event = RuntimeStepUsage {
            step: 1,
            elapsed_ms: self.since.elapsed().as_millis(),
            usage_kind: Some("unreported"),
            ..Default::default()
        };
        self.since = Instant::now();
        let last = &usage["last"];
        if let Some((input, output)) = counts(last) {
            self.input = self.input.saturating_add(input);
            self.output = self.output.saturating_add(output);
            event.usage_kind = Some("codex");
            event.input_tokens = input;
            event.output_tokens = output;
            event.reasoning_tokens = last["reasoningOutputTokens"]
                .as_u64()
                .filter(|&n| n <= output);
            event.cache_read_tokens = last["cachedInputTokens"].as_u64().filter(|&n| n <= input);
        }
        // Keep reporting coverage per call, including missing vs explicit zero.
        emit(RuntimeEvent::StepUsage(event));
    }

    fn finish(
        mut self,
        turn: &Value,
        answer: String,
        emit: EventCallback<'_>,
    ) -> Result<RuntimeOutcome> {
        if !self.reported {
            self.observe(&Value::Null, emit);
        }
        match turn["status"].as_str() {
            Some("completed") if turn["error"].is_null() => {}
            Some("failed" | "interrupted") if recoverable_service_error(&turn["error"]) => {
                return Err(
                    TurnFailed("Codex 未完成本轮工作，请检查登录、模型可用性和沙箱设置").into(),
                )
            }
            _ => anyhow::bail!("Codex 未正常完成本轮，请检查协议、账号和隔离环境"),
        }
        ensure!(
            !answer.trim().is_empty(),
            TurnFailed("Codex 未返回最终答复")
        );
        Ok(RuntimeOutcome {
            text: answer,
            completed: true,
            input_tokens: self.input.try_into()?,
            output_tokens: self.output.try_into()?,
        })
    }
}

fn company_home(home: &Path, workspace: &Path) -> Result<PathBuf> {
    ensure!(
        home.is_absolute(),
        "请为隔离 Codex 指定独立的 RUNTIME_CODEX_HOME 绝对路径"
    );
    let dir = win_acl::normalize_dir_path(home)?;
    let config = dir.join("config.toml");
    ensure!(
        config.is_file() && !config.is_symlink(),
        "缺少公司独立的 Codex config.toml"
    );
    for user in ["USERPROFILE", "HOME"].iter().filter_map(env::var_os) {
        let personal = PathBuf::from(user).join(".codex");
        if personal.try_exists()? {
            let personal = win_acl::normalize_dir_path(&personal)?;
            win_acl::ensure_disjoint_dirs(&dir, &personal)?;
        }
    }
    win_acl::ensure_disjoint_dirs(&dir, &win_acl::normalize_dir_path(workspace)?)?;
    Ok(dir)
}

impl Client {
    #[cfg(windows)]
    pub(super) async fn close_probe(mut self) -> Result<()> {
        // Its working directory stays locked until the child has actually exited.
        self._child.kill().await?;
        self._tree.defuse();
        Ok(())
    }

    pub async fn start(
        runtime: &CodexRuntime,
        cwd: &Path,
        team: Option<&Path>,
        exec: bool,
    ) -> Result<Self> {
        Self::launch(runtime, cwd, team, exec, false).await
    }

    pub(super) async fn start_study(runtime: &CodexRuntime, cwd: &Path) -> Result<Self> {
        Self::launch(runtime, cwd, None, false, true).await
    }

    async fn launch(
        runtime: &CodexRuntime,
        cwd: &Path,
        team: Option<&Path>,
        exec: bool,
        study: bool,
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
        let home = env::var_os("RUNTIME_CODEX_HOME").filter(|v| !v.is_empty());
        if study || isolated::enabled() {
            ensure!(!exec && team.is_none(), "隔离公司不允许 Codex 启用宿主工具");
            let home = home.context("隔离公司需要独立 RUNTIME_CODEX_HOME")?;
            cmd.env(
                "CODEX_HOME",
                company_home(Path::new(&home), &runtime.workspace.workspace_root)?,
            )
            .args(["-c", "features.hooks=false"]);
        } else if let Some(home) = home {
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
            study,
            previous_usage: None,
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
                if !self.study
                    && matches!(method, "thread/resume" | "turn/start")
                    && msg["method"] == "thread/tokenUsage/updated"
                    && msg["params"]["threadId"] == params["threadId"]
                {
                    self.previous_usage = Some(msg["params"].take());
                }
                continue;
            }
            ensure!(
                msg.get("method").is_none() && msg["id"] == self.next_id,
                "Codex 请求了未经授权的操作"
            );
            // RPC errors can include prompts, paths or raw provider payloads.
            if method == "thread/start"
                && msg["error"]["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("native MXC is unavailable on this executor"))
            {
                anyhow::bail!("当前 Windows 执行环境无法使用原生 MXC 沙箱，已停止执行");
            }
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
        mut access: Access<'_>,
        emit: EventCallback<'_>,
    ) -> Result<RuntimeOutcome> {
        let mut tools = crate::runtime::NativeCalls::default();
        let mut usage = TurnUsage::new();
        let started_turn = self.request("turn/start", params).await?;
        let previous = self.previous_usage.take();
        let turn = started_turn["turn"]["id"]
            .as_str()
            .context("missing Codex turn id")?;
        let mut answer = String::new();
        loop {
            let msg = self.read().await?;
            let p = &msg["params"];
            let method = msg["method"].as_str().unwrap_or_default();
            if let Some(id) = msg.get("id") {
                ensure!(
                    method == "item/tool/call" && p["threadId"] == thread && p["turnId"] == turn,
                    "Codex 请求了未经授权的操作，已终止本轮"
                );
                let started = Instant::now();
                let result = access.call(p, emit).await?;
                // Exclude time in brokered tools, including independent vision.
                usage.since += started.elapsed();
                self.send(json!({"id":id,"result":result})).await?;
                continue;
            }
            if p["threadId"] != thread {
                continue;
            }
            if method == "turn/completed" && p["turn"]["id"] == turn {
                return usage.finish(&p["turn"], answer, emit);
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
                            matches!(access, Access::Native),
                            "Codex 隔离模式意外使用了内置工具"
                        );
                        tools.start(emit, 1, &item["id"], name);
                    }
                }
                "item/completed"
                    if item["type"] == "agentMessage"
                        && (item["phase"].is_null() || item["phase"] == "final_answer") =>
                {
                    answer = item["text"].as_str().unwrap_or_default().to_owned();
                }
                "item/completed" => tools.finish(emit, &item["id"], item),
                "thread/tokenUsage/updated"
                    if !resumed_replay(&access, self.study, previous.as_ref(), p) =>
                {
                    usage.observe(&p["tokenUsage"], emit);
                    if self.study {
                        self.previous_usage = Some(p.clone());
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn replay(
        updates: &[Value],
        status: &str,
        answer: &str,
    ) -> (Result<RuntimeOutcome>, Vec<RuntimeStepUsage>) {
        let records = Mutex::new(Vec::new());
        let emit = |e| {
            if let RuntimeEvent::StepUsage(u) = e {
                records.lock().unwrap().push(u);
            }
        };
        let mut usage = TurnUsage::new();
        for u in updates {
            usage.observe(u, &emit);
        }
        let result = usage.finish(&json!({"status":status}), answer.into(), &emit);
        (result, records.into_inner().unwrap())
    }

    #[test]
    fn cumulative_counters_identify_replays_but_never_enter_this_turns_cost() {
        let update = |total| {
            json!({
                "total":{"inputTokens":total,"outputTokens":540},
                "last":{"inputTokens":100,"cachedInputTokens":80,"outputTokens":9,"reasoningOutputTokens":4}
            })
        };
        let (result, events) = replay(
            &[update(9100), update(9100), update(9200), update(9100)],
            "completed",
            "ok",
        );
        let outcome = result.unwrap();
        assert_eq!((outcome.input_tokens, outcome.output_tokens), (200, 18));
        assert_eq!(events.len(), 2);
        for e in events {
            assert_eq!(e.usage_kind, Some("codex"));
            assert_eq!((e.input_tokens, e.cache_read_tokens), (100, Some(80)));
            assert_eq!((e.output_tokens, e.reasoning_tokens), (9, Some(4)));
        }
    }

    #[test]
    fn resume_and_study_filter_only_an_exact_replay_from_the_previous_turn() {
        let record = |thread, turn, total| {
            json!({
                "threadId":thread, "turnId":turn,
                "tokenUsage":{"last":{"inputTokens":1000,"outputTokens":3,"cachedInputTokens":256},
                              "total":{"inputTokens":total,"outputTokens":9}}
            })
        };
        let old = record("a", "one", 3000);
        let repeated = record("a", "two", 3000);
        for (access, study) in [(Access::Native, false), (Access::None, true)] {
            let is_replay = |curr: &Value| resumed_replay(&access, study, Some(&old), curr);
            assert!(is_replay(&repeated));
            assert!(!is_replay(&old));
            assert!(!is_replay(&record("a", "two", 4000)));
            assert!(!is_replay(&record("b", "two", 3000)));
            assert!(!resumed_replay(&access, study, None, &repeated));
        }
        assert!(!resumed_replay(&Access::None, false, Some(&old), &repeated));
    }

    #[test]
    fn missing_invalid_and_zero_cache_remain_distinct_across_equal_size_calls() {
        let last = json!({"inputTokens":12,"outputTokens":4});
        let update =
            |cache| json!({"last":{"inputTokens":12,"outputTokens":4,"cachedInputTokens":cache}});
        let (outcome, events) = replay(
            &[
                json!({"last":last}),
                update(0),
                update(0),
                update(13),
                update(9),
            ],
            "completed",
            "ok",
        );
        assert_eq!(outcome.unwrap().input_tokens, 60);
        assert_eq!(
            events
                .iter()
                .map(|u| u.cache_read_tokens)
                .collect::<Vec<_>>(),
            [None, Some(0), Some(0), None, Some(9)]
        );
        assert!(events.iter().all(|u| u.reasoning_tokens.is_none()));
    }

    #[test]
    fn no_receipt_or_only_thread_total_is_unreported() {
        for updates in [
            vec![],
            vec![json!({"total":{"inputTokens":123,"outputTokens":45}})],
        ] {
            let (outcome, events) = replay(&updates, "completed", "ok");
            assert_eq!(outcome.unwrap().input_tokens, 0);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].usage_kind, Some("unreported"));
            assert_eq!(events[0].cache_read_tokens, None);
        }
    }

    #[test]
    fn failed_observation_keeps_reported_usage_and_protocol_errors_propagate() {
        let updates = [json!({"last":{"inputTokens":40,"outputTokens":3}})];
        for status in ["failed", "interrupted", "completed"] {
            let (result, events) = replay(&updates, status, "");
            assert!(result.unwrap_err().is::<TurnFailed>());
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].input_tokens, 40);
        }
        assert!(!replay(&updates, "unknown", "")
            .0
            .unwrap_err()
            .is::<TurnFailed>());
    }

    #[test]
    fn only_known_service_errors_can_fall_back_from_an_observation() {
        let recoverable = |info: Value| {
            let turn = json!({"status":"failed","error":{"codexErrorInfo":info}});
            TurnUsage::new()
                .finish(&turn, String::new(), &|_| {})
                .unwrap_err()
                .is::<TurnFailed>()
        };
        assert!(recoverable(json!("serverOverloaded")));
        assert!(recoverable(
            json!({"httpConnectionFailed":{"httpStatusCode":503}})
        ));
        assert!(!recoverable(
            json!({"httpConnectionFailed":{"httpStatusCode":403}})
        ));
        for info in ["sandboxError", "unauthorized", "badRequest", "other"] {
            assert!(!recoverable(json!(info)));
        }
    }
}
