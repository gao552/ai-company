//! Generic local toolchain discovery, version probing, version locking, and
//! employee environment injection.
//!
//! Engine-specific adapters (Godot, Blender, FFmpeg, etc.) register discovered
//! binaries here so tool lookup, version verification, and environment wiring
//! stay decoupled from any single engine.
use crate::process_guard::ProcessTreeGuard;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Explicit,
    Env,
    SearchDir,
    Path,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSpec {
    pub id: String,
    pub executable: PathBuf,
    pub version: String,
    pub source: ToolSource,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_hint: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolchainRegistry {
    pub tools: BTreeMap<String, ToolSpec>,
}

impl ToolchainRegistry {
    pub fn register(&mut self, spec: ToolSpec) {
        self.tools.insert(spec.id.clone(), spec);
    }

    pub fn get(&self, id: &str) -> Option<&ToolSpec> {
        self.tools.get(id)
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Environment variables injected into employee execution processes without
    /// mutating the host's global PATH.
    pub fn employee_env(&self) -> Vec<(String, String)> {
        if self.tools.is_empty() {
            return Vec::new();
        }
        let mut pairs = Vec::new();
        for (id, spec) in &self.tools {
            let upper = sanitize_env_segment(id);
            pairs.push((
                format!("AI_COMPANY_{upper}_EXE"),
                spec.executable.to_string_lossy().into_owned(),
            ));
            pairs.push((format!("AI_COMPANY_{upper}_VERSION"), spec.version.clone()));
            for (k, v) in &spec.extra_env {
                pairs.push((k.clone(), v.clone()));
            }
        }
        if let Ok(json) = serde_json::to_string(&self.tools) {
            pairs.push(("AI_COMPANY_TOOLS_JSON".into(), json));
        }
        pairs
    }

    /// Concise runtime-injected tool summary for frontline execution prompts.
    pub fn prompt_summary(&self) -> Option<String> {
        if self.tools.is_empty() {
            return None;
        }
        let mut lines = vec!["已探测并锁定的可用本地工具（无需依赖全局 PATH）：".to_owned()];
        for spec in self.tools.values() {
            let upper = sanitize_env_segment(&spec.id);
            let mut line = format!(
                "- {}（版本 {}）：`{}`（环境变量 `AI_COMPANY_{upper}_EXE`）",
                spec.id,
                spec.version,
                spec.executable.display()
            );
            if let Some(hint) = &spec.usage_hint {
                line.push_str("；");
                line.push_str(hint);
            }
            lines.push(line);
        }
        Some(lines.join("\n"))
    }
}

fn sanitize_env_segment(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Parse search directories from a semicolon-separated (Windows) or colon-separated
/// (Unix) environment variable such as `RUNTIME_TOOL_SEARCH_DIRS`.
pub fn parse_search_dirs(raw: &str) -> Vec<PathBuf> {
    let sep = if cfg!(windows) { ';' } else { ':' };
    raw.split(sep)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(s.trim_matches('"')))
        .collect()
}

pub fn search_dirs_from_env() -> Vec<PathBuf> {
    env::var("RUNTIME_TOOL_SEARCH_DIRS")
        .ok()
        .map(|s| parse_search_dirs(&s))
        .unwrap_or_default()
}

/// Parsed semantic version prefix (`major.minor.patch`) extracted from a tool's
/// version string such as `4.8.stable.official.6b1d9928d` or `4.5.1.stable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    pub fn parse_prefix(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches(['v', 'V']);
        let numeric_token = trimmed
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .find(|tok| tok.contains('.'))?;
        let mut parts = numeric_token.split('.').filter(|s| !s.is_empty());
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

/// Check whether a reported tool version string satisfies a lock expression.
///
/// Supported lock formats:
/// - `"4.8"` or `"4.8.x"` -> matches `major == 4 && minor == 8`
/// - `"4.5.1"` -> matches `major == 4 && minor == 5 && patch == 1`
/// - `"=4.8.0"` -> exact `SemVer` match
/// - `">=4.8"` / `">=4.8,<5.0"` -> comma-separated range comparators
/// - Exact substring prefix such as `"4.8.stable"` -> prefix match on raw string
pub fn version_matches_lock(actual_raw: &str, lock: &str) -> Result<bool> {
    let lock = lock.trim();
    ensure!(!lock.is_empty(), "版本锁不能为空");
    let actual_trimmed = actual_raw.trim();
    let actual_ver = SemVer::parse_prefix(actual_trimmed);

    if lock.contains(',') || lock.starts_with(['>', '<', '=']) {
        let actual = actual_ver.ok_or_else(|| anyhow!("无法解析工具版本号：{actual_trimmed}"))?;
        for clause in lock.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(rest) = clause.strip_prefix(">=") {
                let target = parse_lock_semver(rest)?;
                if actual < target {
                    return Ok(false);
                }
            } else if let Some(rest) = clause.strip_prefix("<=") {
                let target = parse_lock_semver(rest)?;
                if actual > target {
                    return Ok(false);
                }
            } else if let Some(rest) = clause.strip_prefix('>') {
                let target = parse_lock_semver(rest)?;
                if actual <= target {
                    return Ok(false);
                }
            } else if let Some(rest) = clause.strip_prefix('<') {
                let target = parse_lock_semver(rest)?;
                if actual >= target {
                    return Ok(false);
                }
            } else if let Some(rest) = clause.strip_prefix('=') {
                let target = parse_lock_semver(rest)?;
                if actual != target {
                    return Ok(false);
                }
            } else {
                bail!("不支持的版本锁表达式：{clause}");
            }
        }
        return Ok(true);
    }

    // Handle `4.8` / `4.8.x` / `4.5.1`
    let cleaned = lock
        .trim_start_matches(['v', 'V'])
        .trim_end_matches(".x")
        .trim_end_matches(".*");
    let segs: Vec<&str> = cleaned.split('.').collect();
    if segs
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        let Some(actual) = actual_ver else {
            return Ok(false);
        };
        return match segs.as_slice() {
            [maj] => Ok(actual.major == maj.parse::<u32>()?),
            [maj, min] => {
                Ok(actual.major == maj.parse::<u32>()? && actual.minor == min.parse::<u32>()?)
            }
            [maj, min, pat] => Ok(actual.major == maj.parse::<u32>()?
                && actual.minor == min.parse::<u32>()?
                && actual.patch == pat.parse::<u32>()?),
            _ => bail!("不支持的版本锁格式：{lock}"),
        };
    }

    Ok(actual_trimmed
        .to_ascii_lowercase()
        .starts_with(&lock.to_ascii_lowercase()))
}

fn parse_lock_semver(raw: &str) -> Result<SemVer> {
    SemVer::parse_prefix(raw).ok_or_else(|| anyhow!("无法解析版本锁中的版本号：{raw}"))
}

/// Execute a local binary with `args` (typically `["--version"]`) under
/// `ProcessTreeGuard` and return the first non-empty output line.
pub async fn probe_command_version(
    exe: &Path,
    args: &[&str],
    wait_limit: Duration,
) -> Result<String> {
    ensure!(exe.is_file(), "工具可执行文件不存在：{}", exe.display());
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动版本探测进程失败：{}", exe.display()))?;
    let mut guard = ProcessTreeGuard::attach(child.id());

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("missing version probe stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("missing version probe stderr"))?;

    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.take(16 * 1024).read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.take(16 * 1024).read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let status = timeout(wait_limit, child.wait())
        .await
        .map_err(|_| anyhow!("版本探测超时（{wait_limit:?}）：{}", exe.display()))??;
    guard.defuse();
    let out_text = out_task.await.unwrap_or_default();
    let err_text = err_task.await.unwrap_or_default();
    ensure!(
        status.success(),
        "版本探测返回非零退出码（{status}）：{} {}",
        exe.display(),
        err_text.trim()
    );
    let line = out_text
        .lines()
        .chain(err_text.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| anyhow!("版本探测未输出有效版本号：{}", exe.display()))?;
    Ok(line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_and_locks_match_godot_versions() {
        assert_eq!(
            SemVer::parse_prefix("4.8.stable.official.6b1d9928d"),
            Some(SemVer {
                major: 4,
                minor: 8,
                patch: 0
            })
        );
        assert_eq!(
            SemVer::parse_prefix("4.5.1.stable.official.f62fdbde1"),
            Some(SemVer {
                major: 4,
                minor: 5,
                patch: 1
            })
        );
        assert!(version_matches_lock("4.8.stable.official.6b1d9928d", "4.8").unwrap());
        assert!(version_matches_lock("4.8.stable.official.6b1d9928d", "4.8.x").unwrap());
        assert!(!version_matches_lock("4.5.1.stable.official.f62fdbde1", "4.8").unwrap());
        assert!(version_matches_lock("4.5.1.stable.official.f62fdbde1", "4.5.1").unwrap());
        assert!(!version_matches_lock("4.5.1.stable.official.f62fdbde1", "4.5.0").unwrap());
        assert!(version_matches_lock("4.8.stable.official.6b1d9928d", ">=4.8,<5.0").unwrap());
        assert!(!version_matches_lock("4.5.1.stable.official.f62fdbde1", ">=4.8,<5.0").unwrap());
    }

    #[test]
    fn registry_exports_employee_env_and_prompt_summary() {
        let mut reg = ToolchainRegistry::default();
        reg.register(ToolSpec {
            id: "godot".into(),
            executable: PathBuf::from(r"E:\software\godot\Godot_v4.8-stable_win64_console.exe"),
            version: "4.8.stable.official.6b1d9928d".into(),
            source: ToolSource::Env,
            extra_env: BTreeMap::new(),
            usage_hint: Some("运行时请重定向 APPDATA 与 LOCALAPPDATA 到 $env:TEMP".into()),
        });
        let env_map: BTreeMap<_, _> = reg.employee_env().into_iter().collect();
        assert_eq!(
            env_map["AI_COMPANY_GODOT_EXE"],
            r"E:\software\godot\Godot_v4.8-stable_win64_console.exe"
        );
        assert_eq!(
            env_map["AI_COMPANY_GODOT_VERSION"],
            "4.8.stable.official.6b1d9928d"
        );
        assert!(env_map.contains_key("AI_COMPANY_TOOLS_JSON"));
        let prompt = reg.prompt_summary().unwrap();
        assert!(prompt.contains("4.8.stable.official.6b1d9928d"));
        assert!(prompt.contains("AI_COMPANY_GODOT_EXE"));
    }
}
