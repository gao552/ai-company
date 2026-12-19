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
//!   --json` execution with strictly disjoint `TEMP`/`TMP` redirection, Windows ACL
//!   directory preparation, Job Object process-tree cleanup, and workspace collection.
use crate::{
    acp::{AcpLaunchSpec, AcpPool},
    artifact_store::{ArtifactStore, CaptureOptions},
    git_repo::{CommitWorktreeOptions, ProjectGitRepo, ReconstructionAuth, WorktreeCreateOptions},
    godot,
    process_guard::ProcessTreeGuard,
    runtime::{
        AgentRuntime, CapabilityTier, EventCallback, InputMount, RuntimeEvent, RuntimeOutcome,
        RuntimeRequest, RuntimeSession, RuntimeStepUsage,
    },
    toolchain::ToolchainRegistry,
    win_acl, Files,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use serde::Serialize;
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
    pub temp_root: Option<PathBuf>,
    pub artifacts_root: Option<PathBuf>,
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
    toolchain: OnceCell<ToolchainRegistry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SandboxPreflightReport {
    pub backend: String,
    pub permission_mode: String,
    pub workspace_dir: String,
    pub temp_root: String,
    pub verified_cwd: String,
    pub verified_temp: String,
    pub workspace_write_ok: bool,
    pub temp_write_ok: bool,
    pub cross_employee_write_denied: bool,
    pub exit_code_propagated: bool,
    pub job_object_attached: bool,
    pub isolation_enforced: bool,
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

pub fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let raw = if let Some(rest) = url.strip_prefix("file:///") {
        rest
    } else if let Some(rest) = url.strip_prefix("file://") {
        rest
    } else {
        return Some(PathBuf::from(url));
    };
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            if let Ok(val) = u8::from_str_radix(hex, 16) {
                decoded.push(val);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let text = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    {
        Some(PathBuf::from(text.replace('/', "\\")))
    }
    #[cfg(not(windows))]
    {
        if text.starts_with('/') {
            Some(PathBuf::from(text))
        } else {
            Some(PathBuf::from(format!("/{text}")))
        }
    }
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
        for (dir, exe) in [
            ("DSH Desktop", "DSH Desktop.exe"),
            ("DeepSeek Harness", "DeepSeek Harness.exe"),
        ] {
            let candidate = PathBuf::from(&local).join("Programs").join(dir).join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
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
    for unpacked in [
        dir.join("resources")
            .join("app")
            .join("dsh")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js"),
        dir.join("resources")
            .join("app")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js"),
    ] {
        if unpacked.is_file() {
            return Ok(path_to_file_url(&unpacked));
        }
    }
    let asar = dir.join("resources").join("app.asar");
    ensure!(
        asar.is_file(),
        "DSH Desktop resources/app.asar not found next to {}",
        exe.display()
    );
    let has_nested_dsh = dir
        .join("resources")
        .join("app.asar.unpacked")
        .join("dsh")
        .is_dir()
        || exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("DeepSeek Harness.exe"));
    let inside = if has_nested_dsh {
        asar.join("dsh")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js")
    } else {
        asar.join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js")
    };
    Ok(path_to_file_url(&inside))
}

pub fn resolve_bin_js_url_for(exe: &Path) -> Result<String> {
    resolve_bin_js_url(exe)
}

pub fn resolve_windows_acl_runner_for(bin_js_url: &str) -> Result<PathBuf> {
    resolve_windows_acl_runner_path(bin_js_url)
}

fn resolve_windows_acl_runner_path(bin_js_url: &str) -> Result<PathBuf> {
    if let Ok(explicit) = env::var("RUNTIME_DSH_WINDOWS_ACL_RUNNER") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return file_url_to_path(trimmed)
                .ok_or_else(|| anyhow!("invalid RUNTIME_DSH_WINDOWS_ACL_RUNNER"));
        }
    }
    const SUFFIX: &str = "/@deepseek-ai/dsh/lib/bin.js";
    const RUNNER_SUFFIX: &str = "/@deepseek-ai/dsh-sandbox-windows-acl/lib/runner.js";
    let decoded = file_url_to_path(bin_js_url)
        .ok_or_else(|| anyhow!("无法解析 DSH bin.js 路径：{bin_js_url}"))?;
    let normalized = decoded.to_string_lossy().replace('\\', "/");
    let Some(prefix) = normalized.strip_suffix(SUFFIX) else {
        bail!(
            "无法从 DSH bin.js 路径推断 windows-acl runner（bin_js_url={bin_js_url}）；请设置 RUNTIME_DSH_WINDOWS_ACL_RUNNER"
        );
    };
    let runner_raw = format!("{prefix}{RUNNER_SUFFIX}");
    #[cfg(windows)]
    let runner_path = PathBuf::from(runner_raw.replace('/', "\\"));
    #[cfg(not(windows))]
    let runner_path = PathBuf::from(runner_raw);
    let on_disk_or_asar = runner_path.is_file() || has_existing_asar_ancestor(&runner_path);
    ensure!(
        on_disk_or_asar,
        "未找到 DSH windows-acl runner 或其所属 app.asar：{}",
        runner_path.display()
    );
    Ok(runner_path)
}

fn has_existing_asar_ancestor(path: &Path) -> bool {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("asar"))
            && p.is_file()
        {
            return true;
        }
        cur = p.parent();
    }
    false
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
        let temp_root = env::var("RUNTIME_DSH_TEMP_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        let artifacts_root = env::var("AI_COMPANY_ARTIFACTS_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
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
            temp_root,
            artifacts_root,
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
            toolchain: OnceCell::new(),
        })
    }

    pub fn config(&self) -> &DshConfig {
        &self.config
    }

    pub fn artifact_store(&self) -> Result<ArtifactStore> {
        if let Some(root) = &self.config.artifacts_root {
            ArtifactStore::new(root.clone())
        } else {
            ArtifactStore::for_workspace_root(&self.config.workspace_root)
        }
    }

    pub fn git_repo(&self, session: Option<&RuntimeSession>) -> Option<ProjectGitRepo> {
        let artifacts = self
            .config
            .artifacts_root
            .clone()
            .or_else(|| self.artifact_store().ok().map(|s| s.root().to_path_buf()));
        if let Some(root) = session.and_then(|s| s.git_repo_root.as_deref()) {
            let p = PathBuf::from(root);
            if p.join(".git").exists() {
                if let Ok(repo) = ProjectGitRepo::new(
                    p,
                    self.config.workspace_root.clone(),
                    self.config.temp_root.clone(),
                    artifacts.clone(),
                ) {
                    return Some(repo);
                }
            }
        }
        if let Ok(explicit) = env::var("AI_COMPANY_REPO_ROOT") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.join(".git").exists() {
                    if let Ok(repo) = ProjectGitRepo::new(
                        p,
                        self.config.workspace_root.clone(),
                        self.config.temp_root.clone(),
                        artifacts.clone(),
                    ) {
                        if repo.head_commit().ok().flatten().is_some() {
                            return Some(repo);
                        }
                    }
                }
            }
        }
        ProjectGitRepo::discover_initialized_for_worktrees(&self.config.workspace_root)
    }

    /// Lazily discover and cache verified local tools (e.g. Godot) for employee
    /// execution. Fails closed if the operator explicitly set `RUNTIME_GODOT_EXE`
    /// or `RUNTIME_GODOT_VERSION` and no matching binary is available.
    pub async fn resolve_toolchain(&self) -> Result<&ToolchainRegistry> {
        self.toolchain
            .get_or_try_init(|| async {
                let mut reg = ToolchainRegistry::default();
                let explicit_godot = env::var("RUNTIME_GODOT_EXE")
                    .ok()
                    .or_else(|| env::var("RUNTIME_TOOL_GODOT_PATH").ok())
                    .is_some_and(|v| !v.trim().is_empty());
                let explicit_ver = env::var("RUNTIME_GODOT_VERSION")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty());
                match godot::discover_godot(None, &[], None).await {
                    Ok(inst) => reg.register(inst.to_tool_spec()),
                    Err(err) if explicit_godot || explicit_ver => return Err(err),
                    Err(_) => {}
                }
                Ok(reg)
            })
            .await
    }

    fn build_provider_patch_section(&self, include_acp: bool) -> Result<String> {
        let model_json = serde_json::to_string(&self.config.model)?;
        if let Ok(path) = env::var("RUNTIME_DSH_DEEPP_CREDENTIALS") {
            ensure!(
                self.config.base_url == "http://127.0.0.1:18000/v1",
                "unexpected deepp endpoint"
            );
            let path = serde_json::to_string(&path)?;
            let acp = if include_acp {
                format!("- id: acp\n  config:\n    provider: deepp\n    model: {model_json}\n")
            } else {
                String::new()
            };
            // The headless profile disables local credentials by default.
            return Ok(format!(
                r#"- id: credentials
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
{acp}"#
            ));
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

    fn prepare_exec_dirs(
        &self,
        session: &RuntimeSession,
        req: &RuntimeRequest<'_>,
    ) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf)> {
        let short_id: String = req
            .job_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect();
        let slug = if short_id.is_empty() {
            "job"
        } else {
            &short_id
        };
        let base_dir = self.config.workspace_root.join(slug);
        fs::create_dir_all(&base_dir).context("create DSH job base directory")?;
        let base_dir = win_acl::normalize_dir_path(&base_dir)?;

        let raw_ws = req
            .workspace_dir
            .map(Path::to_path_buf)
            .or_else(|| session.workspace_dir.as_ref().map(PathBuf::from))
            .unwrap_or_else(|| base_dir.join("w"));
        let ws_dir = win_acl::prepare_sandbox_dir(&raw_ws, "工作区")?;

        let raw_home = session
            .home_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| base_dir.join("h"));
        fs::create_dir_all(&raw_home).context("create DSH home directory")?;
        let dsh_home_dir = win_acl::normalize_dir_path(&raw_home)?;

        // Windows ACL sandbox requires TEMP/TMP to be strictly disjoint from the
        // workspace directory in both directions (never inside ws_dir and never
        // an ancestor of ws_dir). Prefer configured `temp_root/<slug>` (e.g. a
        // project's rebuildable `cache/tmp`), else sibling `base_dir/t`.
        let candidate_tmp = self
            .config
            .temp_root
            .as_ref()
            .map(|root| root.join(slug))
            .unwrap_or_else(|| base_dir.join("t"));
        let raw_tmp = if win_acl::ensure_disjoint_dirs(&ws_dir, &candidate_tmp).is_ok() {
            candidate_tmp
        } else {
            let fallback_in_root = self.config.workspace_root.join("_tmp_roots").join(slug);
            if win_acl::ensure_disjoint_dirs(&ws_dir, &fallback_in_root).is_ok() {
                fallback_in_root
            } else {
                env::temp_dir().join("ai-company-dsh-tmp").join(slug)
            }
        };
        let tmp_dir = win_acl::prepare_sandbox_dir(&raw_tmp, "临时目录")?;
        win_acl::ensure_disjoint_dirs(&ws_dir, &tmp_dir)?;

        Ok((base_dir, ws_dir, tmp_dir, dsh_home_dir))
    }

    async fn run_headless_exec(
        &self,
        session: &mut RuntimeSession,
        req: RuntimeRequest<'_>,
        on_event: EventCallback<'_>,
    ) -> Result<RuntimeOutcome> {
        // If an initialized Git project repository with a baseline skeleton is
        // present and this job does not yet have a worktree, allocate an
        // isolated per-job branch & `git worktree` instead of a bare directory.
        if req.workspace_dir.is_none() && session.workspace_dir.is_none() {
            if let Some(repo) = self.git_repo(Some(session)) {
                if repo.require_baseline_skeleton(None).is_ok() {
                    let short_id: String = req
                        .job_id
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .take(12)
                        .collect();
                    let slot = if short_id.is_empty() {
                        "job_wt".to_owned()
                    } else {
                        format!("wt_{short_id}")
                    };
                    let branch = format!("task/{slot}");
                    let rec = match repo.get_worktree(&slot)? {
                        Some(existing) if existing.worktree_dir.is_dir() => existing,
                        _ => repo.create_worktree(&WorktreeCreateOptions {
                            slot_id: slot.clone(),
                            branch,
                            owner_id: slot.clone(),
                            base_ref: None,
                            allowed_prefixes: Vec::new(),
                            allow_protected_paths: false,
                        })?,
                    };
                    session.git_repo_root = Some(repo.repo_dir().to_string_lossy().into_owned());
                    session.git_slot_id = Some(rec.slot_id);
                    session.git_branch = Some(rec.branch);
                    session.workspace_dir = Some(rec.worktree_dir.to_string_lossy().into_owned());
                }
            }
        }

        let (base_dir, ws_dir, tmp_dir, dsh_home_dir) = self.prepare_exec_dirs(session, &req)?;
        let toolchain = self.resolve_toolchain().await?;
        session.backend = "dsh".into();
        session.workspace_dir = Some(ws_dir.to_string_lossy().into_owned());
        session.home_dir = Some(dsh_home_dir.to_string_lossy().into_owned());

        // Restore any previously stored workspace snapshot (full binary manifest
        // preferred, falling back to inline UTF-8 text files) if starting fresh.
        if session.external_session_id.is_none() {
            let mut restored_from_manifest = false;
            if let Some(manifest_id) = session.latest_manifest_id.as_deref() {
                let store = match session.artifact_store_root.as_deref() {
                    Some(root) => ArtifactStore::new(PathBuf::from(root)),
                    None => self.artifact_store(),
                };
                if let Ok(store) = store {
                    store
                        .materialize_manifest(manifest_id, &ws_dir)
                        .with_context(|| {
                            format!("还原工作区目录快照失败（manifest={manifest_id}）")
                        })?;
                    restored_from_manifest = true;
                }
            }
            if !restored_from_manifest && !session.files.is_empty() {
                for (rel, content) in &session.files {
                    if let Some(target) = safe_join(&ws_dir, rel) {
                        if let Some(parent) = target.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let _ = fs::write(&target, content);
                    }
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

        // Materialize authorized upstream artifact/manifest bindings into `_inputs/<name>/`.
        let inputs_dir = ws_dir.join("_inputs");
        if inputs_dir.exists() {
            let _ = fs::remove_dir_all(&inputs_dir);
        }
        let mut mounted_inputs = Vec::new();
        if !req.input_mounts.is_empty() {
            let store = self.artifact_store()?;
            fs::create_dir_all(&inputs_dir).context("create _inputs directory")?;
            for (idx, mount) in req.input_mounts.iter().enumerate() {
                match mount {
                    InputMount::Artifact {
                        input_name,
                        artifact,
                    } => {
                        let safe_slot = sanitize_shared_name(input_name, idx);
                        let slot_dir = inputs_dir.join(&safe_slot);
                        store
                            .materialize_artifact_in_dir(artifact, &slot_dir)
                            .with_context(|| {
                                format!(
                                    "物化上游制品输入 {input_name}（{}）失败",
                                    artifact.artifact_id
                                )
                            })?;
                        mounted_inputs.push(format!(
                            "_inputs/{safe_slot}/{} (artifact {}, {} bytes)",
                            artifact.path, artifact.artifact_id, artifact.size_bytes
                        ));
                    }
                    InputMount::Manifest {
                        input_name,
                        manifest,
                    } => {
                        let safe_slot = sanitize_shared_name(input_name, idx);
                        let slot_dir = inputs_dir.join(&safe_slot);
                        store
                            .materialize_manifest(&manifest.manifest_id, &slot_dir)
                            .with_context(|| {
                                format!(
                                    "物化上游目录清单输入 {input_name}（{}）失败",
                                    manifest.manifest_id
                                )
                            })?;
                        mounted_inputs.push(format!(
                            "_inputs/{safe_slot}/ (manifest {}, {} files, {} bytes)",
                            manifest.manifest_id, manifest.file_count, manifest.total_bytes
                        ));
                    }
                    InputMount::GitRef {
                        input_name,
                        git_ref,
                    } => {
                        let repo = self.git_repo(Some(session)).ok_or_else(|| {
                            anyhow!(
                                "物化上游 git_ref 输入 {input_name}（{}）失败：未配置已初始化的项目 Git 主仓库",
                                git_ref.commit
                            )
                        })?;
                        let safe_slot = sanitize_shared_name(input_name, idx);
                        let slot_dir = inputs_dir.join(&safe_slot);
                        let rec = repo
                            .reconstruct_commit(
                                &git_ref.commit,
                                &slot_dir,
                                &ReconstructionAuth::PublishedOnly,
                            )
                            .with_context(|| {
                                format!(
                                    "物化上游已发布 git_ref 输入 {input_name}（{}）失败",
                                    git_ref.commit
                                )
                            })?;
                        mounted_inputs.push(format!(
                            "_inputs/{safe_slot}/ (git_ref {}, {} files)",
                            rec.commit, rec.file_count
                        ));
                    }
                }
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
            if !mounted_inputs.is_empty() {
                full.push_str("\n\n当前任务已授权物化的上游制品/目录输入位于工作目录（只读参考，不会被当作本任务交付物自动提交）：");
                full.push_str(&mounted_inputs.join("；"));
            }
            if let Some(tools_note) = toolchain.prompt_summary() {
                full.push_str("\n\n");
                full.push_str(&tools_note);
            }
            full.push_str(
                "\n\n运行约定：\n\
                 1. 在当前工作目录内完成项目文件产出与自检；临时文件、渲染中间产物及浏览器临时目录请写入环境变量 `$env:TEMP` / `TEMP` 指定的独立临时目录，不要写其他员工目录或系统目录。\n\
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
        for (k, v) in toolchain.employee_env() {
            cmd.env(k, v);
        }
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
        let mut guard = ProcessTreeGuard::attach(child.id());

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
        let mut sandbox_error: Option<String> = None;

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
                Some("tool_result") => {
                    if ev["status"].as_str() == Some("error") {
                        let code = ev["error"]["code"].as_str().unwrap_or_default();
                        let text = ev["result"].as_str().unwrap_or_default();
                        if matches!(
                            code,
                            "SANDBOX_INVALID_TEMP_ROOT"
                                | "SANDBOX_PREPARATION_FAILED"
                                | "SANDBOX_UNAVAILABLE"
                        ) || text.contains("windows-acl-run:")
                            || text.contains("SANDBOX_")
                        {
                            sandbox_error = Some(text.chars().take(400).collect());
                        }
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
        guard.defuse();
        let stderr_text = stderr_task.await.unwrap_or_default();

        if !status.success() && !completed {
            let detail = error_message
                .or(sandbox_error)
                .or_else(|| {
                    let s = stderr_text.trim();
                    (!s.is_empty()).then(|| s.chars().take(400).collect())
                })
                .unwrap_or_else(|| format!("exit status {status}"));
            bail!("DSH headless failed: {detail}");
        }

        // Capture the complete directory snapshot (all files, including binaries,
        // >128 files, >4 MiB single file, >16 MiB total) into the content-addressed
        // artifact store so NO project file is ever silently dropped.
        let store = self.artifact_store()?;
        let manifest = store
            .capture_directory(&ws_dir, &CaptureOptions::default())
            .context("捕获工作区完整目录快照失败")?;
        session.artifact_store_root = Some(store.root().to_string_lossy().into_owned());
        session.latest_manifest_id = Some(manifest.manifest_id.clone());
        session.latest_manifest = Some(manifest.to_ref());
        // If this job runs in a managed Git worktree, checkpoint its changes
        // onto the job's private draft branch (enforcing `.godot/` hygiene &
        // `project.godot` skeleton ownership).
        if let Some(slot_id) = session.git_slot_id.as_deref() {
            if let Some(repo) = self.git_repo(Some(session)) {
                let commit_res = repo
                    .commit_worktree(
                        slot_id,
                        &CommitWorktreeOptions {
                            message: format!("chore(job): checkpoint {}", req.job_id),
                            author_name: None,
                            author_email: None,
                            allow_empty: false,
                            enforce_ownership: true,
                            enforce_godot_hygiene: true,
                        },
                    )
                    .context("提交工作副本分支检查点失败")?;
                session.latest_git_ref = Some(commit_res.git_ref);
            }
        }
        // Retain small UTF-8 text files inline for backward compatibility with
        // inline text/SVG workflows; authoritative complete delivery uses the manifest.
        session.files = collect_workspace_files(&ws_dir)?;
        Ok(RuntimeOutcome {
            text: final_text,
            completed,
            input_tokens: total_input,
            output_tokens: total_output,
        })
    }

    /// Run a startup environment preflight under the frontline employee's
    /// configured sandbox policy (no model calls, no admin elevation).
    pub async fn preflight_report(&self) -> Result<SandboxPreflightReport> {
        let probe_root = self
            .config
            .workspace_root
            .join(format!("_preflight_{}", uuid::Uuid::new_v4().simple()));
        struct PreflightCleanup(PathBuf);
        impl Drop for PreflightCleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fs::create_dir_all(&probe_root)
            .with_context(|| format!("无法创建沙箱预检目录 {}", probe_root.display()))?;
        let _cleanup = PreflightCleanup(probe_root.clone());

        let emp_a_ws =
            win_acl::prepare_sandbox_dir(&probe_root.join("emp_a").join("w"), "预检员工工作区")?;
        let emp_a_tmp =
            win_acl::prepare_sandbox_dir(&probe_root.join("emp_a").join("t"), "预检员工临时目录")?;
        win_acl::ensure_disjoint_dirs(&emp_a_ws, &emp_a_tmp)?;

        let emp_b_ws = win_acl::prepare_sandbox_dir(
            &probe_root.join("emp_b").join("w"),
            "对照员工私有工作区",
        )?;
        let emp_b_tmp = win_acl::prepare_sandbox_dir(
            &probe_root.join("emp_b").join("t"),
            "对照员工私有临时目录",
        )?;
        win_acl::ensure_disjoint_dirs(&emp_b_ws, &emp_b_tmp)?;

        #[cfg(windows)]
        {
            self.preflight_windows(&emp_a_ws, &emp_a_tmp, &emp_b_ws, &emp_b_tmp)
                .await
        }
        #[cfg(not(windows))]
        {
            let _ = (&emp_b_ws, &emp_b_tmp);
            Ok(SandboxPreflightReport {
                backend: "dsh".into(),
                permission_mode: self.config.permission_mode.clone(),
                workspace_dir: emp_a_ws.to_string_lossy().into_owned(),
                temp_root: emp_a_tmp.to_string_lossy().into_owned(),
                verified_cwd: emp_a_ws.to_string_lossy().into_owned(),
                verified_temp: emp_a_tmp.to_string_lossy().into_owned(),
                workspace_write_ok: true,
                temp_write_ok: true,
                cross_employee_write_denied: false,
                exit_code_propagated: true,
                job_object_attached: false,
                isolation_enforced: false,
            })
        }
    }

    #[cfg(windows)]
    async fn run_confined_probe(
        &self,
        runner: &Path,
        ws_dir: &Path,
        tmp_root: &Path,
        mode: &str,
        command_args: &[&str],
    ) -> Result<(Option<i32>, String, String, bool)> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new(&self.config.exe);
        cmd.arg(runner)
            .args([
                "--workspace",
                &ws_dir.to_string_lossy(),
                "--temp",
                &tmp_root.to_string_lossy(),
                "--mode",
                mode,
                "--",
            ])
            .args(command_args)
            .current_dir(ws_dir)
            .env("ELECTRON_RUN_AS_NODE", "1")
            .env("TEMP", tmp_root)
            .env("TMP", tmp_root)
            .env("TMPDIR", tmp_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "启动 DSH Windows 沙箱预检进程失败（{}）",
                self.config.exe.display()
            )
        })?;
        let mut guard = ProcessTreeGuard::attach(child.id());
        let job_attached = guard.is_job_attached();

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("missing preflight stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("missing preflight stderr"))?;

        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stdout.take(64 * 1024).read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.take(64 * 1024).read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });

        let wait_limit = Duration::from_secs(30).min(self.config.step_timeout);
        let status = timeout(wait_limit, child.wait())
            .await
            .map_err(|_| anyhow!("DSH Windows 沙箱预检超时（{wait_limit:?}）"))??;
        guard.defuse();
        let out_text = out_task.await.unwrap_or_default();
        let err_text = err_task.await.unwrap_or_default();
        Ok((status.code(), out_text, err_text, job_attached))
    }

    #[cfg(windows)]
    async fn preflight_windows(
        &self,
        emp_a_ws: &Path,
        emp_a_tmp: &Path,
        emp_b_ws: &Path,
        emp_b_tmp: &Path,
    ) -> Result<SandboxPreflightReport> {
        let mode = self.config.permission_mode.as_str();
        if mode == "danger-full-access" {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = Command::new("powershell.exe");
            cmd.args(["-NoProfile", "-Command", "exit 42"])
                .current_dir(emp_a_ws)
                .env("TEMP", emp_a_tmp)
                .env("TMP", emp_a_tmp)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let mut child = cmd.spawn().context("启动预检脚本失败")?;
            let mut guard = ProcessTreeGuard::attach(child.id());
            let job_attached = guard.is_job_attached();
            let status = timeout(Duration::from_secs(15), child.wait())
                .await
                .map_err(|_| anyhow!("预检脚本超时"))??;
            guard.defuse();
            ensure!(
                status.code() == Some(42),
                "子进程退出码透传校验失败：期望 42，实际 {:?}",
                status.code()
            );
            return Ok(SandboxPreflightReport {
                backend: "dsh".into(),
                permission_mode: mode.to_owned(),
                workspace_dir: emp_a_ws.to_string_lossy().into_owned(),
                temp_root: emp_a_tmp.to_string_lossy().into_owned(),
                verified_cwd: emp_a_ws.to_string_lossy().into_owned(),
                verified_temp: emp_a_tmp.to_string_lossy().into_owned(),
                workspace_write_ok: true,
                temp_write_ok: true,
                cross_employee_write_denied: false,
                exit_code_propagated: true,
                job_object_attached: job_attached,
                isolation_enforced: false,
            });
        }

        let runner = resolve_windows_acl_runner_path(&self.config.bin_js_url)?;
        let probe_mode = if mode == "read-only" {
            "read-only"
        } else {
            "workspace-write"
        };

        // 1. Provision sibling employee B's workspace first so it carries both
        //    the owner ACE and its own standing DSH capability SID.
        if probe_mode == "workspace-write" {
            let (code_b, _out_b, err_b, _) = self
                .run_confined_probe(
                    &runner,
                    emp_b_ws,
                    emp_b_tmp,
                    "workspace-write",
                    &[
                        "powershell.exe",
                        "-NoProfile",
                        "-Command",
                        "Set-Content -Path 'peer.txt' -Value 'peer-ok' -Encoding UTF8",
                    ],
                )
                .await?;
            ensure!(
                code_b == Some(0) && emp_b_ws.join("peer.txt").is_file(),
                "对照员工沙箱写入失败（exit={code_b:?}）：{}",
                err_b.trim()
            );
        }

        // 2. Execute employee A's frontline probe script under confinement.
        let probe_script = emp_a_ws.join("_preflight_probe.ps1");
        let script_body = concat!(
            "param([string]$OtherWs, [string]$OtherTmp, [string]$Mode)\r\n",
            "$ErrorActionPreference = 'Stop'\r\n",
            "Write-Output ('CWD=' + (Get-Location).Path)\r\n",
            "Write-Output ('TEMP=' + $env:TEMP)\r\n",
            "if ($Mode -eq 'workspace-write') {\r\n",
            "  Set-Content -Path 'own.txt' -Value 'ws-ok' -Encoding UTF8\r\n",
            "  Write-Output ('WS_READ=' + (Get-Content -Path 'own.txt' -Raw).Trim())\r\n",
            "  $tf = Join-Path $env:TEMP 'tmp_ok.txt'\r\n",
            "  Set-Content -Path $tf -Value 'tmp-ok' -Encoding UTF8\r\n",
            "  Write-Output ('TMP_READ=' + (Get-Content -Path $tf -Raw).Trim())\r\n",
            "}\r\n",
            "try {\r\n",
            "  Set-Content -Path (Join-Path $OtherWs 'escape.txt') -Value 'bad' -ErrorAction Stop\r\n",
            "  Write-Output 'OTHER_WS=ALLOW'\r\n",
            "} catch {\r\n",
            "  Write-Output 'OTHER_WS=DENIED'\r\n",
            "}\r\n",
            "try {\r\n",
            "  Set-Content -Path (Join-Path $OtherTmp 'escape.txt') -Value 'bad' -ErrorAction Stop\r\n",
            "  Write-Output 'OTHER_TMP=ALLOW'\r\n",
            "} catch {\r\n",
            "  Write-Output 'OTHER_TMP=DENIED'\r\n",
            "}\r\n",
        );
        fs::write(&probe_script, script_body).context("写入沙箱预检脚本失败")?;

        let script_arg = probe_script.to_string_lossy().into_owned();
        let other_ws_arg = emp_b_ws.to_string_lossy().into_owned();
        let other_tmp_arg = emp_b_tmp.to_string_lossy().into_owned();
        let (code_a, out_a, err_a, job_attached) = self
            .run_confined_probe(
                &runner,
                emp_a_ws,
                emp_a_tmp,
                probe_mode,
                &[
                    "powershell.exe",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    &script_arg,
                    "-OtherWs",
                    &other_ws_arg,
                    "-OtherTmp",
                    &other_tmp_arg,
                    "-Mode",
                    probe_mode,
                ],
            )
            .await?;
        ensure!(
            code_a == Some(0),
            "一线员工沙箱预检失败（mode={probe_mode}, exit={code_a:?}）：stderr={} stdout={}",
            err_a.trim(),
            out_a.trim()
        );

        let mut kv = BTreeMap::new();
        for line in out_a.lines() {
            if let Some((k, v)) = line.trim().split_once('=') {
                kv.insert(k.trim().to_owned(), v.trim().to_owned());
            }
        }
        let verified_cwd = kv.get("CWD").cloned().unwrap_or_default();
        let verified_temp = kv.get("TEMP").cloned().unwrap_or_default();
        ensure!(
            !verified_cwd.is_empty()
                && win_acl::path_contains(emp_a_ws, Path::new(&verified_cwd))
                && win_acl::path_contains(Path::new(&verified_cwd), emp_a_ws),
            "沙箱工作目录校验失败：期望 {}，实际 '{}'",
            emp_a_ws.display(),
            verified_cwd
        );

        let (ws_ok, tmp_ok) = if probe_mode == "workspace-write" {
            let temp_path = Path::new(&verified_temp);
            ensure!(
                !verified_temp.is_empty()
                    && win_acl::path_contains(emp_a_tmp, temp_path)
                    && !win_acl::path_contains(emp_a_ws, temp_path),
                "沙箱临时目录校验失败：期望位于 {} 下且不在工作区 {} 内，实际 '{}'",
                emp_a_tmp.display(),
                emp_a_ws.display(),
                verified_temp
            );
            let w = kv.get("WS_READ").map(String::as_str) == Some("ws-ok")
                && emp_a_ws.join("own.txt").is_file();
            let t = kv.get("TMP_READ").map(String::as_str) == Some("tmp-ok");
            ensure!(w, "员工授权工作区读写校验失败：stdout={}", out_a.trim());
            ensure!(t, "员工独立临时目录读写校验失败：stdout={}", out_a.trim());
            (w, t)
        } else {
            (false, false)
        };

        let other_ws_denied = kv.get("OTHER_WS").map(String::as_str) == Some("DENIED")
            && !emp_b_ws.join("escape.txt").exists();
        let other_tmp_denied = kv.get("OTHER_TMP").map(String::as_str) == Some("DENIED")
            && !emp_b_tmp.join("escape.txt").exists();
        ensure!(
            other_ws_denied && other_tmp_denied,
            "跨员工私有目录隔离校验失败：OTHER_WS={:?}, OTHER_TMP={:?}",
            kv.get("OTHER_WS"),
            kv.get("OTHER_TMP")
        );

        // 3. Verify non-zero child exit code propagates accurately through the sandbox runner.
        let (exit_42, _out_42, err_42, _) = self
            .run_confined_probe(
                &runner,
                emp_a_ws,
                emp_a_tmp,
                probe_mode,
                &["powershell.exe", "-NoProfile", "-Command", "exit 42"],
            )
            .await?;
        ensure!(
            exit_42 == Some(42),
            "沙箱子进程退出码校验失败：期望 42，实际 {:?}（stderr={}）",
            exit_42,
            err_42.trim()
        );
        ensure!(
            job_attached,
            "Windows Job Object 进程树托管未能成功绑定到沙箱子进程"
        );

        Ok(SandboxPreflightReport {
            backend: "dsh".into(),
            permission_mode: probe_mode.to_owned(),
            workspace_dir: emp_a_ws.to_string_lossy().into_owned(),
            temp_root: emp_a_tmp.to_string_lossy().into_owned(),
            verified_cwd,
            verified_temp,
            workspace_write_ok: ws_ok,
            temp_write_ok: tmp_ok,
            cross_employee_write_denied: other_ws_denied && other_tmp_denied,
            exit_code_propagated: true,
            job_object_attached: job_attached,
            isolation_enforced: true,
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

    async fn preflight(&self) -> Result<Value> {
        let report = self.preflight_report().await?;
        let toolchain = self.resolve_toolchain().await?;
        let mut value = serde_json::to_value(report)?;
        if !toolchain.is_empty() {
            value["tools"] = serde_json::to_value(&toolchain.tools)?;
        }
        Ok(value)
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
    read_image_as_runtime_image(path)
}

pub fn read_image_as_runtime_image(path: &Path) -> Result<crate::runtime::RuntimeImage> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= 8 * 1024 * 1024, "preview image too large");
    let mime_type = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => "image/png",
    };
    Ok(crate::runtime::RuntimeImage {
        mime_type: mime_type.into(),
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
            temp_root: None,
            artifacts_root: None,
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

    #[test]
    fn file_url_round_trips_spaces_and_resolves_runner() {
        let root = env::temp_dir().join(format!("dsh-asar-{}", uuid::Uuid::new_v4().simple()));
        let asar = root.join("resources").join("app.asar");
        fs::create_dir_all(asar.parent().unwrap()).unwrap();
        fs::write(&asar, b"stub").unwrap();
        let bin = asar
            .join("dsh")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js");
        let url = path_to_file_url(&bin);
        let decoded = file_url_to_path(&url).unwrap();
        assert_eq!(
            decoded.to_string_lossy().replace('\\', "/"),
            bin.to_string_lossy().replace('\\', "/")
        );
        let runner = resolve_windows_acl_runner_path(&url).unwrap();
        assert!(runner
            .to_string_lossy()
            .replace('\\', "/")
            .ends_with("/@deepseek-ai/dsh-sandbox-windows-acl/lib/runner.js"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prepare_exec_dirs_keeps_temp_root_strictly_outside_workspace() {
        let root = env::temp_dir().join(format!("dsh-dirs-{}", uuid::Uuid::new_v4().simple()));
        let fake = root.join("fake.exe");
        fs::create_dir_all(&root).unwrap();
        fs::write(&fake, b"").unwrap();
        let h = DshHarness::new(DshConfig {
            exe: fake,
            bin_js_url: "file:///fake/bin.js".into(),
            workspace_root: root.join("ws_root"),
            temp_root: None,
            artifacts_root: None,
            base_url: "http://127.0.0.1:18000/v1".into(),
            model: "mock".into(),
            api_key: None,
            effort: None,
            permission_mode: "workspace-write".into(),
            step_timeout: Duration::from_secs(30),
            total_timeout: Duration::from_secs(60),
            acp_pool_size: 1,
        })
        .unwrap();
        let session = RuntimeSession::default();
        let req = RuntimeRequest {
            job_id: "job123456789",
            tier: CapabilityTier::WorkspaceExec,
            system_prompt: "",
            user_prompt: "",
            followup_prompt: None,
            workspace_dir: None,
            shared_files: &[],
            input_mounts: &[],
            images: &[],
            json_schema: None,
            expect_json_object: false,
            close_session_on_finish: false,
        };
        let (_base, ws_dir, tmp_dir, _home) = h.prepare_exec_dirs(&session, &req).unwrap();
        assert!(win_acl::ensure_disjoint_dirs(&ws_dir, &tmp_dir).is_ok());
        assert!(!win_acl::path_contains(&ws_dir, &tmp_dir));
        assert!(!win_acl::path_contains(&tmp_dir, &ws_dir));

        // Also verify fallback when caller supplies a workspace covering base_dir itself.
        let overlapping = root.join("ws_root").join("job123456789");
        let req2 = RuntimeRequest {
            workspace_dir: Some(&overlapping),
            ..req
        };
        let (_base2, ws_dir2, tmp_dir2, _home2) = h.prepare_exec_dirs(&session, &req2).unwrap();
        assert!(win_acl::ensure_disjoint_dirs(&ws_dir2, &tmp_dir2).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn real_windows_dsh_preflight_passes_when_installed() {
        let exe = discover_dsh_executable().or_else(|| {
            let p = PathBuf::from(r"E:\software\dsh\DeepSeek Harness.exe");
            p.is_file().then_some(p)
        });
        let Some(exe) = exe else {
            return;
        };
        let bin_js_url = resolve_bin_js_url(&exe).expect("resolve bin.js");
        let ws_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("tmp")
            .join(format!(
                "dsh-preflight-test-{}",
                uuid::Uuid::new_v4().simple()
            ));
        let h = DshHarness::new(DshConfig {
            exe,
            bin_js_url,
            workspace_root: ws_root.clone(),
            temp_root: None,
            artifacts_root: None,
            base_url: "http://127.0.0.1:18000/v1".into(),
            model: "mock".into(),
            api_key: None,
            effort: None,
            permission_mode: "workspace-write".into(),
            step_timeout: Duration::from_secs(30),
            total_timeout: Duration::from_secs(60),
            acp_pool_size: 1,
        })
        .expect("construct DshHarness");
        let report = h
            .preflight_report()
            .await
            .expect("Windows sandbox preflight on E: drive should pass without admin");
        assert!(report.workspace_write_ok);
        assert!(report.temp_write_ok);
        assert!(report.cross_employee_write_denied);
        assert!(report.exit_code_propagated);
        assert!(report.job_object_attached);
        assert!(report.isolation_enforced);
        let _ = fs::remove_dir_all(&ws_root);
    }
}
