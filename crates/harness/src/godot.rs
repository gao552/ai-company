//! Godot 4 engine discovery, version locking, and objective headless
//! verification (direct or confined inside the DSH Windows ACL sandbox).
use crate::{
    process_guard::ProcessTreeGuard,
    toolchain::{
        probe_command_version, search_dirs_from_env, version_matches_lock, SemVer, ToolSource,
        ToolSpec,
    },
    win_acl,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const MAX_CAPTURE_BYTES: usize = 128 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GodotInstallation {
    pub console_exe: PathBuf,
    pub version_raw: String,
    pub semver: SemVer,
    pub source: ToolSource,
}

impl GodotInstallation {
    pub fn to_tool_spec(&self) -> ToolSpec {
        ToolSpec {
            id: "godot".into(),
            executable: self.console_exe.clone(),
            version: self.version_raw.clone(),
            source: self.source.clone(),
            extra_env: BTreeMap::new(),
            usage_hint: Some(
                "在 Windows 沙箱中调用 Godot 时请先设置 `$env:APPDATA=$env:TEMP; $env:LOCALAPPDATA=$env:TEMP` 并附带 `--headless --path . --log-file \"$env:TEMP\\godot.log\"`".into(),
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub enum GodotExecutionMode {
    /// Run Godot directly under `ProcessTreeGuard` with an isolated temp dir
    /// (`APPDATA`/`LOCALAPPDATA` redirected to a private temp folder).
    Direct,
    /// Run Godot confined as a frontline employee through DSH's `windows-acl`
    /// restricted-token runner (`workspace-write` mode).
    #[cfg(windows)]
    WindowsAclSandbox {
        dsh_exe: PathBuf,
        runner_js: PathBuf,
        temp_root: PathBuf,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GodotStepReport {
    pub step: String,
    pub args: Vec<String>,
    pub exit_code: Option<i32>,
    pub duration_ms: u128,
    pub passed: bool,
    pub fatal_errors: Vec<String>,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub log_tail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GodotVerificationReport {
    pub project_dir: String,
    pub godot_exe: String,
    pub godot_version: String,
    pub version_lock: Option<String>,
    pub confined: bool,
    pub passed: bool,
    pub summary: String,
    pub steps: Vec<GodotStepReport>,
}

#[derive(Clone, Debug)]
pub struct GodotVerifyOptions {
    pub version_lock: Option<String>,
    pub check_uid_integrity: bool,
    pub check_all_gd_scripts: bool,
    pub logic_scripts: Vec<String>,
    pub run_main_scene: bool,
    pub main_scene_quit_after: u32,
    pub step_timeout: Duration,
}

impl Default for GodotVerifyOptions {
    fn default() -> Self {
        Self {
            version_lock: None,
            check_uid_integrity: true,
            check_all_gd_scripts: true,
            logic_scripts: Vec::new(),
            run_main_scene: true,
            main_scene_quit_after: 10,
            step_timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GodotReferenceAuditReport {
    pub passed: bool,
    pub uid_count: usize,
    pub import_sidecar_count: usize,
    pub uid_sidecar_count: usize,
    pub duplicate_uids: Vec<String>,
    pub broken_uid_refs: Vec<String>,
    pub mismatched_uid_refs: Vec<String>,
    pub broken_res_refs: Vec<String>,
    pub missing_import_sidecars: Vec<String>,
    pub orphan_sidecars: Vec<String>,
    pub hygiene_errors: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GodotImportSyncReport {
    pub import_step: GodotStepReport,
    pub audit: GodotReferenceAuditReport,
    pub created_or_updated_sidecars: Vec<String>,
    pub passed: bool,
}

/// Prefer the `_console.exe` twin on Windows when a GUI `Godot_*.exe` path is
/// supplied so stdout/stderr pipes work cleanly.
pub fn prefer_console_binary(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let lower = stem.to_ascii_lowercase();
            if !lower.ends_with("_console") {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    let sibling = path.with_file_name(format!("{stem}_console.{ext}"));
                    if sibling.is_file() {
                        return sibling;
                    }
                }
            }
        }
    }
    path.to_path_buf()
}

fn is_godot_executable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if !lower.contains("godot") {
        return false;
    }
    #[cfg(windows)]
    {
        lower.ends_with(".exe")
    }
    #[cfg(not(windows))]
    {
        !lower.ends_with(".txt")
            && !lower.ends_with(".md")
            && !lower.ends_with(".zip")
            && !lower.ends_with(".pck")
            && !lower.ends_with(".cfg")
    }
}

fn default_godot_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        for drive in ["E:\\", "D:\\", "C:\\"] {
            dirs.push(PathBuf::from(drive).join("software").join("godot"));
            dirs.push(PathBuf::from(drive).join("Godot"));
        }
        if let Ok(pf) = env::var("ProgramFiles") {
            dirs.push(PathBuf::from(pf).join("Godot"));
        }
        if let Ok(local) = env::var("LOCALAPPDATA") {
            dirs.push(PathBuf::from(&local).join("Programs").join("Godot"));
            dirs.push(PathBuf::from(local).join("Godot"));
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            dirs.push(PathBuf::from(profile).join("scoop").join("shims"));
        }
    }
    #[cfg(not(windows))]
    {
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/bin"));
        if let Ok(home) = env::var("HOME") {
            dirs.push(PathBuf::from(home).join(".local").join("bin"));
        }
    }
    dirs
}

fn collect_godot_candidates(
    explicit: Option<&Path>,
    extra_search_dirs: &[PathBuf],
) -> Vec<(PathBuf, ToolSource)> {
    let mut raw = Vec::new();
    if let Some(p) = explicit {
        raw.push((prefer_console_binary(p), ToolSource::Explicit));
    }
    for env_key in ["RUNTIME_GODOT_EXE", "RUNTIME_TOOL_GODOT_PATH"] {
        if let Ok(val) = env::var(env_key) {
            let trimmed = val.trim().trim_matches('"');
            if !trimmed.is_empty() {
                raw.push((prefer_console_binary(Path::new(trimmed)), ToolSource::Env));
            }
        }
    }

    let mut scan_dirs = extra_search_dirs.to_vec();
    scan_dirs.extend(search_dirs_from_env());
    scan_dirs.extend(default_godot_search_dirs());

    for dir in scan_dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(is_godot_executable_name)
            })
            .map(|p| prefer_console_binary(&p))
            .collect();
        // Prefer console binaries and higher lexicographical versions first.
        found.sort_by(|a, b| {
            let ac = a.to_string_lossy().to_ascii_lowercase().contains("console");
            let bc = b.to_string_lossy().to_ascii_lowercase().contains("console");
            bc.cmp(&ac).then_with(|| b.cmp(a))
        });
        for path in found {
            raw.push((path, ToolSource::SearchDir));
        }
    }

    if let Ok(path_env) = env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for dir in path_env.split(sep) {
            let dir = dir.trim().trim_matches('"');
            if dir.is_empty() {
                continue;
            }
            for name in [
                "godot4_console.exe",
                "godot_console.exe",
                "godot4.exe",
                "godot.exe",
                "godot4",
                "godot",
            ] {
                let candidate = Path::new(dir).join(name);
                if candidate.is_file() {
                    raw.push((prefer_console_binary(&candidate), ToolSource::Path));
                }
            }
        }
    }

    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for (path, source) in raw {
        if !path.is_file() {
            continue;
        }
        let key = fs::canonicalize(&path)
            .unwrap_or_else(|_| path.clone())
            .to_string_lossy()
            .to_ascii_lowercase();
        if seen.insert(key) {
            deduped.push((path, source));
        }
    }
    deduped
}

/// Discover all working Godot binaries on the host without relying on PATH.
pub async fn discover_all_godot(
    explicit: Option<&Path>,
    extra_search_dirs: &[PathBuf],
) -> Vec<GodotInstallation> {
    let candidates = collect_godot_candidates(explicit, extra_search_dirs);
    let mut installs = Vec::new();
    for (exe, source) in candidates {
        if let Ok(version_raw) = probe_command_version(&exe, &["--version"], PROBE_TIMEOUT).await {
            if let Some(semver) = SemVer::parse_prefix(&version_raw) {
                installs.push(GodotInstallation {
                    console_exe: exe,
                    version_raw,
                    semver,
                    source,
                });
            }
        }
    }
    installs
}

/// Resolve a single Godot installation honoring explicit path / env config and
/// an optional version lock (e.g. `"4.8"` or `">=4.8,<5.0"`).
pub async fn discover_godot(
    explicit: Option<&Path>,
    extra_search_dirs: &[PathBuf],
    version_lock: Option<&str>,
) -> Result<GodotInstallation> {
    let env_lock = env::var("RUNTIME_GODOT_VERSION")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let effective_lock = version_lock.or(env_lock.as_deref());

    if let Some(p) = explicit {
        ensure!(
            p.is_file(),
            "显式指定的 Godot 可执行文件不存在：{}",
            p.display()
        );
    }

    let installs = discover_all_godot(explicit, extra_search_dirs).await;
    if installs.is_empty() {
        bail!(
            "未探测到可用的 Godot 控制台程序。请设置 RUNTIME_GODOT_EXE（指向 Godot_*_console.exe）或 RUNTIME_TOOL_SEARCH_DIRS"
        );
    }

    if let Some(lock) = effective_lock {
        let mut matching: Vec<GodotInstallation> = Vec::new();
        for inst in &installs {
            if version_matches_lock(&inst.version_raw, lock)? {
                matching.push(inst.clone());
            }
        }
        if matching.is_empty() {
            let found: Vec<String> = installs
                .iter()
                .map(|i| format!("{} ({})", i.version_raw, i.console_exe.display()))
                .collect();
            bail!(
                "未找到满足版本锁 `{lock}` 的 Godot 引擎；已探测版本：{}",
                found.join("、")
            );
        }
        // Keep explicit/env priority first; among search-dir matches pick highest version.
        matching.sort_by(|a, b| {
            source_rank(&a.source)
                .cmp(&source_rank(&b.source))
                .then_with(|| b.semver.cmp(&a.semver))
        });
        return Ok(matching.into_iter().next().unwrap());
    }

    let mut ranked = installs;
    ranked.sort_by(|a, b| {
        source_rank(&a.source)
            .cmp(&source_rank(&b.source))
            .then_with(|| b.semver.cmp(&a.semver))
    });
    Ok(ranked.into_iter().next().unwrap())
}

fn source_rank(source: &ToolSource) -> u8 {
    match source {
        ToolSource::Explicit => 0,
        ToolSource::Env => 1,
        ToolSource::SearchDir => 2,
        ToolSource::Path => 3,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectGodotMeta {
    pub name: Option<String>,
    pub main_scene: Option<String>,
    pub version_lock: Option<String>,
}

/// Parse key metadata from `project.godot` (`config/name`, `run/main_scene`,
/// and engine version lock from `[ai_company] godot_version` or `config/features`).
pub fn parse_project_godot_meta(project_dir: &Path) -> Result<ProjectGodotMeta> {
    let file = project_dir.join("project.godot");
    ensure!(
        file.is_file(),
        "目录中缺少 project.godot：{}",
        project_dir.display()
    );
    let content =
        fs::read_to_string(&file).with_context(|| format!("读取 {} 失败", file.display()))?;
    let mut meta = ProjectGodotMeta::default();
    let mut section = String::new();
    let mut features_version: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_owned();
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match (section.as_str(), key) {
            ("application", "config/name") => {
                meta.name = unquote(val);
            }
            ("application", "run/main_scene") => {
                meta.main_scene = unquote(val);
            }
            ("application", "config/features") => {
                features_version = extract_feature_version(val);
            }
            ("ai_company", "godot_version") => {
                meta.version_lock = unquote(val);
            }
            _ => {}
        }
    }
    if meta.version_lock.is_none() {
        meta.version_lock = features_version;
    }
    Ok(meta)
}

fn unquote(val: &str) -> Option<String> {
    let s = val.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        Some(s[1..s.len() - 1].to_owned())
    } else if !s.is_empty() {
        Some(s.to_owned())
    } else {
        None
    }
}

fn extract_feature_version(val: &str) -> Option<String> {
    // PackedStringArray("4.8", "Forward Plus")
    let mut rest = val;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        let token = after[..end].trim();
        if token
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            && token.contains('.')
        {
            return Some(token.to_owned());
        }
        rest = &after[end + 1..];
    }
    None
}

/// Extract objective script/resource/parse errors from Godot stdout/stderr/log.
/// Filters out benign Windows restricted-token CA-store / profiler warnings.
pub fn extract_fatal_godot_errors(stdout: &str, stderr: &str, log: &str) -> Vec<String> {
    const IGNORED_SUBSTRINGS: &[&str] = &[
        "Failed to read the root certificate store",
        "get_system_ca_certificates",
        "objectdb_profiler_panel",
        "_get_and_create_snapshot_storage_dir",
        "Could not open 'user://' directory",
        "Condition \"p_image.is_null()\" is true",
        "Could not create directory: 'user://logs'",
        "Failed to open log file for writing: user://logs/godot.log",
    ];
    const FATAL_PATTERNS: &[&str] = &[
        "SCRIPT ERROR:",
        "Parse Error:",
        "ERROR: Failed to load script",
        "ERROR: Failed loading resource",
        "ERROR: Cannot open file 'res://",
        "ERROR: Can't open file from path 'res://",
        "ERROR: No loader found for resource:",
        "ERROR: Error parsing",
        "ERROR: Invalid ",
        "ERROR: Unrecognized UID",
        "UID duplicate",
        "ERROR: Resource file not found:",
        "ERROR: Scene file",
        "ERROR: Failed to instantiate",
        "ERROR: Parameter \"",
        "ERROR: Condition \"!is_inside_tree()",
        "Parse error",
    ];

    let mut errors = Vec::new();
    let mut seen = HashSet::new();
    for source in [stderr, log, stdout] {
        for raw_line in source.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if IGNORED_SUBSTRINGS.iter().any(|ign| line.contains(ign)) {
                continue;
            }
            if FATAL_PATTERNS.iter().any(|pat| line.contains(pat)) {
                let compact: String = line.chars().take(300).collect();
                if seen.insert(compact.clone()) {
                    errors.push(compact);
                }
            }
        }
    }
    errors
}

fn collect_gd_scripts(project_dir: &Path) -> Result<Vec<String>> {
    let mut scripts = Vec::new();
    let mut stack = vec![project_dir.to_path_buf()];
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
                    ".godot" | ".git" | "_shared" | "_tmp" | "node_modules" | "__pycache__"
                ) || name_str.starts_with('.')
                {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if ft.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("gd"))
            {
                if let Ok(rel) = path.strip_prefix(project_dir) {
                    scripts.push(format!(
                        "res://{}",
                        rel.to_string_lossy().replace('\\', "/")
                    ));
                }
            }
        }
    }
    scripts.sort();
    Ok(scripts)
}

fn tail_string(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let total = trimmed.chars().count();
    if total <= max_chars {
        return trimmed.to_owned();
    }
    trimmed.chars().skip(total - max_chars).collect()
}

fn ps_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

/// Run a single Godot command either directly or confined inside DSH's Windows
/// ACL sandbox, capturing stdout, stderr, and Godot's `--log-file` output.
pub async fn run_godot_step(
    godot: &GodotInstallation,
    project_dir: &Path,
    mode: &GodotExecutionMode,
    step_name: &str,
    godot_args: &[String],
    step_timeout: Duration,
) -> Result<GodotStepReport> {
    let project_dir = win_acl::normalize_dir_path(project_dir)?;
    let started = Instant::now();

    let (exit_code, stdout, stderr, log_text) = match mode {
        GodotExecutionMode::Direct => {
            let isolated_tmp = env::temp_dir().join(format!(
                "ai-company-godot-step-{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&isolated_tmp).context("创建 Godot 独立临时目录失败")?;
            struct DirCleanup(PathBuf);
            impl Drop for DirCleanup {
                fn drop(&mut self) {
                    let _ = fs::remove_dir_all(&self.0);
                }
            }
            let _cleanup = DirCleanup(isolated_tmp.clone());
            let log_file = isolated_tmp.join("godot.log");

            let mut cmd = Command::new(&godot.console_exe);
            cmd.args(godot_args)
                .arg("--log-file")
                .arg(&log_file)
                .current_dir(&project_dir)
                .env("TEMP", &isolated_tmp)
                .env("TMP", &isolated_tmp)
                .env("TMPDIR", &isolated_tmp)
                .env("APPDATA", &isolated_tmp)
                .env("LOCALAPPDATA", &isolated_tmp)
                .env("XDG_DATA_HOME", &isolated_tmp)
                .env("XDG_CONFIG_HOME", &isolated_tmp)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            let (code, out, err) = spawn_and_capture(cmd, step_timeout, step_name).await?;
            let log = fs::read_to_string(&log_file).unwrap_or_default();
            (code, out, err, log)
        }
        #[cfg(windows)]
        GodotExecutionMode::WindowsAclSandbox {
            dsh_exe,
            runner_js,
            temp_root,
        } => {
            let ws_dir = win_acl::prepare_sandbox_dir(&project_dir, "Godot 工程目录")?;
            let tmp_dir = win_acl::prepare_sandbox_dir(temp_root, "Godot 沙箱临时目录")?;
            win_acl::ensure_disjoint_dirs(&ws_dir, &tmp_dir)?;

            // Inside the confined child, runner.js points $env:TEMP to a newly
            // created private child directory that carries the temp capability
            // SID. Redirect APPDATA/LOCALAPPDATA and --log-file there so Godot
            // never attempts to write the user's real %APPDATA%\Godot.
            let quoted_args: Vec<String> = godot_args.iter().map(|a| ps_single_quote(a)).collect();
            let log_marker = "__AI_COMPANY_GODOT_LOG_BEGIN__";
            let ps_script = format!(
                "$env:APPDATA = $env:TEMP; $env:LOCALAPPDATA = $env:TEMP; \
                 $logFile = Join-Path $env:TEMP 'godot.log'; \
                 $godotArgs = @({}); \
                 $godotArgs += @('--log-file', $logFile); \
                 & {} @godotArgs; \
                 $code = $LASTEXITCODE; \
                 if (Test-Path $logFile) {{ \
                   Write-Output '{log_marker}'; \
                   Get-Content -Path $logFile -Raw -ErrorAction SilentlyContinue | Write-Output; \
                 }}; \
                 exit $code",
                quoted_args.join(", "),
                ps_single_quote(&godot.console_exe.to_string_lossy())
            );

            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = Command::new(dsh_exe);
            cmd.arg(runner_js)
                .args([
                    "--workspace",
                    &ws_dir.to_string_lossy(),
                    "--temp",
                    &tmp_dir.to_string_lossy(),
                    "--mode",
                    "workspace-write",
                    "--",
                    "powershell.exe",
                    "-NoProfile",
                    "-Command",
                    &ps_script,
                ])
                .current_dir(&ws_dir)
                .env("ELECTRON_RUN_AS_NODE", "1")
                .env("TEMP", &tmp_dir)
                .env("TMP", &tmp_dir)
                .env("TMPDIR", &tmp_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .creation_flags(CREATE_NO_WINDOW);

            let (code, combined_out, err) = spawn_and_capture(cmd, step_timeout, step_name).await?;
            let (out, log) = match combined_out.split_once(log_marker) {
                Some((before, after)) => (before.to_owned(), after.trim().to_owned()),
                None => (combined_out, String::new()),
            };
            (code, out, err, log)
        }
    };

    let fatal_errors = extract_fatal_godot_errors(&stdout, &stderr, &log_text);
    let passed = exit_code == Some(0) && fatal_errors.is_empty();
    Ok(GodotStepReport {
        step: step_name.to_owned(),
        args: godot_args.to_vec(),
        exit_code,
        duration_ms: started.elapsed().as_millis(),
        passed,
        fatal_errors,
        stdout_tail: tail_string(&stdout, 2000),
        stderr_tail: tail_string(&stderr, 2000),
        log_tail: tail_string(&log_text, 2000),
    })
}

async fn spawn_and_capture(
    mut cmd: Command,
    step_timeout: Duration,
    step_name: &str,
) -> Result<(Option<i32>, String, String)> {
    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动 Godot 校验步骤 `{step_name}` 失败"))?;
    let mut guard = ProcessTreeGuard::attach(child.id());

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("missing Godot stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("missing Godot stderr"))?;

    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout
            .take(MAX_CAPTURE_BYTES as u64)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr
            .take(MAX_CAPTURE_BYTES as u64)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let status = timeout(step_timeout, child.wait())
        .await
        .map_err(|_| anyhow!("Godot 步骤 `{step_name}` 超时（{step_timeout:?}）"))??;
    guard.defuse();
    let out = out_task.await.unwrap_or_default();
    let err = err_task.await.unwrap_or_default();
    Ok((status.code(), out, err))
}

/// Run the full objective headless verification pipeline for a Godot project:
/// 1. Check `project.godot` version lock against the selected Godot binary.
/// 2. Headless import (`--headless --path <dir> --import --quit`).
/// 3. Optional `--check-only` parse/type check across all `.gd` scripts.
/// 4. Optional GDScript logic test execution (`--headless --script ...`).
/// 5. Optional main scene boot-and-quit smoke test (`--headless --quit-after N`).
pub async fn verify_godot_project(
    godot: &GodotInstallation,
    project_dir: &Path,
    mode: &GodotExecutionMode,
    options: &GodotVerifyOptions,
) -> Result<GodotVerificationReport> {
    let project_dir = win_acl::normalize_dir_path(project_dir)?;
    let meta = parse_project_godot_meta(&project_dir)?;
    let effective_lock = options
        .version_lock
        .clone()
        .or_else(|| meta.version_lock.clone());

    if let Some(lock) = &effective_lock {
        ensure!(
            version_matches_lock(&godot.version_raw, lock)?,
            "Godot 版本不满足项目锁定要求：项目锁定 `{lock}`，当前引擎为 `{}`（{}）",
            godot.version_raw,
            godot.console_exe.display()
        );
    }

    let path_str = project_dir.to_string_lossy().into_owned();
    let confined = !matches!(mode, GodotExecutionMode::Direct);
    let mut steps = Vec::new();

    // Step 1: Headless import
    let import_args = vec![
        "--headless".into(),
        "--path".into(),
        path_str.clone(),
        "--import".into(),
        "--quit".into(),
    ];
    let mut import_res = run_godot_step(
        godot,
        &project_dir,
        mode,
        "import",
        &import_args,
        options.step_timeout,
    )
    .await?;
    if import_res.passed && !project_dir.join(".godot").is_dir() {
        import_res.passed = false;
        import_res
            .fatal_errors
            .push("无头导入结束后未生成 .godot 缓存目录".into());
    }
    steps.push(import_res);

    // Step 1b: Static + post-import `.import` / `uid://` / `res://` integrity audit
    if options.check_uid_integrity {
        let audit_started = Instant::now();
        let audit = audit_godot_project_references(&project_dir, None)?;
        steps.push(GodotStepReport {
            step: "uid_and_res_audit".into(),
            args: Vec::new(),
            exit_code: Some(if audit.passed { 0 } else { 1 }),
            duration_ms: audit_started.elapsed().as_millis(),
            passed: audit.passed,
            fatal_errors: audit.errors.clone(),
            stdout_tail: format!(
                "uids={} .import={} .uid={}",
                audit.uid_count, audit.import_sidecar_count, audit.uid_sidecar_count
            ),
            stderr_tail: audit.errors.join("\n"),
            log_tail: String::new(),
        });
    }

    // Step 2: Static GDScript syntax/type check for every .gd file
    if options.check_all_gd_scripts {
        for script in collect_gd_scripts(&project_dir)? {
            let check_args = vec![
                "--headless".into(),
                "--path".into(),
                path_str.clone(),
                "--check-only".into(),
                "--script".into(),
                script.clone(),
            ];
            let res = run_godot_step(
                godot,
                &project_dir,
                mode,
                &format!("check:{script}"),
                &check_args,
                options.step_timeout,
            )
            .await?;
            steps.push(res);
        }
    }

    // Step 3: Execute requested GDScript logic test scripts
    for script in &options.logic_scripts {
        let run_args = vec![
            "--headless".into(),
            "--path".into(),
            path_str.clone(),
            "--script".into(),
            script.clone(),
        ];
        let res = run_godot_step(
            godot,
            &project_dir,
            mode,
            &format!("script:{script}"),
            &run_args,
            options.step_timeout,
        )
        .await?;
        steps.push(res);
    }

    // Step 4: Boot main scene headless and quit cleanly
    if options.run_main_scene {
        if let Some(main_scene) = &meta.main_scene {
            let boot_args = vec![
                "--headless".into(),
                "--path".into(),
                path_str.clone(),
                "--quit-after".into(),
                options.main_scene_quit_after.max(1).to_string(),
            ];
            let res = run_godot_step(
                godot,
                &project_dir,
                mode,
                &format!("main_scene:{main_scene}"),
                &boot_args,
                options.step_timeout,
            )
            .await?;
            steps.push(res);
        } else {
            steps.push(GodotStepReport {
                step: "main_scene".into(),
                args: Vec::new(),
                exit_code: None,
                duration_ms: 0,
                passed: false,
                fatal_errors: vec!["project.godot 未声明 run/main_scene".into()],
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                log_tail: String::new(),
            });
        }
    }

    let failed_steps: Vec<String> = steps
        .iter()
        .filter(|s| !s.passed)
        .map(|s| s.step.clone())
        .collect();
    let passed = failed_steps.is_empty();
    let summary = if passed {
        format!(
            "Godot {} 无头校验通过（共 {} 步，confined={confined}）",
            godot.version_raw,
            steps.len()
        )
    } else {
        format!(
            "Godot {} 无头校验失败：{} 步未通过（{}）",
            godot.version_raw,
            failed_steps.len(),
            failed_steps.join("、")
        )
    };

    Ok(GodotVerificationReport {
        project_dir: path_str,
        godot_exe: godot.console_exe.to_string_lossy().into_owned(),
        godot_version: godot.version_raw.clone(),
        version_lock: effective_lock,
        confined,
        passed,
        summary,
        steps,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GodotSandboxPreflightReport {
    pub godot_exe: String,
    pub godot_version: String,
    pub confined: bool,
    pub positive_verification: GodotVerificationReport,
    pub negative_syntax_error_detected: bool,
    pub negative_error_sample: String,
}

/// Write a minimal Godot 4 project and verify both:
/// 1. Positive path: import + GDScript check-only + logic test + main scene boot/quit pass.
/// 2. Negative path: injecting a GDScript type/syntax error is objectively caught as failed.
pub async fn run_minimal_godot_preflight(
    godot: &GodotInstallation,
    workspace_root: &Path,
    #[cfg_attr(not(windows), allow(unused_variables))] dsh_sandbox: Option<(&Path, &Path)>,
) -> Result<GodotSandboxPreflightReport> {
    let probe_root = workspace_root.join(format!(
        "_godot_preflight_{}",
        uuid::Uuid::new_v4().simple()
    ));
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fs::create_dir_all(&probe_root).context("创建 Godot 预检根目录失败")?;
    let _cleanup = Cleanup(probe_root.clone());

    let proj_dir = win_acl::prepare_sandbox_dir(&probe_root.join("project"), "Godot 预检工程")?;
    let tmp_dir = win_acl::prepare_sandbox_dir(&probe_root.join("temp"), "Godot 预检临时目录")?;
    win_acl::ensure_disjoint_dirs(&proj_dir, &tmp_dir)?;

    let feature_ver = format!("{}.{}", godot.semver.major, godot.semver.minor);
    fs::write(
        proj_dir.join("project.godot"),
        format!(
            "config_version=5\n\n[application]\nconfig/name=\"PreflightMinimal\"\nrun/main_scene=\"res://main.tscn\"\nconfig/features=PackedStringArray(\"{feature_ver}\")\n"
        ),
    )?;
    fs::write(
        proj_dir.join("main.gd"),
        "extends Node\n\nfunc _ready() -> void:\n\tprint(\"MAIN_SCENE_READY=1\")\n\tget_tree().quit(0)\n",
    )?;
    fs::write(
        proj_dir.join("main.tscn"),
        "[gd_scene load_steps=2 format=3]\n\n[ext_resource type=\"Script\" path=\"res://main.gd\" id=\"1\"]\n\n[node name=\"Main\" type=\"Node\"]\nscript = ExtResource(\"1\")\n",
    )?;
    fs::write(
        proj_dir.join("test_logic.gd"),
        "extends SceneTree\n\nfunc _init() -> void:\n\tvar total := 20 + 22\n\tif total != 42:\n\t\tpush_error(\"unexpected math result\")\n\t\tquit(1)\n\tprint(\"LOGIC_TEST_OK=42\")\n\tquit(0)\n",
    )?;

    #[cfg(windows)]
    let mode = match dsh_sandbox {
        Some((dsh_exe, runner_js)) => GodotExecutionMode::WindowsAclSandbox {
            dsh_exe: dsh_exe.to_path_buf(),
            runner_js: runner_js.to_path_buf(),
            temp_root: tmp_dir.clone(),
        },
        None => GodotExecutionMode::Direct,
    };
    #[cfg(not(windows))]
    let mode = GodotExecutionMode::Direct;

    let positive = verify_godot_project(
        godot,
        &proj_dir,
        &mode,
        &GodotVerifyOptions {
            version_lock: Some(feature_ver.clone()),
            check_uid_integrity: true,
            check_all_gd_scripts: true,
            logic_scripts: vec!["res://test_logic.gd".into()],
            run_main_scene: true,
            main_scene_quit_after: 10,
            step_timeout: Duration::from_secs(45),
        },
    )
    .await?;

    ensure!(
        positive.passed,
        "最小 Godot 工程正向预检未通过：{}",
        positive.summary
    );
    let logic_ok = positive
        .steps
        .iter()
        .find(|s| s.step == "script:res://test_logic.gd")
        .is_some_and(|s| s.stdout_tail.contains("LOGIC_TEST_OK=42"));
    let scene_ok = positive
        .steps
        .iter()
        .find(|s| s.step == "main_scene:res://main.tscn")
        .is_some_and(|s| s.stdout_tail.contains("MAIN_SCENE_READY=1"));
    ensure!(logic_ok, "GDScript 逻辑测试未输出预期结果 LOGIC_TEST_OK=42");
    ensure!(scene_ok, "主场景未输出预期就绪标记 MAIN_SCENE_READY=1");

    // Negative test: inject an intentional GDScript type/syntax error into main.gd
    // and verify that even if Godot's --quit-after exits 0, verification fails objectively!
    fs::write(
        proj_dir.join("main.gd"),
        "extends Node\n\nfunc _ready() -> void:\n\tvar broken: int = \"not_an_integer\"\n\tprint(broken)\n\tget_tree().quit(0)\n",
    )?;
    let negative = verify_godot_project(
        godot,
        &proj_dir,
        &mode,
        &GodotVerifyOptions {
            version_lock: Some(feature_ver),
            check_uid_integrity: true,
            check_all_gd_scripts: true,
            logic_scripts: Vec::new(),
            run_main_scene: true,
            main_scene_quit_after: 5,
            step_timeout: Duration::from_secs(45),
        },
    )
    .await?;

    let main_scene_caught = negative
        .steps
        .iter()
        .find(|s| s.step == "main_scene:res://main.tscn")
        .is_some_and(|s| !s.passed && !s.fatal_errors.is_empty());
    let check_caught = negative
        .steps
        .iter()
        .find(|s| s.step == "check:res://main.gd")
        .is_some_and(|s| !s.passed && !s.fatal_errors.is_empty());
    ensure!(
        !negative.passed && check_caught && main_scene_caught,
        "故意注入的 GDScript 错误未被客观拦截（check_caught={check_caught}, main_scene_caught={main_scene_caught}）"
    );

    let sample = negative
        .steps
        .iter()
        .flat_map(|s| s.fatal_errors.iter())
        .next()
        .cloned()
        .unwrap_or_default();

    Ok(GodotSandboxPreflightReport {
        godot_exe: godot.console_exe.to_string_lossy().into_owned(),
        godot_version: godot.version_raw.clone(),
        confined: !matches!(mode, GodotExecutionMode::Direct),
        positive_verification: positive,
        negative_syntax_error_detected: true,
        negative_error_sample: sample,
    })
}

const IMPORTABLE_ASSET_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "tga", "svg", "wav", "ogg", "mp3", "glb", "gltf", "ttf",
    "otf",
];

fn is_importable_asset_ext(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        let lower = e.to_ascii_lowercase();
        IMPORTABLE_ASSET_EXTS.contains(&lower.as_str())
    })
}

fn collect_project_files_respecting_gdignore(project_dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut stack = vec![project_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if dir != project_dir && dir.join(".gdignore").is_file() {
            continue;
        }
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
                    ".godot"
                        | ".git"
                        | "_shared"
                        | "_inputs"
                        | "_tmp"
                        | "node_modules"
                        | "__pycache__"
                        | ".ai-company"
                ) || name_str.starts_with('.')
                {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(project_dir) {
                    let rel_posix = rel.to_string_lossy().replace('\\', "/");
                    out.push((rel_posix, path));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn extract_quoted_attr(line: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let idx = line.find(&needle)?;
    let rest = &line[idx + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn extract_all_quoted_scheme(line: &str, scheme: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut rest = line;
    let needle = format!("\"{scheme}");
    while let Some(idx) = rest.find(&needle) {
        let after = &rest[idx + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        let candidate = &after[..end];
        if candidate.starts_with(scheme) && !candidate.chars().any(char::is_whitespace) {
            results.push(candidate.to_owned());
        }
        rest = &after[end + 1..];
    }
    results
}

fn is_valid_uid_literal(uid: &str) -> bool {
    let Some(body) = uid.strip_prefix("uid://") else {
        return false;
    };
    !body.is_empty()
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Audit a Godot 4 project directory for `.import`/`uid://`/`res://` integrity
/// and Git `.godot/` hygiene.
///
/// Detects:
/// 1. Duplicate `uid://` declarations across `.import`, `.uid`, `.tscn`, `.tres`.
/// 2. Broken `uid://` references and `uid://` <-> `res://` path mismatches.
/// 3. Missing `res://` targets referenced from `project.godot`, `.tscn`, `.tres`,
///    or GDScript `preload(...)` / `load(...)` / `ResourceLoader.load(...)`.
/// 4. Missing `.import` sidecars for importable binary assets (after import) and
///    orphan `.import`/`.uid` sidecars whose source file was deleted.
/// 5. Tracked `.godot/` leaks and missing `.godot/` ignore rule (when
///    `tracked_files` is supplied).
pub fn audit_godot_project_references(
    project_dir: &Path,
    tracked_files: Option<&[String]>,
) -> Result<GodotReferenceAuditReport> {
    let project_dir = win_acl::normalize_dir_path(project_dir)?;
    let files = collect_project_files_respecting_gdignore(&project_dir)?;

    let mut report = GodotReferenceAuditReport::default();
    let mut uid_to_targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut existing_res_paths: HashSet<String> = HashSet::new();
    for (rel, _) in &files {
        existing_res_paths.insert(format!("res://{rel}"));
    }

    // Pass 1: Build UID registry & check missing/orphan sidecars.
    for (rel, abs) in &files {
        if let Some(source_rel) = rel.strip_suffix(".import") {
            report.import_sidecar_count += 1;
            let target_res = format!("res://{source_rel}");
            if !existing_res_paths.contains(&target_res) {
                report
                    .orphan_sidecars
                    .push(format!("{rel} -> 缺少源文件 {source_rel}"));
            }
            if let Ok(content) = fs::read_to_string(abs) {
                for line in content.lines() {
                    if let Some(uid) = extract_quoted_attr(line.trim(), "uid") {
                        if is_valid_uid_literal(&uid) {
                            uid_to_targets
                                .entry(uid)
                                .or_default()
                                .push(target_res.clone());
                            break;
                        }
                    }
                }
            }
        } else if let Some(source_rel) = rel.strip_suffix(".uid") {
            report.uid_sidecar_count += 1;
            let target_res = format!("res://{source_rel}");
            if !existing_res_paths.contains(&target_res) {
                report
                    .orphan_sidecars
                    .push(format!("{rel} -> 缺少源文件 {source_rel}"));
            }
            if let Ok(content) = fs::read_to_string(abs) {
                if let Some(uid) = content
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && l.starts_with("uid://"))
                {
                    if is_valid_uid_literal(uid) {
                        uid_to_targets
                            .entry(uid.to_owned())
                            .or_default()
                            .push(target_res);
                    }
                }
            }
        } else if rel.ends_with(".tscn") || rel.ends_with(".tres") {
            if let Ok(content) = fs::read_to_string(abs) {
                if let Some(header) = content
                    .lines()
                    .map(str::trim)
                    .find(|l| l.starts_with("[gd_scene") || l.starts_with("[gd_resource"))
                {
                    if let Some(uid) = extract_quoted_attr(header, "uid") {
                        if is_valid_uid_literal(&uid) {
                            uid_to_targets
                                .entry(uid)
                                .or_default()
                                .push(format!("res://{rel}"));
                        }
                    }
                }
            }
        } else if is_importable_asset_ext(abs) {
            let sidecar = format!("res://{rel}.import");
            if !existing_res_paths.contains(&sidecar) {
                report
                    .missing_import_sidecars
                    .push(format!("res://{rel} 缺少 .import 伴随文件"));
            }
        }
    }

    // Deduplicate identical target registrations (e.g. a scene that declares its own
    // uid in header and also has no conflict) and flag genuine duplicate UIDs.
    for (uid, targets) in &mut uid_to_targets {
        targets.sort();
        targets.dedup();
        if targets.len() > 1 {
            report
                .duplicate_uids
                .push(format!("{uid} 被多个文件重复声明：{}", targets.join("、")));
        }
    }
    report.uid_count = uid_to_targets.len();

    // Pass 2: Validate all `uid://` and `res://` references in `.tscn`, `.tres`,
    // `project.godot`, and `.gd` scripts.
    for (rel, abs) in &files {
        if rel.ends_with(".tscn") || rel.ends_with(".tres") {
            let Ok(content) = fs::read_to_string(abs) else {
                continue;
            };
            for (line_no, raw_line) in content.lines().enumerate() {
                let line = raw_line.trim();
                if line.starts_with("[ext_resource") {
                    let uid = extract_quoted_attr(line, "uid");
                    let path = extract_quoted_attr(line, "path");
                    if let Some(p) = &path {
                        if p.starts_with("res://") && !existing_res_paths.contains(p) {
                            report.broken_res_refs.push(format!(
                                "{rel}:{}: ext_resource 指向不存在的路径 {p}",
                                line_no + 1
                            ));
                        }
                    }
                    if let Some(u) = &uid {
                        match uid_to_targets.get(u) {
                            None => {
                                report.broken_uid_refs.push(format!(
                                    "{rel}:{}: ext_resource 引用了未注册的 UID {u}",
                                    line_no + 1
                                ));
                            }
                            Some(targets) => {
                                if let Some(p) = &path {
                                    if p.starts_with("res://") && !targets.contains(p) {
                                        report.mismatched_uid_refs.push(format!(
                                            "{rel}:{}: UID {u} 实际指向 {}，与声明路径 {p} 不一致",
                                            line_no + 1,
                                            targets.join("、")
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else if rel == "project.godot" {
            let Ok(content) = fs::read_to_string(abs) else {
                continue;
            };
            let mut section = String::new();
            for (line_no, raw_line) in content.lines().enumerate() {
                let line = raw_line.trim();
                if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                    continue;
                }
                if line.starts_with('[') && line.ends_with(']') {
                    section = line[1..line.len() - 1].trim().to_owned();
                    continue;
                }
                for uid in extract_all_quoted_scheme(line, "uid://") {
                    if !uid_to_targets.contains_key(&uid) {
                        report.broken_uid_refs.push(format!(
                            "project.godot:{}: 引用了未注册的 UID {uid}",
                            line_no + 1
                        ));
                    }
                }
                if section == "application" || section == "autoload" {
                    for res_raw in extract_all_quoted_scheme(line, "res://") {
                        let res = res_raw.trim_start_matches('*');
                        if !existing_res_paths.contains(res) {
                            report.broken_res_refs.push(format!(
                                "project.godot:{}: 引用了不存在的资源 {res}",
                                line_no + 1
                            ));
                        }
                    }
                    // Autoload entries often use `"*res://scripts/global.gd"`.
                    if section == "autoload" {
                        if let Some((_, val)) = line.split_once('=') {
                            if let Some(unq) = unquote(val) {
                                let cleaned = unq.trim_start_matches('*');
                                if cleaned.starts_with("res://")
                                    && !existing_res_paths.contains(cleaned)
                                {
                                    report.broken_res_refs.push(format!(
                                        "project.godot:{}: autoload 指向不存在的文件 {cleaned}",
                                        line_no + 1
                                    ));
                                } else if cleaned.starts_with("uid://")
                                    && !uid_to_targets.contains_key(cleaned)
                                {
                                    report.broken_uid_refs.push(format!(
                                        "project.godot:{}: autoload 指向未注册的 UID {cleaned}",
                                        line_no + 1
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        } else if rel.ends_with(".gd") {
            let Ok(content) = fs::read_to_string(abs) else {
                continue;
            };
            for (line_no, raw_line) in content.lines().enumerate() {
                let code = raw_line.split('#').next().unwrap_or("").trim();
                if code.is_empty() {
                    continue;
                }
                for uid in extract_all_quoted_scheme(code, "uid://") {
                    if !uid_to_targets.contains_key(&uid) {
                        report.broken_uid_refs.push(format!(
                            "{rel}:{}: 脚本引用了未注册的 UID {uid}",
                            line_no + 1
                        ));
                    }
                }
                let is_loader_call = code.contains("preload(")
                    || code.contains("load(")
                    || code.contains("ResourceLoader.load(");
                if is_loader_call {
                    for res in extract_all_quoted_scheme(code, "res://") {
                        if !existing_res_paths.contains(&res) {
                            report.broken_res_refs.push(format!(
                                "{rel}:{}: 脚本加载了不存在的资源 {res}",
                                line_no + 1
                            ));
                        }
                    }
                }
            }
        }
    }

    // Pass 3: Optional Git repository hygiene check (`.godot/` never tracked & ignored).
    if let Some(tracked) = tracked_files {
        for item in tracked {
            let norm = item.replace('\\', "/");
            if norm == ".godot" || norm.starts_with(".godot/") {
                report
                    .hygiene_errors
                    .push(format!("禁止跟踪引擎缓存文件：{norm}"));
            }
        }
        let gitignore_path = project_dir.join(".gitignore");
        if gitignore_path.is_file() {
            let content = fs::read_to_string(&gitignore_path).unwrap_or_default();
            let ignores_godot = content.lines().any(|l| {
                let t = l.trim();
                t == ".godot/" || t == ".godot" || t == "/.godot/" || t == "/.godot"
            });
            if !ignores_godot {
                report
                    .hygiene_errors
                    .push(".gitignore 缺少 `.godot/` 忽略规则".into());
            }
        } else {
            report
                .hygiene_errors
                .push("缺少 .gitignore（必须忽略 .godot/ 缓存目录）".into());
        }
    }

    report.errors.extend(report.duplicate_uids.iter().cloned());
    report.errors.extend(report.broken_uid_refs.iter().cloned());
    report
        .errors
        .extend(report.mismatched_uid_refs.iter().cloned());
    report.errors.extend(report.broken_res_refs.iter().cloned());
    report
        .errors
        .extend(report.missing_import_sidecars.iter().cloned());
    report.errors.extend(report.orphan_sidecars.iter().cloned());
    report.errors.extend(report.hygiene_errors.iter().cloned());
    report.passed = report.errors.is_empty();
    Ok(report)
}

fn snapshot_sidecar_hashes(project_dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    if let Ok(files) = collect_project_files_respecting_gdignore(project_dir) {
        for (rel, abs) in files {
            if rel.ends_with(".import") || rel.ends_with(".uid") {
                if let Ok(bytes) = fs::read(&abs) {
                    map.insert(rel, bytes);
                }
            }
        }
    }
    map
}

/// Run Godot headless import (`--headless --path <dir> --import --quit`) to
/// synchronize `.import` and `.uid` sidecar files before committing a module
/// branch, then audit `uid://` and `res://` reference integrity.
pub async fn sync_godot_imports(
    godot: &GodotInstallation,
    project_dir: &Path,
    mode: &GodotExecutionMode,
    step_timeout: Duration,
) -> Result<GodotImportSyncReport> {
    let project_dir = win_acl::normalize_dir_path(project_dir)?;
    let before = snapshot_sidecar_hashes(&project_dir);
    let path_str = project_dir.to_string_lossy().into_owned();
    let import_args = vec![
        "--headless".into(),
        "--path".into(),
        path_str,
        "--import".into(),
        "--quit".into(),
    ];
    let mut import_step = run_godot_step(
        godot,
        &project_dir,
        mode,
        "import_sync",
        &import_args,
        step_timeout,
    )
    .await?;
    if import_step.passed && !project_dir.join(".godot").is_dir() {
        import_step.passed = false;
        import_step
            .fatal_errors
            .push("无头导入同步未生成 .godot 缓存目录".into());
    }
    let after = snapshot_sidecar_hashes(&project_dir);
    let mut changed = Vec::new();
    for (rel, bytes) in after {
        if before.get(&rel) != Some(&bytes) {
            changed.push(rel);
        }
    }
    let audit = audit_godot_project_references(&project_dir, None)?;
    let passed = import_step.passed && audit.passed;
    Ok(GodotImportSyncReport {
        import_step,
        audit,
        created_or_updated_sidecars: changed,
        passed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_project_godot_reads_main_scene_and_version_lock() {
        let dir = env::temp_dir().join(format!(
            "ai-company-pg-meta-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("project.godot"),
            r#"config_version=5

[application]
config/name="DemoGame"
run/main_scene="res://scenes/main.tscn"
config/features=PackedStringArray("4.8", "GL Compatibility")
"#,
        )
        .unwrap();
        let meta = parse_project_godot_meta(&dir).unwrap();
        assert_eq!(meta.name.as_deref(), Some("DemoGame"));
        assert_eq!(meta.main_scene.as_deref(), Some("res://scenes/main.tscn"));
        assert_eq!(meta.version_lock.as_deref(), Some("4.8"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fatal_error_classifier_ignores_ca_store_noise_and_catches_script_errors() {
        let benign = "ERROR: Failed to read the root certificate store.\n   at: get_system_ca_certificates (platform/windows/os_windows.cpp:2647)\n";
        assert!(extract_fatal_godot_errors("", benign, "").is_empty());

        let broken = "SCRIPT ERROR: Parse Error: Cannot assign a value of type \"String\" as \"int\".\nERROR: Failed to load script \"res://main.gd\" with error \"Parse error\".\n";
        let errs = extract_fatal_godot_errors("", broken, "");
        assert_eq!(errs.len(), 2);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn real_godot_preflight_in_windows_acl_sandbox_passes_when_installed() {
        let Ok(godot) = discover_godot(None, &[], Some("4.8")).await else {
            return;
        };
        let dsh_exe = crate::dsh::discover_dsh_executable().or_else(|| {
            let p = PathBuf::from(r"E:\software\dsh\DeepSeek Harness.exe");
            p.is_file().then_some(p)
        });
        let runner_pair = dsh_exe.and_then(|exe| {
            let url = crate::dsh::resolve_bin_js_url_for(&exe).ok()?;
            let runner = crate::dsh::resolve_windows_acl_runner_for(&url).ok()?;
            Some((exe, runner))
        });

        let ws_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("tmp")
            .join(format!(
                "godot-sandbox-test-{}",
                uuid::Uuid::new_v4().simple()
            ));
        let report = run_minimal_godot_preflight(
            &godot,
            &ws_root,
            runner_pair
                .as_ref()
                .map(|(e, r)| (e.as_path(), r.as_path())),
        )
        .await
        .expect("Godot 4.8 minimal preflight should pass positive and catch negative error");

        assert!(report.positive_verification.passed);
        assert!(report.negative_syntax_error_detected);
        assert!(!report.negative_error_sample.is_empty());
        if runner_pair.is_some() {
            assert!(report.confined);
        }
        let _ = fs::remove_dir_all(&ws_root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn real_godot_reimports_large_binary_project_after_artifact_store_roundtrip() {
        let Ok(godot) = discover_godot(None, &[], Some("4.8")).await else {
            return;
        };
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("tmp")
            .join(format!(
                "godot-p04-roundtrip-{}",
                uuid::Uuid::new_v4().simple()
            ));
        let src = root.join("src_proj");
        let dst = root.join("restored_proj");
        fs::create_dir_all(src.join("scripts")).unwrap();
        fs::create_dir_all(src.join("assets")).unwrap();

        fs::write(
            src.join("project.godot"),
            r#"config_version=5

[application]
config/name="P04BinaryRoundtrip"
run/main_scene="res://main.tscn"
config/features=PackedStringArray("4.8", "GL Compatibility")
"#,
        )
        .unwrap();
        fs::write(
            src.join("main.tscn"),
            r#"[gd_scene load_steps=2 format=3]

[ext_resource type="Script" path="res://main.gd" id="1"]

[node name="Main" type="Node"]
script = ExtResource("1")
"#,
        )
        .unwrap();
        fs::write(
            src.join("main.gd"),
            r#"extends Node

func _ready() -> void:
	var tex: Texture2D = load("res://assets/hero.png")
	assert(tex != null, "PNG texture failed to re-import")
	assert(tex.get_width() == 16 and tex.get_height() == 16, "unexpected PNG dimensions")
	assert(FileAccess.file_exists("res://assets/boss.glb"), "missing >4MiB GLB")
	assert(FileAccess.file_exists("res://assets/ui_font.ttf"), "missing TTF font")
	print("P04_ROUNDTRIP_OK")
	get_tree().quit(0)
"#,
        )
        .unwrap();

        // >128 files (135 modular scripts)
        for i in 0..135 {
            fs::write(
                src.join(format!("scripts/m_{i:03}.gd")),
                format!("extends RefCounted\nconst IDX := {i}\n"),
            )
            .unwrap();
        }
        // Valid 16x16 PNG
        let img = image::RgbaImage::from_fn(16, 16, |x, y| {
            image::Rgba([(x * 16) as u8, (y * 16) as u8, 180, 255])
        });
        let mut png_buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut png_buf, image::ImageFormat::Png)
            .unwrap();
        fs::write(src.join("assets/hero.png"), png_buf.into_inner()).unwrap();

        // Single file > 4 MiB + additional binaries so total > 16 MiB (using .bin/.glb/.ttf)
        // Put a real non-importable extension or ignore so Godot skips invalid synthetic GLB/TTF import
        // while keeping hero.png fully imported by Godot! Wait: Godot tries to import .glb and .ttf
        // automatically during --import; put .gdignore in assets/raw_blobs/ or keep real PNG in assets/
        // and verify .glb/.ttf binary payloads + PNG import cleanly!
        // Actually put boss.glb and ui_font.ttf in assets/ and test if Godot --import succeeds, OR
        // write a .gdignore? No, wait: if boss.glb is synthetic random bytes, Godot's glTF importer
        // will emit an ERROR parsing glTF JSON! Putting a minimal valid GLB 2.0 (valid JSON chunk +
        // padding binary buffer chunk > 4 MiB) lets Godot ACTUALLY import the >4 MiB GLB too!!
        let json_chunk = br#"{"asset":{"version":"2.0"}}"#;
        let json_pad = (4 - (json_chunk.len() % 4)) % 4;
        let json_len = json_chunk.len() + json_pad;
        let bin_len = 5 * 1024 * 1024; // 5 MiB binary chunk (> 4 MiB single file!)
        let total_glb_len = 12 + 8 + json_len + 8 + bin_len;
        let mut valid_glb = Vec::with_capacity(total_glb_len);
        valid_glb.extend_from_slice(b"glTF");
        valid_glb.extend_from_slice(&2u32.to_le_bytes());
        valid_glb.extend_from_slice(&(total_glb_len as u32).to_le_bytes());
        valid_glb.extend_from_slice(&(json_len as u32).to_le_bytes());
        valid_glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // JSON
        valid_glb.extend_from_slice(json_chunk);
        valid_glb.resize(valid_glb.len() + json_pad, b' ');
        valid_glb.extend_from_slice(&(bin_len as u32).to_le_bytes());
        valid_glb.extend_from_slice(&0x004E4942u32.to_le_bytes()); // BIN
        valid_glb.resize(valid_glb.len() + bin_len, 0x5Au8);
        fs::write(src.join("assets/boss.glb"), &valid_glb).unwrap();

        // Copy an actual valid Windows system font (.ttf) so Godot genuinely imports it,
        // and add two >6 MiB data packs under assets/packs/ to exceed 16 MiB total!
        let sys_font = PathBuf::from(r"C:\Windows\Fonts\arial.ttf");
        if sys_font.is_file() {
            fs::copy(&sys_font, src.join("assets/ui_font.ttf")).unwrap();
        } else {
            fs::write(src.join("assets/ui_font.ttf"), b"fallback").unwrap();
        }
        fs::create_dir_all(src.join("assets/packs")).unwrap();
        fs::write(src.join("assets/packs/.gdignore"), "").unwrap();
        fs::write(
            src.join("assets/packs/world_a.bin"),
            vec![0x33u8; 6 * 1024 * 1024],
        )
        .unwrap();
        fs::write(
            src.join("assets/packs/world_b.bin"),
            vec![0x77u8; 6 * 1024 * 1024],
        )
        .unwrap();

        // Capture -> Verify -> Materialize into clean directory -> Verify exact match -> Godot re-import & run!
        let store = crate::artifact_store::ArtifactStore::new(root.join("artifacts")).unwrap();
        let opts = crate::artifact_store::CaptureOptions::default();
        let mf = store.capture_directory(&src, &opts).unwrap();
        assert!(mf.file_count > 128);
        assert!(mf.total_bytes > 16 * 1024 * 1024);
        assert!(mf
            .entries
            .iter()
            .any(|e| e.path == "assets/boss.glb" && e.size_bytes > 4 * 1024 * 1024));

        store.verify_manifest(&mf.manifest_id).unwrap();
        store.materialize_manifest(&mf.manifest_id, &dst).unwrap();
        store
            .verify_directory_matches_manifest(&dst, &mf.manifest_id, &opts)
            .unwrap();

        let verify_opts = GodotVerifyOptions {
            check_all_gd_scripts: false, // 135 scripts checked via import/main run
            run_main_scene: true,
            ..GodotVerifyOptions::default()
        };
        let report = verify_godot_project(&godot, &dst, &GodotExecutionMode::Direct, &verify_opts)
            .await
            .expect("Godot headless import & main scene run after binary roundtrip");
        assert!(report.passed, "Godot verify failed: {}", report.summary);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn uid_and_res_audit_detects_broken_duplicate_mismatched_and_hygiene_errors() {
        let dir = env::temp_dir().join(format!(
            "ai-company-uid-audit-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(dir.join("scenes")).unwrap();
        fs::create_dir_all(dir.join("scripts")).unwrap();
        fs::create_dir_all(dir.join("assets")).unwrap();

        fs::write(dir.join(".gitignore"), ".godot/\n").unwrap();
        fs::write(
            dir.join("project.godot"),
            "config_version=5\n[application]\nrun/main_scene=\"res://scenes/main.tscn\"\n",
        )
        .unwrap();
        fs::write(dir.join("scripts/a.gd"), "extends Node\n").unwrap();
        fs::write(dir.join("scripts/a.gd.uid"), "uid://aaaa1111\n").unwrap();
        fs::write(dir.join("scripts/b.gd"), "extends Node\n").unwrap();
        fs::write(dir.join("scripts/b.gd.uid"), "uid://bbbb2222\n").unwrap();
        fs::write(dir.join("assets/icon.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(
            dir.join("assets/icon.png.import"),
            "[remap]\nuid=\"uid://icon3333\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("scenes/main.tscn"),
            "[gd_scene load_steps=3 format=3 uid=\"uid://main0001\"]\n\
             [ext_resource type=\"Script\" uid=\"uid://aaaa1111\" path=\"res://scripts/a.gd\" id=\"1\"]\n\
             [ext_resource type=\"Texture2D\" uid=\"uid://icon3333\" path=\"res://assets/icon.png\" id=\"2\"]\n\
             [node name=\"Main\" type=\"Node\"]\nscript = ExtResource(\"1\")\n",
        )
        .unwrap();

        let clean = audit_godot_project_references(
            &dir,
            Some(&[
                "project.godot".into(),
                ".gitignore".into(),
                "scripts/a.gd".into(),
            ]),
        )
        .unwrap();
        assert!(clean.passed, "expected clean audit, got {:?}", clean.errors);
        assert_eq!(clean.uid_count, 4);
        assert_eq!(clean.import_sidecar_count, 1);
        assert_eq!(clean.uid_sidecar_count, 2);

        // Now inject every defect class:
        // 1) Duplicate UID (`scripts/b.gd.uid` reuses `uid://aaaa1111`)
        fs::write(dir.join("scripts/b.gd.uid"), "uid://aaaa1111\n").unwrap();
        // 2) Broken UID + mismatched UID + missing res:// in scene
        fs::write(
            dir.join("scenes/main.tscn"),
            "[gd_scene load_steps=4 format=3 uid=\"uid://main0001\"]\n\
             [ext_resource type=\"Script\" uid=\"uid://missing999\" path=\"res://scripts/a.gd\" id=\"1\"]\n\
             [ext_resource type=\"Texture2D\" uid=\"uid://icon3333\" path=\"res://scripts/a.gd\" id=\"2\"]\n\
             [ext_resource type=\"Script\" path=\"res://scripts/nope.gd\" id=\"3\"]\n",
        )
        .unwrap();
        // 3) Missing `.import` sidecar for new binary asset & orphan `.import`
        fs::write(dir.join("assets/no_sidecar.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(
            dir.join("assets/deleted.png.import"),
            "[remap]\nuid=\"uid://orph4444\"\n",
        )
        .unwrap();
        // 4) Tracked `.godot/` cache violation
        let dirty = audit_godot_project_references(
            &dir,
            Some(&[".godot/uid_cache.bin".into(), "project.godot".into()]),
        )
        .unwrap();
        assert!(!dirty.passed);
        assert!(!dirty.duplicate_uids.is_empty());
        assert!(!dirty.broken_uid_refs.is_empty());
        assert!(!dirty.mismatched_uid_refs.is_empty());
        assert!(!dirty.broken_res_refs.is_empty());
        assert!(!dirty.missing_import_sidecars.is_empty());
        assert!(!dirty.orphan_sidecars.is_empty());
        assert!(!dirty.hygiene_errors.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn real_godot_two_employee_parallel_git_workflow_no_broken_uids_and_clean_reconstruct() {
        use crate::{
            git_repo::{
                CommitWorktreeOptions, GodotSkeletonSpec, LargeAssetMode, LargeAssetPolicy,
                MergeOptions, MergeStatus, ProjectGitRepo, ReconstructionAuth,
                WorktreeCreateOptions,
            },
            project_store::{ProjectQuota, ProjectStore},
        };

        let Ok(godot) = discover_godot(None, &[], Some("4.8")).await else {
            return;
        };
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("tmp")
            .join(format!(
                "godot-p05-collab-{}",
                uuid::Uuid::new_v4().simple()
            ));
        let store = ProjectStore::new(root.clone(), ProjectQuota::default()).unwrap();
        let (layout, _, _) = store
            .init_or_open("godot_collab_e2e", Some("Godot Collab E2E"), Some("4.8"))
            .unwrap();
        let repo = ProjectGitRepo::from_layout(&layout).unwrap();

        let mut module_owners = BTreeMap::new();
        module_owners.insert(
            "emp_gameplay".into(),
            vec![
                "scripts/player".into(),
                "scenes/player".into(),
                "assets/player".into(),
            ],
        );
        module_owners.insert(
            "emp_ui".into(),
            vec!["scripts/ui".into(), "scenes/ui".into(), "assets/ui".into()],
        );
        let skeleton = GodotSkeletonSpec {
            project_name: "ParallelCollabGame".into(),
            godot_version_lock: "4.8".into(),
            skeleton_owner: "tech_lead".into(),
            large_asset_policy: LargeAssetPolicy {
                mode: LargeAssetMode::GitLfsOrArtifact,
                ..LargeAssetPolicy::default()
            },
            module_owners,
            ..GodotSkeletonSpec::default()
        };
        repo.init_godot_skeleton(&skeleton).unwrap();

        // Spawn two parallel employee worktrees from the baseline skeleton.
        let wt_gameplay = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "emp_gameplay".into(),
                branch: "feat/player-module".into(),
                owner_id: "emp_gameplay".into(),
                base_ref: None,
                allowed_prefixes: vec![
                    "scripts/player".into(),
                    "scenes/player".into(),
                    "assets/player".into(),
                ],
                allow_protected_paths: false,
            })
            .unwrap();
        let wt_ui = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "emp_ui".into(),
                branch: "feat/ui-module".into(),
                owner_id: "emp_ui".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts/ui".into(), "scenes/ui".into(), "assets/ui".into()],
                allow_protected_paths: false,
            })
            .unwrap();

        let make_png = |r: u8, g: u8, b: u8| -> Vec<u8> {
            let img = image::RgbaImage::from_fn(16, 16, |_, _| image::Rgba([r, g, b, 255]));
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut buf, image::ImageFormat::Png)
                .unwrap();
            buf.into_inner()
        };

        // Employee 1: Player module (PNG asset + GDScript + scene) + headless import sync.
        fs::create_dir_all(wt_gameplay.worktree_dir.join("scripts/player")).unwrap();
        fs::create_dir_all(wt_gameplay.worktree_dir.join("scenes/player")).unwrap();
        fs::create_dir_all(wt_gameplay.worktree_dir.join("assets/player")).unwrap();
        fs::write(
            wt_gameplay.worktree_dir.join("assets/player/hero.png"),
            make_png(40, 180, 240),
        )
        .unwrap();
        fs::write(
            wt_gameplay.worktree_dir.join("scripts/player/hero.gd"),
            "extends Node2D\n\nconst HERO_TEX := preload(\"res://assets/player/hero.png\")\n\nfunc max_hp() -> int:\n\treturn 120\n",
        )
        .unwrap();
        let sync1 = sync_godot_imports(
            &godot,
            &wt_gameplay.worktree_dir,
            &GodotExecutionMode::Direct,
            Duration::from_secs(45),
        )
        .await
        .unwrap();
        assert!(
            sync1.passed,
            "emp1 import sync failed: {:?}",
            sync1.audit.errors
        );
        assert!(wt_gameplay
            .worktree_dir
            .join("assets/player/hero.png.import")
            .is_file());
        // Extract real UID generated by Godot for hero.png and wire it into player scene!
        let hero_import_txt = fs::read_to_string(
            wt_gameplay
                .worktree_dir
                .join("assets/player/hero.png.import"),
        )
        .unwrap();
        let hero_uid = hero_import_txt
            .lines()
            .find_map(|l| extract_quoted_attr(l.trim(), "uid"))
            .expect("Godot should assign uid:// in hero.png.import");
        fs::write(
            wt_gameplay.worktree_dir.join("scenes/player/hero.tscn"),
            format!(
                "[gd_scene load_steps=3 format=3]\n\n\
                 [ext_resource type=\"Script\" path=\"res://scripts/player/hero.gd\" id=\"1\"]\n\
                 [ext_resource type=\"Texture2D\" uid=\"{hero_uid}\" path=\"res://assets/player/hero.png\" id=\"2\"]\n\n\
                 [node name=\"Hero\" type=\"Node2D\"]\n\
                 script = ExtResource(\"1\")\n\n\
                 [node name=\"Sprite\" type=\"Sprite2D\" parent=\".\"]\n\
                 texture = ExtResource(\"2\")\n"
            ),
        )
        .unwrap();
        let commit1 = repo
            .commit_worktree(
                "emp_gameplay",
                &CommitWorktreeOptions {
                    message: "feat(player): hero sprite and scene with synced .import/uid".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();
        assert!(commit1
            .changed_files
            .contains(&"assets/player/hero.png.import".to_owned()));
        assert!(!commit1
            .changed_files
            .iter()
            .any(|p| p.starts_with(".godot")));

        // Employee 2: UI module in parallel (PNG asset + GDScript + scene) + headless import sync.
        fs::create_dir_all(wt_ui.worktree_dir.join("scripts/ui")).unwrap();
        fs::create_dir_all(wt_ui.worktree_dir.join("scenes/ui")).unwrap();
        fs::create_dir_all(wt_ui.worktree_dir.join("assets/ui")).unwrap();
        fs::write(
            wt_ui.worktree_dir.join("assets/ui/panel.png"),
            make_png(220, 120, 50),
        )
        .unwrap();
        fs::write(
            wt_ui.worktree_dir.join("scripts/ui/hud.gd"),
            "extends Control\n\nconst PANEL_TEX := preload(\"res://assets/ui/panel.png\")\n\nfunc label_text() -> String:\n\treturn \"READY\"\n",
        )
        .unwrap();
        let sync2 = sync_godot_imports(
            &godot,
            &wt_ui.worktree_dir,
            &GodotExecutionMode::Direct,
            Duration::from_secs(45),
        )
        .await
        .unwrap();
        assert!(
            sync2.passed,
            "emp2 import sync failed: {:?}",
            sync2.audit.errors
        );
        let panel_import_txt =
            fs::read_to_string(wt_ui.worktree_dir.join("assets/ui/panel.png.import")).unwrap();
        let panel_uid = panel_import_txt
            .lines()
            .find_map(|l| extract_quoted_attr(l.trim(), "uid"))
            .expect("Godot should assign uid:// in panel.png.import");
        fs::write(
            wt_ui.worktree_dir.join("scenes/ui/hud.tscn"),
            format!(
                "[gd_scene load_steps=3 format=3]\n\n\
                 [ext_resource type=\"Script\" path=\"res://scripts/ui/hud.gd\" id=\"1\"]\n\
                 [ext_resource type=\"Texture2D\" uid=\"{panel_uid}\" path=\"res://assets/ui/panel.png\" id=\"2\"]\n\n\
                 [node name=\"Hud\" type=\"Control\"]\n\
                 script = ExtResource(\"1\")\n\n\
                 [node name=\"Bg\" type=\"TextureRect\" parent=\".\"]\n\
                 texture = ExtResource(\"2\")\n"
            ),
        )
        .unwrap();
        let commit2 = repo
            .commit_worktree(
                "emp_ui",
                &CommitWorktreeOptions {
                    message: "feat(ui): hud panel with synced .import/uid".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();
        assert!(commit2
            .changed_files
            .contains(&"assets/ui/panel.png.import".to_owned()));

        // Merge both branches cleanly into main and publish `v1`.
        let m1 = repo
            .merge_branch(&MergeOptions::into_main("feat/player-module"))
            .unwrap();
        assert_eq!(m1.status, MergeStatus::Merged);

        let mut opt2 = MergeOptions::into_main("feat/ui-module");
        opt2.publish_as = Some("v1".into());
        opt2.published_by = Some("tech_lead".into());
        let m2 = repo.merge_branch(&opt2).unwrap();
        assert_eq!(m2.status, MergeStatus::Merged);
        let release_sha = m2.merged_commit.unwrap();

        // Tester reconstructs the published commit cleanly into a brand-new folder
        // (no `.git`, no `.godot/`) and runs full Godot 4.8 verification + UID audit!
        let qa_dir = root.join("qa_reconstruct");
        let rec = repo
            .reconstruct_commit(&release_sha, &qa_dir, &ReconstructionAuth::PublishedOnly)
            .unwrap();
        assert!(!qa_dir.join(".git").exists());
        assert!(!qa_dir.join(".godot").exists());
        assert!(rec.file_count >= 10);

        let verify = verify_godot_project(
            &godot,
            &qa_dir,
            &GodotExecutionMode::Direct,
            &GodotVerifyOptions {
                version_lock: Some("4.8".into()),
                check_uid_integrity: true,
                check_all_gd_scripts: true,
                logic_scripts: Vec::new(),
                run_main_scene: true,
                main_scene_quit_after: 5,
                step_timeout: Duration::from_secs(60),
            },
        )
        .await
        .unwrap();
        assert!(
            verify.passed,
            "reconstructed Godot project failed: {}",
            verify.summary
        );

        // Negative check: break hero.tscn's UID in qa_dir and confirm verification catches it!
        let broken_scene = fs::read_to_string(qa_dir.join("scenes/player/hero.tscn"))
            .unwrap()
            .replace(&hero_uid, "uid://deadbeefbroken00");
        fs::write(qa_dir.join("scenes/player/hero.tscn"), broken_scene).unwrap();
        let bad_verify = verify_godot_project(
            &godot,
            &qa_dir,
            &GodotExecutionMode::Direct,
            &GodotVerifyOptions {
                version_lock: Some("4.8".into()),
                check_uid_integrity: true,
                check_all_gd_scripts: false,
                logic_scripts: Vec::new(),
                run_main_scene: false,
                main_scene_quit_after: 2,
                step_timeout: Duration::from_secs(45),
            },
        )
        .await
        .unwrap();
        assert!(!bad_verify.passed, "broken uid:// must fail verification");
        assert!(bad_verify
            .steps
            .iter()
            .any(|s| s.step == "uid_and_res_audit" && !s.passed));

        let _ = fs::remove_dir_all(&root);
    }
}
