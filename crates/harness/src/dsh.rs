//! Local DeepSeek Harness (DSH Desktop / `@deepseek-ai/dsh`) runtime backend.
//!
//! Implements the vendor-neutral [`AgentRuntime`] trait:
//! - [`CapabilityTier::NoTools`] (`meeting`, `kickoff`, `plan`, `unblock`, `reflect`,
//!   `integrate`): persistent warm `dsh --profile acp` checkout pool with all
//!   local filesystem/shell tools physically disabled (~0 ms cold start).
//! - [`CapabilityTier::ReadOnlyInspect`] (`review`): persistent warm
//!   `dsh --profile acp` checkout pool in `read-only` sandbox with only `read`,
//!   `readImage`, and read-only search enabled (`write`/`edit`/`applyPatch`/`pwsh`
//!   physically disabled).
//! - [`CapabilityTier::WorkspaceExec`] (`execute`): isolated `dsh --profile headless
//!   --json` execution with `_tmp/` `TEMP`/`TMP` redirection and full workspace
//!   file collection.
use crate::{
    acp::{AcpLaunchSpec, AcpPool},
    runtime::{
        AgentRuntime, CapabilityTier, EventCallback, RuntimeEvent, RuntimeOutcome, RuntimeRequest,
        RuntimeSession, RuntimeStepUsage,
    },
    Files,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::OnceCell,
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
    pub acp_pool_size: usize,
}

struct AcpTierPool {
    home_dir: PathBuf,
    default_cwd: PathBuf,
    pool: AcpPool,
}

pub struct DshHarness {
    config: DshConfig,
    no_tools_acp: OnceCell<AcpTierPool>,
    read_only_acp: OnceCell<AcpTierPool>,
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
        concurrency: usize,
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
            acp_pool_size: concurrency.max(1),
        })
    }

    pub fn new(config: DshConfig) -> Result<Self> {
        ensure!(config.exe.is_file(), "DSH executable not found");
        ensure!(!config.model.trim().is_empty(), "empty model");
        ensure!(!config.base_url.trim().is_empty(), "empty base_url");
        Ok(Self {
            config,
            no_tools_acp: OnceCell::new(),
            read_only_acp: OnceCell::new(),
        })
    }

    pub fn config(&self) -> &DshConfig {
        &self.config
    }

    fn build_provider_patch_section(&self, include_acp: bool) -> Result<String> {
        let model_json = serde_json::to_string(&self.config.model)?;
        if let Ok(path) = env::var("RUNTIME_DSH_DEEPP_CREDENTIALS") {
            ensure!(self.config.base_url == "http://127.0.0.1:18000/v1", "unexpected deepp endpoint");
            let path = serde_json::to_string(&path)?;
            let acp = if include_acp {
                format!("- id: acp\n  config:\n    provider: deepp\n    model: {model_json}\n")
            } else {
                String::new()
            };
            // The headless profile disables local credentials by default.
            return Ok(format!(r#"- id: credentials
  disabled: false
  config:
    path: {path}
- id: llm-deepseek
  disabled: true
- id: llm-deepseek-account
  disabled: true
- id: session-title-llm
  disabled: true
- id: llm-pi-ai
  config:
    providers:
      deepp:
        displayName: deepp
        apiKeyEnv: DEEPP_API_KEY
        api: openai-completions
        baseURL: http://127.0.0.1:18000/v1
        models:
          - id: {model_json}
            name: {model_json}
            contextWindow: 251000
            reasoningEfforts:
              high: high
            input: [text, image]
- id: agent-default-model
  config:
    provider: deepp
    model: {model_json}
    reasoningEffort: high
{acp}"#));
        }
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
        let acp_block = if include_acp {
            format!("- id: acp\n  config:\n    provider: runtime\n    model: {model_json}\n")
        } else {
            String::new()
        };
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
                "{default_model_block}",
                "{acp_block}"
            ),
            model_block = model_block,
            default_model_block = default_model_block,
            acp_block = acp_block
        ))
    }

    fn build_tier_patch_yaml(&self, tier: CapabilityTier) -> Result<String> {
        let mut yaml = self.build_provider_patch_section(tier != CapabilityTier::WorkspaceExec)?;
        match tier {
            CapabilityTier::NoTools => {
                yaml.push_str(concat!(
                    "- id: tool-fs\n  disabled: true\n",
                    "- id: tool-fs-search\n  disabled: true\n",
                    "- id: tool-pwsh\n  disabled: true\n",
                    "- id: tool-bash\n  disabled: true\n",
                    "- id: tool-jobs\n  disabled: true\n",
                ));
            }
            CapabilityTier::ReadOnlyInspect => {
                yaml.push_str(concat!(
                    "- id: tool-pwsh\n  disabled: true\n",
                    "- id: tool-bash\n  disabled: true\n",
                    "- id: tool-jobs\n  disabled: true\n",
                    "- id: tool-fs\n",
                    "  config:\n",
                    "    read: true\n",
                    "    readImage: true\n",
                    "    write: false\n",
                    "    edit: false\n",
                    "    applyPatch: false\n",
                    "- id: sandbox-policy\n",
                    "  config:\n",
                    "    mode: read-only\n",
                    "- id: approval\n",
                    "  config:\n",
                    "    policy: never\n",
                    "- id: permission\n",
                    "  config:\n",
                    "    defaultPreset: read-only-auto\n",
                    "    presets:\n",
                    "      read-only-auto:\n",
                    "        sandbox: read-only\n",
                    "        approval: never\n",
                    "        name: read-only-auto\n",
                    "        description: Read-only inspection without prompts\n",
                ));
            }
            CapabilityTier::WorkspaceExec => {}
        }
        Ok(yaml)
    }

    async fn acp_tier_pool(&self, tier: CapabilityTier) -> Result<&AcpTierPool> {
        let (cell, slug, perm_mode) = match tier {
            CapabilityTier::NoTools => (&self.no_tools_acp, "acp-notools", "danger-full-access"),
            CapabilityTier::ReadOnlyInspect => (&self.read_only_acp, "acp-readonly", "read-only"),
            CapabilityTier::WorkspaceExec => bail!("WorkspaceExec uses headless runner"),
        };
        cell.get_or_try_init(|| async {
            let base = self.config.workspace_root.join(slug);
            let home_dir = base.join("h");
            let default_cwd = base.join("empty");
            fs::create_dir_all(&home_dir).context("create DSH ACP home directory")?;
            fs::create_dir_all(&default_cwd).context("create DSH ACP default cwd")?;
            let patch_path = base.join("acp.patch.yml");
            fs::write(&patch_path, self.build_tier_patch_yaml(tier)?)
                .context("write DSH ACP patch")?;

            let argv = vec![
                "node".to_owned(),
                "dsh".to_owned(),
                "--profile".to_owned(),
                "acp".to_owned(),
                "--patch".to_owned(),
                patch_path.to_string_lossy().into_owned(),
            ];
            let bootstrap = format!(
                "process.argv = {}; const {{ runCli }} = await import({}); await runCli();",
                serde_json::to_string(&argv)?,
                serde_json::to_string(&self.config.bin_js_url)?
            );
            let spec = AcpLaunchSpec {
                program: self.config.exe.clone(),
                args: vec!["--input-type=module".into(), "-e".into(), bootstrap],
                cwd: default_cwd.clone(),
                env: vec![
                    ("ELECTRON_RUN_AS_NODE".into(), "1".into()),
                    ("DSH_HOME".into(), home_dir.to_string_lossy().into_owned()),
                    ("DSH_PERMISSION_MODE".into(), perm_mode.into()),
                    ("DSH_RUNTIME_BASE_URL".into(), self.config.base_url.clone()),
                    (
                        "DSH_RUNTIME_API_KEY".into(),
                        self.config
                            .api_key
                            .clone()
                            .unwrap_or_else(|| "unused".into()),
                    ),
                ],
                env_remove: vec![
                    "HHH_API_KEY".into(),
                    "DEEPSEEK_API_KEY".into(),
                    "DEEPSEEK_BASE_URL".into(),
                    "DATABASE_URL".into(),
                ],
                allow_permissions: false,
                reasoning_effort: self.config.effort.clone(),
                step_timeout: self.config.step_timeout,
            };
            Ok(AcpTierPool {
                home_dir,
                default_cwd,
                pool: AcpPool::new(spec, self.config.acp_pool_size),
            })
        })
        .await
    }

    async fn run_acp(
        &self,
        session: &mut RuntimeSession,
        req: RuntimeRequest<'_>,
        on_event: EventCallback<'_>,
    ) -> Result<RuntimeOutcome> {
        let tier_pool = self.acp_tier_pool(req.tier).await?;
        let cwd = req
            .workspace_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| tier_pool.default_cwd.clone());
        fs::create_dir_all(&cwd).context("create ACP session cwd")?;

        session.backend = "dsh".into();
        session.workspace_dir = Some(cwd.to_string_lossy().into_owned());
        session.home_dir = Some(tier_pool.home_dir.to_string_lossy().into_owned());

        let mut conn = tier_pool.pool.checkout().await?;
        let effort = tier_pool.pool.reasoning_effort();
        let (sid, resumed) = if let Some(existing) = session.external_session_id.as_deref() {
            match conn.resume_session(existing, &cwd, effort).await {
                Ok(id) => (id, true),
                Err(_) => {
                    session.usage_offset = 0;
                    (conn.new_session(&cwd, effort).await?, false)
                }
            }
        } else {
            session.usage_offset = 0;
            (conn.new_session(&cwd, effort).await?, false)
        };
        session.external_session_id = Some(sid.clone());

        let prompt = if let (true, Some(follow)) = (resumed, req.followup_prompt) {
            follow.to_owned()
        } else {
            let mut full = String::new();
            if !req.system_prompt.trim().is_empty() {
                full.push_str(req.system_prompt.trim());
                full.push_str("\n\n");
            }
            full.push_str(req.user_prompt.trim());
            if req.expect_json_object {
                full.push_str(
                    "\n\n注意：请仅输出严格合法的 JSON 对象，不要包含额外说明或 Markdown 代码块。",
                );
            }
            full
        };

        let mut step_counter = 1u64;
        let started = Instant::now();
        let mut res = conn
            .prompt(&sid, &prompt, req.images, |tool| {
                on_event(RuntimeEvent::ToolCall {
                    step: step_counter,
                    tool,
                });
            })
            .await?;

        let (mut total_in, mut total_out) = emit_session_jsonl_usage(
            &tier_pool.home_dir,
            &sid,
            &mut session.usage_offset,
            &mut step_counter,
            started.elapsed(),
            res.context_used,
            on_event,
        );

        // One lightweight in-session repair if structured JSON was required and malformed.
        if req.expect_json_object && res.completed && unwrap_json_response(&res.text).is_none() {
            let repair_started = Instant::now();
            let repaired = conn
                .prompt(
                    &sid,
                    "你的上一条回复不是合法 JSON 对象。请严格按上述格式要求，仅输出单个合法 JSON 对象，不要附加任何说明或代码围栏。",
                    &[],
                    |tool| {
                        on_event(RuntimeEvent::ToolCall {
                            step: step_counter,
                            tool,
                        });
                    },
                )
                .await?;
            let (rin, rout) = emit_session_jsonl_usage(
                &tier_pool.home_dir,
                &sid,
                &mut session.usage_offset,
                &mut step_counter,
                repair_started.elapsed(),
                repaired.context_used,
                on_event,
            );
            total_in += rin;
            total_out += rout;
            if repaired.completed && !repaired.text.trim().is_empty() {
                res = repaired;
            }
        }

        if req.close_session_on_finish {
            conn.close_session(&sid).await;
            session.external_session_id = None;
            session.usage_offset = 0;
        }
        tier_pool.pool.checkin(conn).await;

        Ok(RuntimeOutcome {
            text: res.text,
            completed: res.completed,
            input_tokens: total_in,
            output_tokens: total_out,
        })
    }

    async fn run_headless_exec(
        &self,
        session: &mut RuntimeSession,
        req: RuntimeRequest<'_>,
        on_event: EventCallback<'_>,
    ) -> Result<RuntimeOutcome> {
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
        let ws_dir = req
            .workspace_dir
            .map(Path::to_path_buf)
            .or_else(|| session.workspace_dir.as_ref().map(PathBuf::from))
            .unwrap_or_else(|| base_dir.join("w"));
        let dsh_home_dir = session
            .home_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| base_dir.join("h"));
        let tmp_dir = ws_dir.join("_tmp");
        fs::create_dir_all(&ws_dir).context("create DSH workspace directory")?;
        fs::create_dir_all(&tmp_dir).context("create DSH workspace temp directory")?;
        fs::create_dir_all(&dsh_home_dir).context("create DSH home directory")?;
        session.backend = "dsh".into();
        session.workspace_dir = Some(ws_dir.to_string_lossy().into_owned());
        session.home_dir = Some(dsh_home_dir.to_string_lossy().into_owned());

        // Restore any previously stored workspace files if starting fresh.
        if session.external_session_id.is_none() && !session.files.is_empty() {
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
        fs::write(
            &patch_path,
            self.build_tier_patch_yaml(CapabilityTier::WorkspaceExec)?,
        )
        .context("write DSH runtime patch")?;

        let resuming = session.external_session_id.is_some();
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
        if let Some(sid) = &session.external_session_id {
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
                        session.external_session_id = Some(sid.to_owned());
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
                            on_event(RuntimeEvent::StepUsage(RuntimeStepUsage {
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
                        on_event(RuntimeEvent::ToolCall {
                            step: current_step,
                            tool: name.to_owned(),
                        });
                    }
                }
                Some("final") => {
                    if let Some(sid) = ev["sessionId"].as_str().filter(|s| !s.is_empty()) {
                        session.external_session_id = Some(sid.to_owned());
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
        Ok(RuntimeOutcome {
            text: final_text,
            completed,
            input_tokens: total_input,
            output_tokens: total_output,
        })
    }
}

#[async_trait]
impl AgentRuntime for DshHarness {
    fn backend_id(&self) -> &'static str {
        "dsh"
    }

    fn timeout_for(&self, tier: CapabilityTier) -> Duration {
        match tier {
            CapabilityTier::WorkspaceExec => self.config.total_timeout,
            CapabilityTier::NoTools | CapabilityTier::ReadOnlyInspect => self.config.step_timeout,
        }
    }

    async fn run(
        &self,
        session: &mut RuntimeSession,
        req: RuntimeRequest<'_>,
        on_event: EventCallback<'_>,
    ) -> Result<RuntimeOutcome> {
        match req.tier {
            CapabilityTier::WorkspaceExec => self.run_headless_exec(session, req, on_event).await,
            CapabilityTier::NoTools | CapabilityTier::ReadOnlyInspect => {
                self.run_acp(session, req, on_event).await
            }
        }
    }
}

fn latest_canonical_session_jsonl(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        let gen = if s == "session.jsonl" {
            Some(0u32)
        } else {
            s.strip_prefix("session.v")
                .and_then(|r| r.strip_suffix(".jsonl"))
                .and_then(|n| n.parse::<u32>().ok())
        };
        if let Some(g) = gen {
            if best.as_ref().is_none_or(|(bg, _)| g >= *bg) {
                best = Some((g, entry.path()));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn find_session_jsonl(dsh_home: &Path, session_id: &str) -> Option<PathBuf> {
    let sessions_dir = dsh_home.join("sessions");
    let target_file = format!("{session_id}.jsonl");
    let mut stack = vec![sessions_dir];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if ft.is_dir() {
                if name_str == session_id {
                    if let Some(found) = latest_canonical_session_jsonl(&path) {
                        return Some(found);
                    }
                }
                stack.push(path);
            } else if ft.is_file() && name_str == target_file {
                return Some(path);
            }
        }
    }
    None
}

fn emit_session_jsonl_usage(
    dsh_home: &Path,
    session_id: &str,
    offset: &mut u64,
    step_counter: &mut u64,
    elapsed: Duration,
    fallback_used: Option<u64>,
    on_event: EventCallback<'_>,
) -> (i64, i64) {
    let mut total_in = 0i64;
    let mut total_out = 0i64;
    let mut found_any = false;
    if let Some(path) = find_session_jsonl(dsh_home, session_id) {
        if let Ok(mut file) = fs::File::open(&path) {
            if file.seek(SeekFrom::Start(*offset)).is_ok() {
                let mut buf = String::new();
                if let Ok(n) = file.read_to_string(&mut buf) {
                    *offset += n as u64;
                    for line in buf.lines() {
                        let Ok(ev) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        if ev["type"].as_str() != Some("assistant/message") {
                            continue;
                        }
                        let usage = &ev["data"]["usage"];
                        if !usage.is_object() {
                            continue;
                        }
                        let input = usage["inputTokens"].as_u64().unwrap_or(0);
                        let output = usage["outputTokens"].as_u64().unwrap_or(0);
                        let cache_read = usage["cacheReadTokens"].as_u64();
                        let reasoning = usage["reasoningTokens"].as_u64();
                        total_in += input as i64;
                        total_out += output as i64;
                        found_any = true;
                        on_event(RuntimeEvent::StepUsage(RuntimeStepUsage {
                            step: *step_counter,
                            elapsed_ms: elapsed.as_millis(),
                            input_tokens: input,
                            output_tokens: output,
                            reasoning_tokens: reasoning,
                            cache_read_tokens: cache_read,
                        }));
                        *step_counter += 1;
                    }
                }
            }
        }
    }
    if !found_any {
        let used = fallback_used.unwrap_or(0);
        on_event(RuntimeEvent::StepUsage(RuntimeStepUsage {
            step: *step_counter,
            elapsed_ms: elapsed.as_millis(),
            input_tokens: used,
            output_tokens: 0,
            reasoning_tokens: None,
            cache_read_tokens: None,
        }));
        *step_counter += 1;
        total_in = used as i64;
    }
    (total_in, total_out)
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

pub fn render_svg_to_png_file(svg_source: &str, out_png: &Path) -> Result<()> {
    if let Some(parent) = out_png.parent() {
        fs::create_dir_all(parent)?;
    }
    if render_svg_with_browser(svg_source, out_png).is_ok() && out_png.is_file() {
        return Ok(());
    }
    let rendered = crate::vision::preview(svg_source, &serde_json::json!({}))
        .map_err(|e| anyhow!("SVG preview fallback failed: {e}"))?;
    let url = rendered["url"]
        .as_str()
        .ok_or_else(|| anyhow!("missing preview data url"))?;
    let b64 = url
        .strip_prefix("data:image/png;base64,")
        .ok_or_else(|| anyhow!("invalid preview data url"))?;
    use base64::{engine::general_purpose::STANDARD, Engine};
    let bytes = STANDARD.decode(b64)?;
    fs::write(out_png, bytes)?;
    Ok(())
}

pub fn read_png_as_runtime_image(path: &Path) -> Result<crate::runtime::RuntimeImage> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= 8 * 1024 * 1024, "preview image too large");
    Ok(crate::runtime::RuntimeImage {
        mime_type: "image/png".into(),
        base64_data: STANDARD.encode(bytes),
    })
}

fn find_headless_browser() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    ];
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

fn render_svg_with_browser(svg_source: &str, out_png: &Path) -> Result<()> {
    let browser = find_headless_browser().ok_or_else(|| anyhow!("no local browser"))?;
    let dir = out_png
        .parent()
        .ok_or_else(|| anyhow!("invalid preview path"))?;
    let svg_tmp = dir.join("_preview_src.svg");
    let html_tmp = dir.join("_preview_src.html");
    let user_data = dir.join("_chrome_profile");
    fs::write(&svg_tmp, svg_source)?;
    let html = concat!(
        "<!doctype html><html><body style=\"margin:0;padding:0;overflow:hidden;background:#fff\">",
        "<img src=\"_preview_src.svg\" style=\"width:1280px;height:800px;display:block;object-fit:contain\">",
        "</body></html>"
    );
    fs::write(&html_tmp, html)?;

    let mut cmd = std::process::Command::new(browser);
    cmd.args([
        "--headless=new",
        "--disable-gpu",
        "--hide-scrollbars",
        &format!("--user-data-dir={}", user_data.display()),
        &format!("--screenshot={}", out_png.display()),
        "--window-size=1280,800",
        &path_to_file_url(&html_tmp),
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd.status()?;
    let _ = fs::remove_file(&svg_tmp);
    let _ = fs::remove_file(&html_tmp);
    let _ = fs::remove_dir_all(&user_data);
    ensure!(
        status.success() && out_png.is_file(),
        "browser screenshot failed"
    );
    Ok(())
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

    #[test]
    fn tier_patches_disable_write_and_shell_tools_for_non_exec_tiers() {
        let fake = env::temp_dir().join(format!("dsh-cfg-{}.exe", uuid::Uuid::new_v4().simple()));
        fs::write(&fake, b"").unwrap();
        let h = DshHarness::new(DshConfig {
            exe: fake.clone(),
            bin_js_url: "file:///fake/bin.js".into(),
            workspace_root: env::temp_dir().join("dsh-cfg-ws"),
            base_url: "http://127.0.0.1:18000/v1".into(),
            model: "deepseek-v4.1-flash".into(),
            api_key: None,
            effort: Some("high".into()),
            permission_mode: "workspace-write".into(),
            step_timeout: Duration::from_secs(60),
            total_timeout: Duration::from_secs(300),
            acp_pool_size: 2,
        })
        .unwrap();
        let no_tools = h.build_tier_patch_yaml(CapabilityTier::NoTools).unwrap();
        assert!(no_tools.contains("- id: tool-fs\n  disabled: true"));
        assert!(no_tools.contains("- id: tool-pwsh\n  disabled: true"));
        assert!(no_tools.contains("- id: acp\n"));

        let ro = h
            .build_tier_patch_yaml(CapabilityTier::ReadOnlyInspect)
            .unwrap();
        assert!(ro.contains("readImage: true"));
        assert!(ro.contains("write: false"));
        assert!(ro.contains("applyPatch: false"));
        assert!(ro.contains("- id: tool-pwsh\n  disabled: true"));
        assert!(ro.contains("defaultPreset: read-only-auto"));
        let _ = fs::remove_file(&fake);
    }

    #[test]
    fn find_session_jsonl_matches_canonical_subdir_layout() {
        let home = env::temp_dir().join(format!("dsh-sid-{}", uuid::Uuid::new_v4().simple()));
        let sid = "85a23d5a-ee00-4489-98a3-0013821554e0";
        let sdir = home.join("sessions").join("--cwd--").join(sid);
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("session.jsonl"), "{}\n").unwrap();
        fs::write(sdir.join("session.v2.jsonl"), "{}\n").unwrap();
        let found = find_session_jsonl(&home, sid).unwrap();
        assert_eq!(found.file_name().unwrap(), "session.v2.jsonl");
        let _ = fs::remove_dir_all(&home);
    }
}
