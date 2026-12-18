//! Layered persistent project storage with configurable root, capacity quotas,
//! Windows ACL directory preparation, and safe rebuildable-cache pruning.
//!
//! Layout under `<projects_root>/<project_id>/`:
//! - `project.json`      (durable project metadata & version/quota config)
//! - `repo/`             (durable authoritative project repository)
//! - `worktrees/`        (durable per-employee / per-task working copies)
//! - `artifacts/`        (durable content-addressed & accepted delivery snapshots)
//! - `releases/`         (durable exported builds & verified packages)
//! - `state/pgdata/`     (durable PostgreSQL cluster data directory)
//! - `logs/`             (durable run logs & activity records)
//! - `cache/tmp/`        (rebuildable, disjoint sandbox TEMP roots)
//! - `cache/dsh_home/`   (rebuildable DSH runtime state)
//! - `cache/bin/`        (rebuildable copied executables)
use crate::win_acl;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const DEFAULT_PROJECT_QUOTA_MIB: u64 = 10 * 1024; // 10 GiB
const DEFAULT_CACHE_QUOTA_MIB: u64 = 2 * 1024; // 2 GiB
const BYTES_PER_MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectQuota {
    pub max_project_bytes: u64,
    pub max_cache_bytes: u64,
}

impl Default for ProjectQuota {
    fn default() -> Self {
        Self {
            max_project_bytes: DEFAULT_PROJECT_QUOTA_MIB * BYTES_PER_MIB,
            max_cache_bytes: DEFAULT_CACHE_QUOTA_MIB * BYTES_PER_MIB,
        }
    }
}

impl ProjectQuota {
    pub fn from_env() -> Result<Self> {
        let proj_mib = parse_positive_env_u64("AI_COMPANY_PROJECT_QUOTA_MIB")?
            .unwrap_or(DEFAULT_PROJECT_QUOTA_MIB);
        let cache_mib = parse_positive_env_u64("AI_COMPANY_CACHE_QUOTA_MIB")?
            .unwrap_or(DEFAULT_CACHE_QUOTA_MIB);
        Ok(Self {
            max_project_bytes: proj_mib.saturating_mul(BYTES_PER_MIB),
            max_cache_bytes: cache_mib.saturating_mul(BYTES_PER_MIB),
        })
    }
}

fn parse_positive_env_u64(key: &str) -> Result<Option<u64>> {
    let Ok(raw) = env::var(key) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: u64 = trimmed
        .parse()
        .with_context(|| format!("无效的环境变量 {key}={trimmed}"))?;
    ensure!(val > 0, "{key} 必须大于 0");
    Ok(Some(val))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectMetadata {
    pub id: String,
    pub name: String,
    pub created_at_epoch_s: u64,
    pub updated_at_epoch_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_lock: Option<String>,
    pub quota: ProjectQuota,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectLayout {
    pub root: PathBuf,
    pub meta_file: PathBuf,
    pub repo_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub artifacts_dir: PathBuf,
    pub releases_dir: PathBuf,
    pub state_dir: PathBuf,
    pub pgdata_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub cache_tmp_dir: PathBuf,
    pub cache_dsh_home_dir: PathBuf,
    pub cache_bin_dir: PathBuf,
}

impl ProjectLayout {
    pub fn from_root(root: PathBuf) -> Self {
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        Self {
            meta_file: root.join("project.json"),
            repo_dir: root.join("repo"),
            worktrees_dir: root.join("worktrees"),
            artifacts_dir: root.join("artifacts"),
            releases_dir: root.join("releases"),
            pgdata_dir: state_dir.join("pgdata"),
            state_dir,
            logs_dir: root.join("logs"),
            cache_tmp_dir: cache_dir.join("tmp"),
            cache_dsh_home_dir: cache_dir.join("dsh_home"),
            cache_bin_dir: cache_dir.join("bin"),
            cache_dir,
            root,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProjectDiskUsage {
    pub repo_bytes: u64,
    pub worktrees_bytes: u64,
    pub artifacts_bytes: u64,
    pub releases_bytes: u64,
    pub state_bytes: u64,
    pub logs_bytes: u64,
    pub cache_bytes: u64,
    pub durable_bytes: u64,
    pub total_bytes: u64,
    pub project_quota_bytes: u64,
    pub cache_quota_bytes: u64,
    pub project_quota_exceeded: bool,
    pub cache_quota_exceeded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub created_at_epoch_s: u64,
    pub updated_at_epoch_s: u64,
    pub engine_lock: Option<String>,
    pub has_pgdata: bool,
    pub has_lab_session: bool,
    pub usage: ProjectDiskUsage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EmployeeWorkspacePaths {
    pub slot_id: String,
    pub workspace_dir: PathBuf,
    pub temp_root: PathBuf,
    pub dsh_home_dir: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheCleanupReport {
    pub project_id: String,
    pub removed_entries: u64,
    pub freed_bytes: u64,
    pub pruned_engine_caches: u64,
    pub remaining_cache_bytes: u64,
    pub preserved_durable_bytes: u64,
}

pub fn validate_identifier(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 64,
        "{label} 长度必须在 1 到 64 个字符之间"
    );
    ensure!(
        trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "{label} 只能包含英文字母、数字、连字符或下划线：{trimmed}"
    );
    ensure!(
        !matches!(trimmed, "." | "..") && !trimmed.starts_with('.'),
        "{label} 不能包含路径跳转片段：{trimmed}"
    );
    Ok(trimmed.to_owned())
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

fn write_json_atomic<T: Serialize>(target: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let tmp = target.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, &bytes).with_context(|| format!("写入临时文件失败：{}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, target) {
        // On Windows, overwrite if target already exists.
        if target.exists() {
            let _ = fs::remove_file(target);
            fs::rename(&tmp, target).with_context(|| {
                format!("原子替换 {} 失败（原始错误：{err}）", target.display())
            })?;
        } else {
            let _ = fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("替换 {} 失败", target.display()));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct ProjectStore {
    root: PathBuf,
    default_quota: ProjectQuota,
}

impl ProjectStore {
    pub fn new(root: PathBuf, default_quota: ProjectQuota) -> Result<Self> {
        fs::create_dir_all(&root)
            .with_context(|| format!("无法创建项目根目录 {}", root.display()))?;
        let root = win_acl::normalize_dir_path(&root)?;
        Ok(Self {
            root,
            default_quota,
        })
    }

    pub fn from_env() -> Result<Self> {
        let root = env::var("AI_COMPANY_PROJECTS_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join("target")
                    .join("projects")
            });
        let quota = ProjectQuota::from_env()?;
        Self::new(root, quota)
    }

    pub fn projects_root(&self) -> &Path {
        &self.root
    }

    pub fn layout(&self, project_id: &str) -> Result<ProjectLayout> {
        let id = validate_identifier(project_id, "项目 ID")?;
        Ok(ProjectLayout::from_root(self.root.join(id)))
    }

    /// Initialize a new persistent project or reopen an existing one without
    /// altering durable repository, artifacts, or PostgreSQL state.
    pub fn init_or_open(
        &self,
        project_id: &str,
        name: Option<&str>,
        engine_lock: Option<&str>,
    ) -> Result<(ProjectLayout, ProjectMetadata, bool)> {
        let id = validate_identifier(project_id, "项目 ID")?;
        let raw_root = self.root.join(&id);
        fs::create_dir_all(&raw_root)
            .with_context(|| format!("无法创建项目目录 {}", raw_root.display()))?;
        let normalized_root = win_acl::normalize_dir_path(&raw_root)?;
        let layout = ProjectLayout::from_root(normalized_root);

        for durable_dir in [
            &layout.repo_dir,
            &layout.artifacts_dir,
            &layout.releases_dir,
            &layout.state_dir,
            &layout.logs_dir,
            &layout.cache_dir,
            &layout.cache_dsh_home_dir,
            &layout.cache_bin_dir,
        ] {
            fs::create_dir_all(durable_dir)
                .with_context(|| format!("无法创建目录 {}", durable_dir.display()))?;
        }
        // Prepare Windows ACLs on employee worktrees and disjoint sandbox temp root.
        let wt = win_acl::prepare_sandbox_dir(&layout.worktrees_dir, "项目工作副本根目录")?;
        let tmp = win_acl::prepare_sandbox_dir(&layout.cache_tmp_dir, "项目临时缓存根目录")?;
        win_acl::ensure_disjoint_dirs(&wt, &tmp)?;

        let now = now_epoch_s();
        if layout.meta_file.is_file() {
            let mut meta: ProjectMetadata = serde_json::from_slice(
                &fs::read(&layout.meta_file)
                    .with_context(|| format!("读取 {} 失败", layout.meta_file.display()))?,
            )
            .with_context(|| format!("解析 {} 失败", layout.meta_file.display()))?;
            ensure!(
                meta.id == id,
                "项目元数据 ID 冲突：目录为 {id}，project.json 为 {}",
                meta.id
            );
            let mut changed = false;
            if let Some(new_name) = name.map(str::trim).filter(|s| !s.is_empty()) {
                if meta.name != new_name {
                    meta.name = new_name.to_owned();
                    changed = true;
                }
            }
            if let Some(lock) = engine_lock.map(str::trim).filter(|s| !s.is_empty()) {
                if meta.engine_lock.as_deref() != Some(lock) {
                    meta.engine_lock = Some(lock.to_owned());
                    changed = true;
                }
            }
            if changed {
                meta.updated_at_epoch_s = now;
                write_json_atomic(&layout.meta_file, &meta)?;
            }
            Ok((layout, meta, false))
        } else {
            let meta = ProjectMetadata {
                id: id.clone(),
                name: name
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&id)
                    .to_owned(),
                created_at_epoch_s: now,
                updated_at_epoch_s: now,
                engine_lock: engine_lock
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                quota: self.default_quota,
            };
            write_json_atomic(&layout.meta_file, &meta)?;
            Ok((layout, meta, true))
        }
    }

    pub fn load_metadata(&self, project_id: &str) -> Result<(ProjectLayout, ProjectMetadata)> {
        let layout = self.layout(project_id)?;
        ensure!(
            layout.meta_file.is_file(),
            "持久化项目不存在或缺少 project.json：{}",
            layout.root.display()
        );
        let meta: ProjectMetadata = serde_json::from_slice(&fs::read(&layout.meta_file)?)
            .with_context(|| format!("解析 {} 失败", layout.meta_file.display()))?;
        Ok((layout, meta))
    }

    pub fn disk_usage(&self, project_id: &str) -> Result<ProjectDiskUsage> {
        let (layout, meta) = self.load_metadata(project_id)?;
        Ok(compute_usage(&layout, meta.quota))
    }

    /// Check that adding `incoming_bytes` will stay within the project's
    /// configured total capacity quota.
    pub fn enforce_quota(&self, project_id: &str, incoming_bytes: u64) -> Result<ProjectDiskUsage> {
        let usage = self.disk_usage(project_id)?;
        let projected = usage.total_bytes.saturating_add(incoming_bytes);
        if projected > usage.project_quota_bytes {
            bail!(
                "项目 `{project_id}` 容量超限：当前 {} 字节 + 新增 {} 字节 > 配额 {} 字节。请先清理可重建缓存或提高 AI_COMPANY_PROJECT_QUOTA_MIB。",
                usage.total_bytes,
                incoming_bytes,
                usage.project_quota_bytes
            );
        }
        Ok(usage)
    }

    /// Allocate a durable employee working copy under `worktrees/<slot>` paired
    /// with strictly disjoint rebuildable temp/home directories under `cache/`.
    pub fn allocate_employee_workspace(
        &self,
        project_id: &str,
        slot_id: &str,
    ) -> Result<EmployeeWorkspacePaths> {
        let slot = validate_identifier(slot_id, "工作副本标识")?;
        let (layout, _) = self.load_metadata(project_id)?;
        let _ = self.enforce_quota(project_id, 0)?;

        let workspace_dir =
            win_acl::prepare_sandbox_dir(&layout.worktrees_dir.join(&slot), "员工工作副本")?;
        let temp_root =
            win_acl::prepare_sandbox_dir(&layout.cache_tmp_dir.join(&slot), "员工临时缓存目录")?;
        win_acl::ensure_disjoint_dirs(&workspace_dir, &temp_root)?;

        let dsh_home_raw = layout.cache_dsh_home_dir.join(&slot);
        fs::create_dir_all(&dsh_home_raw)?;
        let dsh_home_dir = win_acl::normalize_dir_path(&dsh_home_raw)?;

        Ok(EmployeeWorkspacePaths {
            slot_id: slot,
            workspace_dir,
            temp_root,
            dsh_home_dir,
        })
    }

    /// Remove ONLY rebuildable cache data (`cache/tmp`, `cache/dsh_home`,
    /// `cache/bin`, and optionally `.godot/` folders inside `worktrees/`).
    /// Durable `repo/`, `worktrees/` source & assets, `artifacts/`, `releases/`,
    /// `state/pgdata/`, `logs/`, and `project.json` are NEVER deleted.
    pub fn clean_rebuildable_cache(
        &self,
        project_id: &str,
        include_engine_caches: bool,
    ) -> Result<CacheCleanupReport> {
        let (layout, meta) = self.load_metadata(project_id)?;
        let mut removed_entries = 0u64;
        let mut freed_bytes = 0u64;

        for cache_bucket in [
            &layout.cache_tmp_dir,
            &layout.cache_dsh_home_dir,
            &layout.cache_bin_dir,
        ] {
            if !cache_bucket.is_dir() {
                continue;
            }
            for entry in fs::read_dir(cache_bucket)?.flatten() {
                let p = entry.path();
                let sz = if p.is_dir() {
                    dir_size_bytes(&p)
                } else {
                    entry.metadata().map(|m| m.len()).unwrap_or(0)
                };
                let res = if p.is_dir() {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                };
                if res.is_ok() {
                    removed_entries += 1;
                    freed_bytes = freed_bytes.saturating_add(sz);
                }
            }
        }

        let mut pruned_engine_caches = 0u64;
        if include_engine_caches && layout.worktrees_dir.is_dir() {
            let mut stack = vec![layout.worktrees_dir.clone()];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let p = entry.path();
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if ft.is_symlink() || !ft.is_dir() {
                        continue;
                    }
                    let name = entry.file_name();
                    if name == ".git" {
                        continue;
                    }
                    if name == ".godot" {
                        let sz = dir_size_bytes(&p);
                        if fs::remove_dir_all(&p).is_ok() {
                            pruned_engine_caches += 1;
                            removed_entries += 1;
                            freed_bytes = freed_bytes.saturating_add(sz);
                        }
                    } else {
                        stack.push(p);
                    }
                }
            }
        }

        // Recreate clean empty cache roots with Windows ACLs intact.
        let _ = win_acl::prepare_sandbox_dir(&layout.cache_tmp_dir, "项目临时缓存根目录")?;
        fs::create_dir_all(&layout.cache_dsh_home_dir)?;
        fs::create_dir_all(&layout.cache_bin_dir)?;

        let after = compute_usage(&layout, meta.quota);
        Ok(CacheCleanupReport {
            project_id: meta.id,
            removed_entries,
            freed_bytes,
            pruned_engine_caches,
            remaining_cache_bytes: after.cache_bytes,
            preserved_durable_bytes: after.durable_bytes,
        })
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectSummary>> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Ok(out);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let layout = ProjectLayout::from_root(path);
            if !layout.meta_file.is_file() {
                continue;
            }
            let Ok(bytes) = fs::read(&layout.meta_file) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<ProjectMetadata>(&bytes) else {
                continue;
            };
            let usage = compute_usage(&layout, meta.quota);
            let has_pgdata = layout.pgdata_dir.join("PG_VERSION").is_file();
            let has_lab_session = layout.state_dir.join("lab_session.json").is_file();
            out.push(ProjectSummary {
                id: meta.id,
                name: meta.name,
                root: layout.root,
                created_at_epoch_s: meta.created_at_epoch_s,
                updated_at_epoch_s: meta.updated_at_epoch_s,
                engine_lock: meta.engine_lock,
                has_pgdata,
                has_lab_session,
                usage,
            });
        }
        out.sort_by(|a, b| {
            b.updated_at_epoch_s
                .cmp(&a.updated_at_epoch_s)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    pub fn touch_updated(&self, project_id: &str) -> Result<()> {
        let (layout, mut meta) = self.load_metadata(project_id)?;
        meta.updated_at_epoch_s = now_epoch_s();
        write_json_atomic(&layout.meta_file, &meta)
    }
}

fn compute_usage(layout: &ProjectLayout, quota: ProjectQuota) -> ProjectDiskUsage {
    let repo_bytes = dir_size_bytes(&layout.repo_dir);
    let worktrees_bytes = dir_size_bytes(&layout.worktrees_dir);
    let artifacts_bytes = dir_size_bytes(&layout.artifacts_dir);
    let releases_bytes = dir_size_bytes(&layout.releases_dir);
    let state_bytes = dir_size_bytes(&layout.state_dir);
    let logs_bytes = dir_size_bytes(&layout.logs_dir);
    let meta_bytes = fs::metadata(&layout.meta_file)
        .map(|m| m.len())
        .unwrap_or(0);
    let cache_bytes = dir_size_bytes(&layout.cache_dir);
    let durable_bytes = repo_bytes
        .saturating_add(worktrees_bytes)
        .saturating_add(artifacts_bytes)
        .saturating_add(releases_bytes)
        .saturating_add(state_bytes)
        .saturating_add(logs_bytes)
        .saturating_add(meta_bytes);
    let total_bytes = durable_bytes.saturating_add(cache_bytes);
    ProjectDiskUsage {
        repo_bytes,
        worktrees_bytes,
        artifacts_bytes,
        releases_bytes,
        state_bytes,
        logs_bytes,
        cache_bytes,
        durable_bytes,
        total_bytes,
        project_quota_bytes: quota.max_project_bytes,
        cache_quota_bytes: quota.max_cache_bytes,
        project_quota_exceeded: total_bytes > quota.max_project_bytes,
        cache_quota_exceeded: cache_bytes > quota.max_cache_bytes,
    }
}

/// Helper for tests or CLI callers that need a quick error if `id` is empty.
pub fn require_project_id(raw: Option<&str>) -> Result<String> {
    let s = raw.ok_or_else(|| anyhow!("缺少项目 ID"))?;
    validate_identifier(s, "项目 ID")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_rejects_traversal_and_special_chars() {
        assert!(validate_identifier("demo_game-01", "id").is_ok());
        assert!(validate_identifier("../escape", "id").is_err());
        assert!(validate_identifier("a/b", "id").is_err());
        assert!(validate_identifier(".hidden", "id").is_err());
        assert!(validate_identifier("", "id").is_err());
    }

    #[test]
    fn init_clean_cache_and_quota_preserve_all_durable_layers() {
        let root = env::temp_dir().join(format!(
            "ai-company-pstore-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = ProjectStore::new(
            root.clone(),
            ProjectQuota {
                max_project_bytes: 1024 * 1024,
                max_cache_bytes: 256 * 1024,
            },
        )
        .unwrap();

        let (layout, meta, created) = store
            .init_or_open("game_alpha", Some("Alpha Game"), Some("4.8"))
            .unwrap();
        assert!(created);
        assert_eq!(meta.name, "Alpha Game");
        assert_eq!(meta.engine_lock.as_deref(), Some("4.8"));

        // Reopen is idempotent and preserves metadata.
        let (_layout2, meta2, created2) = store.init_or_open("game_alpha", None, None).unwrap();
        assert!(!created2);
        assert_eq!(meta2.name, "Alpha Game");

        // Allocate employee workspace and verify disjoint temp root.
        let emp = store
            .allocate_employee_workspace("game_alpha", "emp_dev1")
            .unwrap();
        assert!(win_acl::ensure_disjoint_dirs(&emp.workspace_dir, &emp.temp_root).is_ok());

        // Populate durable files across repo, worktree, artifacts, releases, state, AND rebuildable cache.
        fs::write(layout.repo_dir.join("project.godot"), b"config_version=5").unwrap();
        fs::write(emp.workspace_dir.join("player.gd"), b"extends Node").unwrap();
        fs::create_dir_all(emp.workspace_dir.join(".godot")).unwrap();
        fs::write(
            emp.workspace_dir.join(".godot").join("cache.bin"),
            vec![1u8; 4096],
        )
        .unwrap();
        fs::write(layout.artifacts_dir.join("v1_sprite.png"), vec![9u8; 2048]).unwrap();
        fs::write(layout.releases_dir.join("game.pck"), vec![7u8; 1024]).unwrap();
        fs::create_dir_all(&layout.pgdata_dir).unwrap();
        fs::write(layout.pgdata_dir.join("PG_VERSION"), b"16").unwrap();
        fs::write(emp.temp_root.join("scratch.tmp"), vec![3u8; 8192]).unwrap();

        // Quota enforcement rejects oversized allocation.
        assert!(store.enforce_quota("game_alpha", 2 * 1024 * 1024).is_err());

        // Clean cache (including .godot engine cache) MUST preserve all durable data!
        let report = store.clean_rebuildable_cache("game_alpha", true).unwrap();
        assert!(report.freed_bytes >= 8192 + 4096);
        assert_eq!(report.pruned_engine_caches, 1);
        assert!(!emp.temp_root.join("scratch.tmp").exists());
        assert!(!emp.workspace_dir.join(".godot").exists());

        // Durable files remain intact and readable!
        assert_eq!(
            fs::read(layout.repo_dir.join("project.godot")).unwrap(),
            b"config_version=5"
        );
        assert_eq!(
            fs::read(emp.workspace_dir.join("player.gd")).unwrap(),
            b"extends Node"
        );
        assert_eq!(
            fs::read(layout.artifacts_dir.join("v1_sprite.png"))
                .unwrap()
                .len(),
            2048
        );
        assert_eq!(
            fs::read(layout.releases_dir.join("game.pck"))
                .unwrap()
                .len(),
            1024
        );
        assert_eq!(
            fs::read(layout.pgdata_dir.join("PG_VERSION")).unwrap(),
            b"16"
        );

        let projects = store.list_projects().unwrap();
        assert_eq!(projects.len(), 1);
        assert!(projects[0].has_pgdata);
        let _ = fs::remove_dir_all(&root);
    }
}
