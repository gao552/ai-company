//! Local DeepSeek Harness (DSH Desktop / `@deepseek-ai/dsh`) headless driver.
//!
//! Spawns the locally installed DSH Desktop runtime in Node mode
//! (`ELECTRON_RUN_AS_NODE=1`) with `--profile headless --json`, an isolated
//! per-job `DSH_HOME`, and an isolated workspace directory outside the repo.
use crate::Files;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

const MAX_COLLECTED_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_COLLECTED_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_COLLECTED_FILES: usize = 128;

#[derive(Clone, Debug)]
pub struct DshConfig {
    pub exe: PathBuf,
    pub bin_js_url: String,
    pub workspace_root: PathBuf,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: String,
    pub step_timeout: Duration,
    pub total_timeout: Duration,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DshSession {
    #[serde(default = "default_backend")]
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsh_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsh_home_dir: Option<String>,
    #[serde(default)]
    pub files: Files,
}

fn default_backend() -> String {
    "dsh".into()
}

#[derive(Clone, Debug, Default)]
pub struct DshStepUsage {
    pub step: u64,
    pub elapsed_ms: u128,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
}

#[derive(Clone, Debug)]
pub enum DshEvent {
    ToolCall { step: u64, tool: String },
    StepUsage(DshStepUsage),
}

#[derive(Clone, Debug)]
pub struct DshRunOutput {
    pub text: String,
    pub completed: bool,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

#[derive(Clone, Debug)]
pub struct SharedFile {
    pub name: String,
    pub content: String,
}

#[derive(Clone, Copy, Debug)]
pub struct DshRunRequest<'a> {
    pub job_id: &'a str,
    pub system_prompt: &'a str,
    pub user_prompt: &'a str,
    pub followup_prompt: Option<&'a str>,
    pub shared_files: &'a [SharedFile],
}

pub struct DshHarness {
    config: DshConfig,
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

pub fn openai_base_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/chat/completions")
        .unwrap_or(trimmed)
        .to_owned()
}

pub fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 16);
    if raw.starts_with('/') {
        encoded.push_str("file://");
    } else {
        encoded.push_str("file:///");
    }
    for byte in raw.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                encoded.push(*byte as char);
            }
            other => {
                encoded.push_str(&format!("%{other:02X}"));
            }
        }
    }
    encoded
}

fn parse_node_cmd_exe(content: &str) -> Option<PathBuf> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('"') {
            if let Some(end) = rest.find('"') {
                let candidate = PathBuf::from(&rest[..end]);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn discover_dsh_executable() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("RUNTIME_DSH_EXE") {
        let p = PathBuf::from(explicit.trim());
        if !explicit.trim().is_empty() && p.is_file() {
            return Some(p);
        }
    }
    if let Ok(appdata) = env::var("APPDATA") {
        let node_cmd = PathBuf::from(appdata)
            .join("dsh-desktop")
            .join("harness")
            .join(".desktop-bin")
            .join("node.cmd");
        if let Ok(text) = fs::read_to_string(&node_cmd) {
            if let Some(found) = parse_node_cmd_exe(&text) {
                return Some(found);
            }
        }
    }
    if let Ok(local) = env::var("LOCALAPPDATA") {
        let candidate = PathBuf::from(local)
            .join("Programs")
            .join("DSH Desktop")
            .join("DSH Desktop.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_bin_js_url(exe: &Path) -> Result<String> {
    if let Ok(explicit) = env::var("RUNTIME_DSH_BIN_JS") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with("file://") {
                return Ok(trimmed.to_owned());
            }
            return Ok(path_to_file_url(Path::new(trimmed)));
        }
    }
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("invalid DSH executable path"))?;
    let unpacked = dir
        .join("resources")
        .join("app")
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh")
        .join("lib")
        .join("bin.js");
    if unpacked.is_file() {
        return Ok(path_to_file_url(&unpacked));
    }
    let asar = dir.join("resources").join("app.asar");
    ensure!(
        asar.is_file(),
        "DSH Desktop resources/app.asar not found next to {}",
        exe.display()
    );
    let inside = asar
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh")
        .join("lib")
        .join("bin.js");
    Ok(path_to_file_url(&inside))
}

impl DshHarness {
    pub fn from_env(
        endpoint: &str,
        model: String,
        api_key: Option<String>,
        effort: Option<String>,
        step_timeout: Duration,
    ) -> Result<Self> {
        let exe = discover_dsh_executable().ok_or_else(|| {
            anyhow!(
                "local DSH Desktop installation not found; install DSH Desktop or set RUNTIME_DSH_EXE"
            )
        })?;
        let bin_js_url = resolve_bin_js_url(&exe)?;
        let workspace_root = env::var("RUNTIME_DSH_WORKSPACE_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| env::temp_dir().join("ai-company-dsh"));
        let permission_mode = env::var("RUNTIME_DSH_PERMISSION_MODE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "workspace-write".into());
        ensure!(
            matches!(
                permission_mode.as_str(),
                "read-only" | "workspace-write" | "danger-full-access"
            ),
            "invalid RUNTIME_DSH_PERMISSION_MODE: {permission_mode}"
        );
        let total_secs: u64 = env::var("RUNTIME_DSH_TIMEOUT_SECONDS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.parse())
            .transpose()
            .context("invalid RUNTIME_DSH_TIMEOUT_SECONDS")?
            .unwrap_or_else(|| step_timeout.as_secs().max(1800));
        ensure!(
            total_secs > 0,
            "RUNTIME_DSH_TIMEOUT_SECONDS must be positive"
        );
        Self::new(DshConfig {
            exe,
            bin_js_url,
            workspace_root,
            base_url: openai_base_url(endpoint),
            model,
            api_key,
            effort,
            permission_mode,
            step_timeout,
            total_timeout: Duration::from_secs(total_secs),
        })
    }

    pub fn new(config: DshConfig) -> Result<Self> {
        ensure!(config.exe.is_file(), "DSH executable not found");
        ensure!(!config.model.trim().is_empty(), "empty model");
        ensure!(!config.base_url.trim().is_empty(), "empty base_url");
        Ok(Self { config })
    }

    pub fn config(&self) -> &DshConfig {
        &self.config
    }

    fn build_patch_yaml(&self) -> Result<String> {
        let model_json = serde_json::to_string(&self.config.model)?;
        let mut model_block = format!(
            "              - id: {model_json}\n                name: {model_json}\n                contextWindow: 475000\n                maxTokens: 131000\n                input:\n                  - text\n                  - image\n"
        );
        let mut default_model_block = format!(
            "- id: agent-default-model\n  config:\n    provider: runtime\n    model: {model_json}\n"
        );
        if let Some(effort) = &self.config.effort {
            let effort_json = serde_json::to_string(effort)?;
            model_block.push_str(&format!(
                "                reasoningEfforts:\n                  {effort_json}: {effort_json}\n"
            ));
            default_model_block.push_str(&format!("    reasoningEffort: {effort_json}\n"));
        }
        Ok(format!(
            concat!(
                "- id: llm-deepseek\n",
                "  disabled: true\n",
                "- id: llm-deepseek-account\n",
                "  disabled: true\n",
                "- id: session-title-llm\n",
                "  disabled: true\n",
                "- insert:\n",
                "    - id: llm-pi-ai\n",
                "      name: '@deepseek-ai/dsh-llm-pi-ai'\n",
                "      config:\n",
                "        providers:\n",
                "          runtime:\n",
                "            displayName: runtime\n",
                "            apiKeyEnv: DSH_RUNTIME_API_KEY\n",
                "            api: openai-completions\n",
                "            baseURL: !!js process.env.DSH_RUNTIME_BASE_URL\n",
                "            models:\n",
                "{model_block}",
                "{default_model_block}"
            ),
            model_block = model_block,
            default_model_block = default_model_block
        ))
    }

    pub async fn run(
        &self,
        session: &mut DshSession,
        req: DshRunRequest<'_>,
        mut on_event: impl FnMut(DshEvent),
    ) -> Result<DshRunOutput> {
        let short_id: String = req
            .job_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect();
        let base_dir = self.config.workspace_root.join(if short_id.is_empty() {
            "job"
        } else {
            &short_id
        });
        let ws_dir = session
            .workspace_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| base_dir.join("w"));
        let dsh_home_dir = session
            .dsh_home_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| base_dir.join("h"));
        let tmp_dir = ws_dir.join("_tmp");
        fs::create_dir_all(&ws_dir).context("create DSH workspace directory")?;
        fs::create_dir_all(&tmp_dir).context("create DSH workspace temp directory")?;
        fs::create_dir_all(&dsh_home_dir).context("create DSH home directory")?;
        session.backend = default_backend();
        session.workspace_dir = Some(ws_dir.to_string_lossy().into_owned());
        session.dsh_home_dir = Some(dsh_home_dir.to_string_lossy().into_owned());

        // Restore any previously stored workspace files if the directory is empty.
        if session.dsh_session_id.is_none() && !session.files.is_empty() {
            for (rel, content) in &session.files {
                if let Some(target) = safe_join(&ws_dir, rel) {
                    if let Some(parent) = target.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::write(&target, content);
                }
            }
        }

        // Materialize authorized shared files into `_shared/` (read-only reference).
        let shared_dir = ws_dir.join("_shared");
        if shared_dir.exists() {
            let _ = fs::remove_dir_all(&shared_dir);
        }
        let mut shared_names = Vec::new();
        if !req.shared_files.is_empty() {
            fs::create_dir_all(&shared_dir).context("create _shared directory")?;
            for (idx, sf) in req.shared_files.iter().enumerate() {
                let safe_name = sanitize_shared_name(&sf.name, idx);
                fs::write(shared_dir.join(&safe_name), &sf.content)
                    .context("write shared input file")?;
                shared_names.push(format!("_shared/{safe_name}"));
            }
        }

        let patch_path = base_dir.join("runtime.patch.yml");
        fs::write(&patch_path, self.build_patch_yaml()?).context("write DSH runtime patch")?;

        let resuming = session.dsh_session_id.is_some();
        let prompt = if let (true, Some(follow)) = (resuming, req.followup_prompt) {
            follow.to_owned()
        } else {
            let mut full = String::new();
            if !req.system_prompt.trim().is_empty() {
                full.push_str(req.system_prompt.trim());
                full.push_str("\n\n");
            }
            full.push_str(req.user_prompt.trim());
            if !shared_names.is_empty() {
                full.push_str("\n\n当前任务已授权的只读共享参考文件位于工作目录：");
                full.push_str(&shared_names.join("、"));
            }
            full.push_str(
                "\n\n运行约定：\n\
                 1. 在当前工作目录内完成文件产出与自检；临时文件、渲染中间产物及浏览器临时目录请写入工作区内的 `_tmp/`（已设为 `TEMP`/`TMP`），不要写系统目录。\n\
                 2. 需要查看渲染图或视觉自检时，请在同一轮并行调用 `read_image` 一次查看整图与各关键局部，或先将多张局部裁图拼为一张网格对比图后单次查看；先汇总本轮发现的全部问题再集中修改，避免逐张串行看图或每改一处就重复渲染看图。\n\
                 3. 最终回复请严格按上述要求返回纯 JSON（不要使用 Markdown 代码块包裹）。",
            );
            full
        };

        let mut argv = vec![
            "node".to_owned(),
            "dsh".to_owned(),
            "--profile".to_owned(),
            "headless".to_owned(),
            "--patch".to_owned(),
            patch_path.to_string_lossy().into_owned(),
            "--json".to_owned(),
            "--permission-mode".to_owned(),
            self.config.permission_mode.clone(),
            "--approval-policy".to_owned(),
            "never".to_owned(),
        ];
        if let Some(sid) = &session.dsh_session_id {
            argv.push("--session-id".to_owned());
            argv.push(sid.clone());
        }
        argv.push("-".to_owned());

        let bootstrap = format!(
            "process.argv = {}; const {{ runCli }} = await import({}); await runCli();",
            serde_json::to_string(&argv)?,
            serde_json::to_string(&self.config.bin_js_url)?
        );

        let mut cmd = Command::new(&self.config.exe);
        cmd.args(["--input-type=module", "-e", &bootstrap])
            .current_dir(&ws_dir)
            .env("ELECTRON_RUN_AS_NODE", "1")
            .env("DSH_HOME", &dsh_home_dir)
            .env("TEMP", &tmp_dir)
            .env("TMP", &tmp_dir)
            .env("TMPDIR", &tmp_dir)
            .env("DSH_RUNTIME_BASE_URL", &self.config.base_url)
            .env(
                "DSH_RUNTIME_API_KEY",
                self.config.api_key.as_deref().unwrap_or("unused"),
            )
            .env_remove("HHH_API_KEY")
            .env_remove("DEEPSEEK_API_KEY")
            .env_remove("DEEPSEEK_BASE_URL")
            .env_remove("DATABASE_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn DSH executable {}",
                self.config.exe.display()
            )
        })?;
        let mut guard = ProcessTreeGuard { pid: child.id() };

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(prompt.as_bytes()).await?;
            stdin.shutdown().await?;
        }

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("missing DSH stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("missing DSH stderr pipe"))?;

        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.take(64 * 1024).read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });

        let mut lines = BufReader::new(stdout).lines();
        let mut final_text = String::new();
        let mut completed = false;
        let mut total_input: i64 = 0;
        let mut total_output: i64 = 0;
        let mut current_step: u64 = 1;
        let mut step_started = Instant::now();
        let mut error_message: Option<String> = None;

        while let Some(line) = timeout(self.config.step_timeout, lines.next_line())
            .await
            .map_err(|_| anyhow!("DSH step idle timeout after {:?}", self.config.step_timeout))??
        {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            match ev["type"].as_str() {
                Some("session") => {
                    if let Some(sid) = ev["sessionId"].as_str().filter(|s| !s.is_empty()) {
                        session.dsh_session_id = Some(sid.to_owned());
                    }
                }
                Some("status") => match ev["phase"].as_str() {
                    Some("step_start") => {
                        current_step = ev["step"].as_u64().unwrap_or(current_step);
                        step_started = Instant::now();
                    }
                    Some("step_end") => {
                        let step_num = ev["step"].as_u64().unwrap_or(current_step);
                        let usage = &ev["usage"];
                        if usage.is_object() {
                            let input = usage["inputTokens"].as_u64().unwrap_or(0);
                            let output = usage["outputTokens"].as_u64().unwrap_or(0);
                            let cache_read = usage["cacheReadTokens"].as_u64();
                            let reasoning = usage["reasoningTokens"].as_u64();
                            total_input += input as i64;
                            total_output += output as i64;
                            on_event(DshEvent::StepUsage(DshStepUsage {
                                step: step_num,
                                elapsed_ms: step_started.elapsed().as_millis(),
                                input_tokens: input,
                                output_tokens: output,
                                reasoning_tokens: reasoning,
                                cache_read_tokens: cache_read,
                            }));
                        }
                    }
                    _ => {}
                },
                Some("tool_call") => {
                    if let Some(name) = ev["tool"].as_str() {
                        on_event(DshEvent::ToolCall {
                            step: current_step,
                            tool: name.to_owned(),
                        });
                    }
                }
                Some("final") => {
                    if let Some(sid) = ev["sessionId"].as_str().filter(|s| !s.is_empty()) {
                        session.dsh_session_id = Some(sid.to_owned());
                    }
                    if let Some(text) = ev["text"].as_str() {
                        final_text = text.to_owned();
                    }
                    let kind = ev["reason"]["kind"].as_str();
                    completed = kind == Some("completed");
                    if kind == Some("error") {
                        error_message =
                            ev["reason"]["error"]["message"].as_str().map(str::to_owned);
                    }
                }
                Some("error") => {
                    error_message = ev["message"].as_str().map(str::to_owned);
                }
                _ => {}
            }
        }

        let status = child.wait().await?;
        guard.pid = None;
        let stderr_text = stderr_task.await.unwrap_or_default();

        if !status.success() && !completed {
            let detail = error_message
                .or_else(|| {
                    let s = stderr_text.trim();
                    (!s.is_empty()).then(|| s.chars().take(400).collect())
                })
                .unwrap_or_else(|| format!("exit status {status}"));
            bail!("DSH headless failed: {detail}");
        }

        session.files = collect_workspace_files(&ws_dir)?;
        Ok(DshRunOutput {
            text: final_text,
            completed,
            input_tokens: total_input,
            output_tokens: total_output,
        })
    }
}

fn sanitize_shared_name(name: &str, idx: usize) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("shared.txt");
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        format!("shared_{idx}.txt")
    } else {
        clean
    }
}

fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            _ => return None,
        }
    }
    Some(out)
}

pub fn collect_workspace_files(root: &Path) -> Result<Files> {
    let mut files = BTreeMap::new();
    let mut total_bytes = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)?.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if matches!(
                    name_str.as_ref(),
                    "_shared" | "_tmp" | ".git" | "node_modules" | "__pycache__"
                ) || name_str.starts_with('.')
                {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !ft.is_file() || files.len() >= MAX_COLLECTED_FILES {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let len = meta.len() as usize;
            if len > MAX_COLLECTED_FILE_BYTES || total_bytes + len > MAX_COLLECTED_TOTAL_BYTES {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_key = rel.to_string_lossy().replace('\\', "/");
            if rel_key.len() <= 240 && !rel_key.contains('\0') {
                total_bytes += text.len();
                files.insert(rel_key, text);
            }
        }
    }
    Ok(files)
}

/// Extract a JSON object from a model's final response, tolerating markdown
/// code fences (```json ... ```) while still requiring valid JSON object output.
pub fn unwrap_json_response(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if serde_json::from_str::<Value>(trimmed)
        .ok()
        .is_some_and(|v| v.is_object())
    {
        return Some(trimmed.to_owned());
    }
    // Try fenced blocks from last to first (agents often summarize before the final JSON block).
    let mut best = None;
    let mut rest = trimmed;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let body_rest = &after[body_start..];
        let Some(end) = body_rest.find("```") else {
            break;
        };
        let candidate = body_rest[..end].trim();
        if serde_json::from_str::<Value>(candidate)
            .ok()
            .is_some_and(|v| v.is_object())
        {
            best = Some(candidate.to_owned());
        }
        rest = &body_rest[end + 3..];
    }
    best
}

pub fn session_is_dsh(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .is_some_and(|v| v["backend"] == "dsh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_base_url_strips_chat_completions_suffix() {
        assert_eq!(
            openai_base_url("http://10.216.40.117:18000/v1/chat/completions"),
            "http://10.216.40.117:18000/v1"
        );
        assert_eq!(
            openai_base_url("http://10.216.40.117:18000/v1/"),
            "http://10.216.40.117:18000/v1"
        );
        assert_eq!(
            openai_base_url("http://127.0.0.1:8080/chat/completions/"),
            "http://127.0.0.1:8080"
        );
    }

    #[test]
    fn file_url_encodes_spaces_and_backslashes() {
        let url = path_to_file_url(Path::new(
            r"D:\uid03855\software\dsh\DSH Desktop\resources\app.asar\lib\bin.js",
        ));
        assert_eq!(
            url,
            "file:///D:/uid03855/software/dsh/DSH%20Desktop/resources/app.asar/lib/bin.js"
        );
    }

    #[test]
    fn unwrap_json_handles_plain_and_fenced_responses() {
        assert_eq!(
            unwrap_json_response(r#"{"progress":"ok","outputs":{"a":1}}"#).as_deref(),
            Some(r#"{"progress":"ok","outputs":{"a":1}}"#)
        );
        assert_eq!(
            unwrap_json_response(
                "已完成。\n```json\n{\"progress\":\"ok\",\"outputs\":{\"a\":1}}\n```"
            )
            .as_deref(),
            Some("{\"progress\":\"ok\",\"outputs\":{\"a\":1}}")
        );
        assert!(unwrap_json_response("plain text without json").is_none());
    }

    #[test]
    fn collect_workspace_files_skips_shared_tmp_and_hidden() {
        let dir = env::temp_dir().join(format!("dsh-collect-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join("_shared")).unwrap();
        fs::create_dir_all(dir.join("_tmp")).unwrap();
        fs::create_dir_all(dir.join(".hidden")).unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("result.svg"), "<svg/>").unwrap();
        fs::write(dir.join("sub").join("note.txt"), "hi").unwrap();
        fs::write(dir.join("_shared").join("secret.txt"), "skip").unwrap();
        fs::write(dir.join("_tmp").join("preview.txt"), "skip").unwrap();
        fs::write(dir.join(".hidden").join("skip.txt"), "skip").unwrap();

        let files = collect_workspace_files(&dir).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files["result.svg"], "<svg/>");
        assert_eq!(files["sub/note.txt"], "hi");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_node_cmd_extracts_quoted_exe_when_present() {
        let fake = env::temp_dir().join(format!("dsh-fake-{}.exe", uuid::Uuid::new_v4().simple()));
        fs::write(&fake, b"").unwrap();
        let cmd = format!(
            "@echo off\r\n@set ELECTRON_RUN_AS_NODE=1\r\n\"{}\" %*\r\n",
            fake.display()
        );
        assert_eq!(parse_node_cmd_exe(&cmd).as_deref(), Some(fake.as_path()));
        let _ = fs::remove_file(&fake);
    }
}
