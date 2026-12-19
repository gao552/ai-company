//! Authoritative Git repository, per-task branch/worktree isolation,
//! merge/conflict/rollback orchestration, large-asset (Git LFS / ArtifactStore)
//! policy, ownership enforcement, and authorized clean reconstruction.
use crate::{
    artifact_store::{ArtifactRef, ArtifactStore},
    project_store::{validate_identifier, ProjectLayout},
    win_acl,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

const DEFAULT_MAIN_BRANCH: &str = "main";
const DEFAULT_LARGE_ASSET_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB
const OWNERSHIP_REL_PATH: &str = ".ai-company/ownership.json";
const ASSET_POINTER_SUFFIX: &str = ".ai-asset.json";

const STANDARD_LFS_PATTERNS: &[&str] = &[
    "*.png", "*.jpg", "*.jpeg", "*.webp", "*.bmp", "*.tga", "*.exr", "*.hdr", "*.wav", "*.ogg",
    "*.mp3", "*.flac", "*.glb", "*.gltf", "*.fbx", "*.obj", "*.blend", "*.ttf", "*.otf", "*.woff2",
    "*.pck", "*.zip", "*.bin",
];

/// Typed Git commit reference matching `crates/application/src/delivery.rs`
/// (`kind = "git_ref"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRef {
    pub ref_type: String,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl GitRef {
    pub fn new(commit: impl Into<String>, branch: Option<String>, summary: Option<String>) -> Self {
        Self {
            ref_type: "git_ref".to_owned(),
            commit: commit.into(),
            branch,
            repo: Some("repo".to_owned()),
            summary,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LargeAssetMode {
    /// Use Git LFS for standard binary patterns when `git-lfs` is available;
    /// otherwise offload oversized files to `ArtifactStore` pointer files if a
    /// store is configured, or fail closed if neither is available.
    GitLfsOrArtifact,
    /// Require `git-lfs` to be installed and configured for binary patterns.
    GitLfsRequired,
    /// Always store files exceeding `threshold_bytes` in `ArtifactStore` and
    /// commit lightweight `.ai-asset.json` pointers in Git.
    ArtifactPointers,
    /// Allow binary files to be committed directly into Git without LFS/pointer
    /// enforcement (intended for small projects or tests).
    Direct,
}

impl Default for LargeAssetMode {
    fn default() -> Self {
        Self::GitLfsOrArtifact
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LargeAssetPolicy {
    pub mode: LargeAssetMode,
    pub threshold_bytes: u64,
    #[serde(default)]
    pub lfs_patterns: Vec<String>,
}

impl Default for LargeAssetPolicy {
    fn default() -> Self {
        Self {
            mode: LargeAssetMode::GitLfsOrArtifact,
            threshold_bytes: DEFAULT_LARGE_ASSET_THRESHOLD_BYTES,
            lfs_patterns: STANDARD_LFS_PATTERNS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

/// Repository-level ownership rules committed in `.ai-company/ownership.json`.
/// Enforces `project.godot` skeleton-first ownership so parallel module branches
/// cannot silently overwrite shared engine/skeleton files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipPolicy {
    pub schema_version: u32,
    pub default_branch: String,
    pub skeleton_owner: String,
    pub require_skeleton_first: bool,
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub module_owners: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub large_asset_policy: LargeAssetPolicy,
}

impl Default for OwnershipPolicy {
    fn default() -> Self {
        Self {
            schema_version: 1,
            default_branch: DEFAULT_MAIN_BRANCH.to_owned(),
            skeleton_owner: "skeleton_lead".to_owned(),
            require_skeleton_first: true,
            protected_paths: vec![
                "project.godot".into(),
                ".gitignore".into(),
                ".gitattributes".into(),
                OWNERSHIP_REL_PATH.into(),
            ],
            module_owners: BTreeMap::new(),
            large_asset_policy: LargeAssetPolicy::default(),
        }
    }
}

impl OwnershipPolicy {
    /// Validate that `changed_files` do not violate protected skeleton paths
    /// or another owner's claimed prefixes.
    pub fn check_violations(
        &self,
        actor_owner: &str,
        allowed_prefixes: &[String],
        allow_protected_paths: bool,
        changed_files: &[String],
    ) -> Vec<String> {
        let mut violations = Vec::new();
        let is_skeleton_owner = actor_owner == self.skeleton_owner || allow_protected_paths;

        for raw in changed_files {
            let path = normalize_rel_path(raw);
            if path.is_empty() {
                continue;
            }
            if !is_skeleton_owner
                && self
                    .protected_paths
                    .iter()
                    .any(|p| normalize_rel_path(p) == path)
            {
                violations.push(format!(
                    "受保护骨架文件 `{path}` 归 `{}` 所有，当前所有者 `{actor_owner}` 未获授权修改",
                    self.skeleton_owner
                ));
                continue;
            }
            if !allowed_prefixes.is_empty() && !is_skeleton_owner {
                let in_scope = allowed_prefixes.iter().any(|prefix| {
                    let norm = normalize_prefix(prefix);
                    path == norm || path.starts_with(&format!("{norm}/"))
                });
                if !in_scope {
                    violations.push(format!(
                        "文件 `{path}` 超出 `{actor_owner}` 授权路径范围（允许：{}）",
                        allowed_prefixes.join("、")
                    ));
                }
            }
            if !is_skeleton_owner {
                for (other_owner, prefixes) in &self.module_owners {
                    if other_owner == actor_owner {
                        continue;
                    }
                    if prefixes.iter().any(|prefix| {
                        let norm = normalize_prefix(prefix);
                        path == norm || path.starts_with(&format!("{norm}/"))
                    }) {
                        violations.push(format!(
                            "文件 `{path}` 属于其他模块所有者 `{other_owner}` 的独占目录"
                        ));
                    }
                }
            }
        }
        violations
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GodotSkeletonSpec {
    pub project_name: String,
    pub godot_version_lock: String,
    pub skeleton_owner: String,
    #[serde(default)]
    pub large_asset_policy: LargeAssetPolicy,
    #[serde(default)]
    pub module_owners: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub extra_directories: Vec<String>,
}

impl Default for GodotSkeletonSpec {
    fn default() -> Self {
        Self {
            project_name: "AI Company Godot Project".into(),
            godot_version_lock: "4.8".into(),
            skeleton_owner: "skeleton_lead".into(),
            large_asset_policy: LargeAssetPolicy::default(),
            module_owners: BTreeMap::new(),
            extra_directories: vec![
                "scenes".into(),
                "scripts".into(),
                "assets".into(),
                "tests".into(),
            ],
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub slot_id: String,
    pub branch: String,
    pub owner_id: String,
    pub base_commit: String,
    pub worktree_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_root: Option<PathBuf>,
    #[serde(default)]
    pub allowed_prefixes: Vec<String>,
    #[serde(default)]
    pub allow_protected_paths: bool,
    pub created_at_epoch_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_commit: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct WorktreeRegistry {
    records: BTreeMap<String, WorktreeRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublishedRefRecord {
    pub name: String,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub published_by: String,
    pub published_at_epoch_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PublishedRegistry {
    refs: BTreeMap<String, PublishedRefRecord>,
    commits: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepoStatus {
    pub repo_dir: PathBuf,
    pub default_branch: String,
    pub initialized: bool,
    pub baseline_ready: bool,
    pub head_commit: Option<String>,
    pub git_lfs_available: bool,
    pub git_lfs_configured: bool,
    pub ownership: Option<OwnershipPolicy>,
    pub worktrees: Vec<WorktreeRecord>,
    pub published_refs: Vec<PublishedRefRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorktreeCreateOptions {
    pub slot_id: String,
    pub branch: String,
    pub owner_id: String,
    pub base_ref: Option<String>,
    #[serde(default)]
    pub allowed_prefixes: Vec<String>,
    #[serde(default)]
    pub allow_protected_paths: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitWorktreeOptions {
    pub message: String,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub allow_empty: bool,
    pub enforce_ownership: bool,
    pub enforce_godot_hygiene: bool,
}

impl Default for CommitWorktreeOptions {
    fn default() -> Self {
        Self {
            message: "worktree checkpoint".into(),
            author_name: None,
            author_email: None,
            allow_empty: false,
            enforce_ownership: true,
            enforce_godot_hygiene: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitResult {
    pub git_ref: GitRef,
    pub changed_files: Vec<String>,
    pub offloaded_assets: Vec<String>,
    pub created_commit: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictStrategy {
    /// Abort merge immediately and report conflicting file paths.
    AbortAndReport,
    /// Leave the integration worktree in merge-conflict state so a human or
    /// integrator can resolve conflicts and call `resolve_conflicts_and_commit`.
    KeepForResolution,
    /// Favor target branch (`-X ours`) automatically on overlapping hunks.
    Ours,
    /// Favor incoming branch (`-X theirs`) automatically on overlapping hunks.
    Theirs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStatus {
    Merged,
    AlreadyUpToDate,
    ConflictedAborted,
    ConflictedPendingResolution,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeCheckReport {
    pub source_branch: String,
    pub target_branch: String,
    pub has_conflicts: bool,
    pub conflicting_files: Vec<String>,
    pub changed_files: Vec<String>,
    pub ownership_violations: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeOptions {
    pub source_branch: String,
    pub target_branch: Option<String>,
    pub message: Option<String>,
    pub strategy: ConflictStrategy,
    pub enforce_ownership: bool,
    pub publish_as: Option<String>,
    pub published_by: Option<String>,
}

impl MergeOptions {
    pub fn into_main(source_branch: impl Into<String>) -> Self {
        Self {
            source_branch: source_branch.into(),
            target_branch: None,
            message: None,
            strategy: ConflictStrategy::AbortAndReport,
            enforce_ownership: true,
            publish_as: None,
            published_by: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeReport {
    pub status: MergeStatus,
    pub source_branch: String,
    pub target_branch: String,
    pub previous_commit: String,
    pub backup_ref: String,
    pub merged_commit: Option<String>,
    pub conflicting_files: Vec<String>,
    pub changed_files: Vec<String>,
    pub integration_worktree: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub enum ConflictResolution {
    Ours,
    Theirs,
    Content(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackMode {
    /// History-preserving `git revert` of a commit (supports merge commits via `-m 1`).
    RevertCommit,
    /// Hard branch reset to `target_commit` after creating a backup ref.
    ResetToCommit,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RollbackReport {
    pub branch: String,
    pub mode: RollbackMode,
    pub previous_commit: String,
    pub backup_ref: String,
    pub resulting_commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconstructionAuth {
    /// Strict external / tester / downstream visibility: only commits explicitly
    /// published (baseline or accepted releases) are accessible.
    PublishedOnly,
    /// Caller may access published commits OR commits belonging to their own
    /// draft branch (`owner_id == caller_id`). Other employees' drafts remain
    /// strictly invisible.
    OwnerOrPublished { caller_id: String },
    /// Server-side authorized reviewer inspecting one specific submitted commit.
    AuthorizedReviewer { expected_commit: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReconstructReport {
    pub commit: String,
    pub dest_dir: PathBuf,
    pub file_count: u64,
    pub hydrated_assets: Vec<String>,
    pub lfs_smudged: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AssetPointerFile {
    schema_version: u32,
    kind: String,
    target_path: String,
    artifact: ArtifactRef,
}

/// Manages an authoritative project Git repository (`repo/`), isolated employee
/// worktrees (`worktrees/`), large-asset LFS/ArtifactStore policies, and
/// authorized published-commit reconstruction.
#[derive(Clone, Debug)]
pub struct ProjectGitRepo {
    repo_dir: PathBuf,
    worktrees_dir: PathBuf,
    cache_tmp_dir: Option<PathBuf>,
    artifacts_dir: Option<PathBuf>,
}

impl ProjectGitRepo {
    pub fn from_layout(layout: &ProjectLayout) -> Result<Self> {
        Self::new(
            layout.repo_dir.clone(),
            layout.worktrees_dir.clone(),
            Some(layout.cache_tmp_dir.clone()),
            Some(layout.artifacts_dir.clone()),
        )
    }

    pub fn new(
        repo_dir: PathBuf,
        worktrees_dir: PathBuf,
        cache_tmp_dir: Option<PathBuf>,
        artifacts_dir: Option<PathBuf>,
    ) -> Result<Self> {
        fs::create_dir_all(&repo_dir)
            .with_context(|| format!("无法创建主仓库目录 {}", repo_dir.display()))?;
        fs::create_dir_all(&worktrees_dir)
            .with_context(|| format!("无法创建工作副本目录 {}", worktrees_dir.display()))?;
        let repo_dir = win_acl::normalize_dir_path(&repo_dir)?;
        let worktrees_dir = win_acl::normalize_dir_path(&worktrees_dir)?;
        let cache_tmp_dir = match cache_tmp_dir {
            Some(d) => {
                fs::create_dir_all(&d)?;
                Some(win_acl::normalize_dir_path(&d)?)
            }
            None => None,
        };
        let artifacts_dir = match artifacts_dir {
            Some(d) => {
                fs::create_dir_all(&d)?;
                Some(win_acl::normalize_dir_path(&d)?)
            }
            None => None,
        };
        Ok(Self {
            repo_dir,
            worktrees_dir,
            cache_tmp_dir,
            artifacts_dir,
        })
    }

    /// Resolve a sibling `repo/` directory for a configured `worktrees/` root,
    /// returning `Some` only if `repo/.git` already exists and has at least one
    /// commit.
    pub fn discover_initialized_for_worktrees(worktrees_root: &Path) -> Option<Self> {
        let parent = worktrees_root.parent()?;
        let repo_dir = parent.join("repo");
        if !repo_dir.join(".git").exists() {
            return None;
        }
        let cache_tmp = parent.join("cache").join("tmp");
        let artifacts = parent.join("artifacts");
        let repo = Self::new(
            repo_dir,
            worktrees_root.to_path_buf(),
            cache_tmp.is_dir().then_some(cache_tmp),
            artifacts.is_dir().then_some(artifacts),
        )
        .ok()?;
        repo.head_commit().ok().flatten()?;
        Some(repo)
    }

    pub fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    pub fn worktrees_dir(&self) -> &Path {
        &self.worktrees_dir
    }

    pub fn is_initialized(&self) -> bool {
        self.repo_dir.join(".git").exists()
    }

    fn admin_dir(&self) -> PathBuf {
        self.repo_dir.join(".git").join("ai_company")
    }

    fn worktree_registry_path(&self) -> PathBuf {
        self.admin_dir().join("worktrees.json")
    }

    fn published_registry_path(&self) -> PathBuf {
        self.admin_dir().join("published.json")
    }

    fn integration_worktree_dir(&self, target_branch: &str) -> PathBuf {
        let slug: String = target_branch
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.admin_dir()
            .join("integrate")
            .join(if slug.is_empty() { "main" } else { &slug })
    }

    /// Probe whether `git-lfs` is available on the host.
    pub fn is_git_lfs_available() -> bool {
        let mut cmd = Command::new("git");
        cmd.args(["lfs", "version"]);
        configure_git_cmd(&mut cmd);
        cmd.output().is_ok_and(|o| o.status.success())
    }

    /// Initialize the authoritative Git repository in `repo_dir` without
    /// creating any commits yet.
    pub fn init_main_repo(&self, default_branch: Option<&str>, enable_lfs: bool) -> Result<()> {
        let branch = default_branch
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MAIN_BRANCH);
        validate_branch_name(branch)?;
        if !self.is_initialized() {
            run_git(&self.repo_dir, &["init", "-b", branch])?;
        }
        // Always set repo-local identity & Windows-safe Git config (never global).
        run_git(&self.repo_dir, &["config", "user.name", "AI Company Repo"])?;
        run_git(
            &self.repo_dir,
            &["config", "user.email", "repo@ai-company.local"],
        )?;
        run_git(&self.repo_dir, &["config", "core.autocrlf", "false"])?;
        run_git(&self.repo_dir, &["config", "core.quotepath", "false"])?;
        run_git(&self.repo_dir, &["config", "core.longpaths", "true"])?;
        run_git(&self.repo_dir, &["config", "gc.auto", "0"])?;

        fs::create_dir_all(self.admin_dir()).context("创建仓库管理目录失败")?;

        if enable_lfs {
            ensure!(
                Self::is_git_lfs_available(),
                "已要求启用 Git LFS，但当前环境未安装 git-lfs"
            );
            run_git(&self.repo_dir, &["lfs", "install", "--local"])?;
        } else if Self::is_git_lfs_available() {
            let _ = run_git(&self.repo_dir, &["lfs", "install", "--local"]);
        }
        Ok(())
    }

    /// Initialize a baseline Godot 4 project skeleton on the default branch
    /// (`main`) with `.gitignore` (ignoring `.godot/` while preserving
    /// `.import`/`.uid`), `.gitattributes` (LFS/text rules), `project.godot`
    /// with version lock, minimal main scene/script, and `.ai-company/ownership.json`.
    /// Marks the baseline commit as published so parallel module worktrees can
    /// branch from it.
    pub fn init_godot_skeleton(&self, spec: &GodotSkeletonSpec) -> Result<GitRef> {
        let enable_lfs_required = spec.large_asset_policy.mode == LargeAssetMode::GitLfsRequired;
        self.init_main_repo(Some(DEFAULT_MAIN_BRANCH), enable_lfs_required)?;

        ensure!(
            self.head_commit()?.is_none(),
            "主仓库已存在基线提交，不能重复初始化骨架"
        );

        let use_lfs = match spec.large_asset_policy.mode {
            LargeAssetMode::GitLfsRequired => true,
            LargeAssetMode::GitLfsOrArtifact => Self::is_git_lfs_available(),
            LargeAssetMode::ArtifactPointers | LargeAssetMode::Direct => false,
        };

        let ownership = OwnershipPolicy {
            schema_version: 1,
            default_branch: DEFAULT_MAIN_BRANCH.to_owned(),
            skeleton_owner: spec.skeleton_owner.clone(),
            require_skeleton_first: true,
            protected_paths: vec![
                "project.godot".into(),
                ".gitignore".into(),
                ".gitattributes".into(),
                OWNERSHIP_REL_PATH.into(),
            ],
            module_owners: spec.module_owners.clone(),
            large_asset_policy: spec.large_asset_policy.clone(),
        };

        // Create standard skeleton directories.
        for dir in &spec.extra_directories {
            let norm = normalize_rel_path(dir);
            if !norm.is_empty() {
                let target = safe_join(&self.repo_dir, &norm)?;
                fs::create_dir_all(&target)?;
                let keep = target.join(".gitkeep");
                if !keep.exists() {
                    fs::write(&keep, b"")?;
                }
            }
        }
        fs::create_dir_all(self.repo_dir.join("scenes"))?;
        fs::create_dir_all(self.repo_dir.join("scripts"))?;
        fs::create_dir_all(self.repo_dir.join(".ai-company"))?;

        // 1. Godot .gitignore: ignore `.godot/` and runtime scratch dirs; NEVER ignore `.import` or `.uid`.
        fs::write(self.repo_dir.join(".gitignore"), godot_gitignore_content())?;

        // 2. .gitattributes: consistent LF for text/Godot scenes/scripts + optional Git LFS rules.
        fs::write(
            self.repo_dir.join(".gitattributes"),
            godot_gitattributes_content(&spec.large_asset_policy, use_lfs),
        )?;

        // 3. project.godot with engine lock and baseline main scene.
        let project_godot = format!(
            concat!(
                "; Engine configuration file.\n",
                "; Owned by baseline skeleton lead; parallel module branches must not overwrite directly.\n",
                "config_version=5\n\n",
                "[application]\n",
                "config/name=\"{name}\"\n",
                "run/main_scene=\"res://scenes/main.tscn\"\n",
                "config/features=PackedStringArray(\"{ver}\", \"GL Compatibility\")\n\n",
                "[ai_company]\n",
                "godot_version=\"{ver}\"\n"
            ),
            name = spec.project_name.replace('"', "\\\""),
            ver = spec.godot_version_lock.trim()
        );
        fs::write(self.repo_dir.join("project.godot"), project_godot)?;

        // 4. Minimal runnable baseline main scene & script with pre-seeded Godot 4
        // UID sidecar so parallel branches never regenerate conflicting `main.gd.uid`.
        fs::write(
            self.repo_dir.join("scripts/main.gd"),
            "extends Node\n\nfunc _ready() -> void:\n\tpass\n",
        )?;
        fs::write(
            self.repo_dir.join("scripts/main.gd.uid"),
            "uid://bbcdrsvqjxmcn\n",
        )?;
        fs::write(
            self.repo_dir.join("scenes/main.tscn"),
            concat!(
                "[gd_scene load_steps=2 format=3 uid=\"uid://bbcdrsvqjxmcp\"]\n\n",
                "[ext_resource type=\"Script\" uid=\"uid://bbcdrsvqjxmcn\" path=\"res://scripts/main.gd\" id=\"1_main\"]\n\n",
                "[node name=\"Main\" type=\"Node\"]\n",
                "script = ExtResource(\"1_main\")\n"
            ),
        )?;

        // 5. Ownership policy.
        write_json_atomic(&self.repo_dir.join(OWNERSHIP_REL_PATH), &ownership)?;

        run_git(&self.repo_dir, &["add", "-A"])?;
        let msg = format!(
            "chore(skeleton): initialize baseline Godot {} project skeleton",
            spec.godot_version_lock.trim()
        );
        run_git_commit(&self.repo_dir, &msg, &spec.skeleton_owner, None)?;
        let commit = self
            .head_commit()?
            .ok_or_else(|| anyhow!("基线骨架提交后未产生 HEAD 提交"))?;

        self.publish_commit(
            "baseline",
            &commit,
            Some(DEFAULT_MAIN_BRANCH.to_owned()),
            &spec.skeleton_owner,
            Some("Godot baseline skeleton".into()),
        )?;

        Ok(GitRef::new(
            commit,
            Some(DEFAULT_MAIN_BRANCH.to_owned()),
            Some(msg),
        ))
    }

    /// Commit an arbitrary initial baseline (for non-Godot repos or custom
    /// pre-populated trees) and mark it as published.
    pub fn commit_custom_baseline(
        &self,
        ownership: &OwnershipPolicy,
        message: &str,
    ) -> Result<GitRef> {
        let require_lfs = ownership.large_asset_policy.mode == LargeAssetMode::GitLfsRequired;
        self.init_main_repo(Some(&ownership.default_branch), require_lfs)?;
        ensure!(
            self.head_commit()?.is_none(),
            "主仓库已存在基线提交，不能重复初始化"
        );
        fs::create_dir_all(self.repo_dir.join(".ai-company"))?;
        write_json_atomic(&self.repo_dir.join(OWNERSHIP_REL_PATH), ownership)?;
        if !self.repo_dir.join(".gitignore").exists() {
            fs::write(self.repo_dir.join(".gitignore"), godot_gitignore_content())?;
        }
        run_git(&self.repo_dir, &["add", "-A"])?;
        run_git_commit(&self.repo_dir, message, &ownership.skeleton_owner, None)?;
        let commit = self
            .head_commit()?
            .ok_or_else(|| anyhow!("基线提交后未产生 HEAD 提交"))?;
        self.publish_commit(
            "baseline",
            &commit,
            Some(ownership.default_branch.clone()),
            &ownership.skeleton_owner,
            Some(message.to_owned()),
        )?;
        Ok(GitRef::new(
            commit,
            Some(ownership.default_branch.clone()),
            Some(message.to_owned()),
        ))
    }

    pub fn load_ownership(&self) -> Result<Option<OwnershipPolicy>> {
        let p = self.repo_dir.join(OWNERSHIP_REL_PATH);
        if !p.is_file() {
            return Ok(None);
        }
        let policy: OwnershipPolicy = serde_json::from_slice(&fs::read(&p)?)
            .with_context(|| format!("解析 {} 失败", p.display()))?;
        Ok(Some(policy))
    }

    pub fn head_commit(&self) -> Result<Option<String>> {
        if !self.is_initialized() {
            return Ok(None);
        }
        let out = run_git_raw(&self.repo_dir, &["rev-parse", "--verify", "HEAD"])?;
        if !out.status.success() {
            return Ok(None);
        }
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if sha.is_empty() {
            Ok(None)
        } else {
            Ok(Some(sha))
        }
    }

    pub fn resolve_rev(&self, rev: &str) -> Result<String> {
        let out = run_git(
            &self.repo_dir,
            &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
        )?;
        Ok(out.trim().to_owned())
    }

    pub fn commit_exists(&self, commit: &str) -> bool {
        if !(7..=64).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        self.resolve_rev(commit).is_ok()
    }

    /// Enforce that a baseline commit (and `project.godot` when
    /// `require_skeleton_first` is enabled) exists before spawning parallel
    /// employee branches.
    pub fn require_baseline_skeleton(&self, base_ref: Option<&str>) -> Result<String> {
        ensure!(
            self.is_initialized(),
            "项目 Git 主仓库尚未初始化，请先初始化基线骨架"
        );
        let ownership = self.load_ownership()?.unwrap_or_default();
        let target_ref = base_ref.unwrap_or(&ownership.default_branch);
        let commit = self.resolve_rev(target_ref).with_context(|| {
            format!("基线分支 `{target_ref}` 尚无提交，必须先合入基线骨架后才能创建并行工作副本")
        })?;
        if ownership.require_skeleton_first {
            let tree_check = run_git_raw(
                &self.repo_dir,
                &["cat-file", "-e", &format!("{commit}:project.godot")],
            )?;
            if !tree_check.status.success() {
                // Only require project.godot if ownership protects it.
                if ownership
                    .protected_paths
                    .iter()
                    .any(|p| normalize_rel_path(p) == "project.godot")
                {
                    bail!(
                        "基线提交 `{commit}` 缺少 `project.godot` 骨架文件，请先合入基线骨架后再并行开发"
                    );
                }
            }
        }
        Ok(commit)
    }

    pub fn status(&self) -> Result<RepoStatus> {
        let initialized = self.is_initialized();
        let ownership = if initialized {
            self.load_ownership()?
        } else {
            None
        };
        let default_branch = ownership
            .as_ref()
            .map(|o| o.default_branch.clone())
            .unwrap_or_else(|| DEFAULT_MAIN_BRANCH.to_owned());
        let head_commit = self.head_commit()?;
        let baseline_ready = self.require_baseline_skeleton(None).is_ok();
        let git_lfs_available = Self::is_git_lfs_available();
        let git_lfs_configured = self.repo_dir.join(".gitattributes").is_file()
            && fs::read_to_string(self.repo_dir.join(".gitattributes"))
                .map(|s| s.contains("filter=lfs"))
                .unwrap_or(false);
        let worktrees = self
            .load_worktree_registry()
            .map(|r| r.records.into_values().collect())
            .unwrap_or_default();
        let published_refs = self
            .load_published_registry()
            .map(|r| r.refs.into_values().collect())
            .unwrap_or_default();

        Ok(RepoStatus {
            repo_dir: self.repo_dir.clone(),
            default_branch,
            initialized,
            baseline_ready,
            head_commit,
            git_lfs_available,
            git_lfs_configured,
            ownership,
            worktrees,
            published_refs,
        })
    }

    /// Create an isolated per-task branch and `git worktree` under
    /// `worktrees_dir/<slot_id>` with Windows ACL preparation and a strictly
    /// disjoint temp directory. The new branch is private (draft) to `owner_id`
    /// until explicitly published.
    pub fn create_worktree(&self, opts: &WorktreeCreateOptions) -> Result<WorktreeRecord> {
        let slot = validate_identifier(&opts.slot_id, "工作副本标识")?;
        validate_branch_name(&opts.branch)?;
        ensure!(!opts.owner_id.trim().is_empty(), "必须指定工作副本所有者");

        let base_commit = self.require_baseline_skeleton(opts.base_ref.as_deref())?;
        let wt_raw = self.worktrees_dir.join(&slot);
        ensure!(
            !wt_raw.exists(),
            "工作副本目录已存在：{}（如需复用请先清理或更换 slot_id）",
            wt_raw.display()
        );

        let branch_exists = run_git_raw(
            &self.repo_dir,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", opts.branch),
            ],
        )?
        .status
        .success();

        let wt_str = wt_raw.to_string_lossy().into_owned();
        if branch_exists {
            run_git(&self.repo_dir, &["worktree", "add", &wt_str, &opts.branch])?;
        } else {
            run_git(
                &self.repo_dir,
                &["worktree", "add", "-b", &opts.branch, &wt_str, &base_commit],
            )?;
        }

        let worktree_dir = win_acl::prepare_sandbox_dir(&wt_raw, "员工工作副本")?;
        let temp_root = match &self.cache_tmp_dir {
            Some(root) => {
                let tmp = win_acl::prepare_sandbox_dir(&root.join(&slot), "员工临时缓存目录")?;
                win_acl::ensure_disjoint_dirs(&worktree_dir, &tmp)?;
                Some(tmp)
            }
            None => None,
        };

        let record = WorktreeRecord {
            slot_id: slot.clone(),
            branch: opts.branch.clone(),
            owner_id: opts.owner_id.trim().to_owned(),
            base_commit: base_commit.clone(),
            worktree_dir,
            temp_root,
            allowed_prefixes: opts
                .allowed_prefixes
                .iter()
                .map(|p| normalize_prefix(p))
                .filter(|p| !p.is_empty())
                .collect(),
            allow_protected_paths: opts.allow_protected_paths,
            created_at_epoch_s: now_epoch_s(),
            latest_commit: Some(base_commit),
        };
        let mut reg = self.load_worktree_registry()?;
        reg.records.insert(slot, record.clone());
        self.save_worktree_registry(&reg)?;
        Ok(record)
    }

    pub fn get_worktree(&self, slot_id: &str) -> Result<Option<WorktreeRecord>> {
        let slot = validate_identifier(slot_id, "工作副本标识")?;
        let reg = self.load_worktree_registry()?;
        Ok(reg.records.get(&slot).cloned())
    }

    /// Remove a task worktree (and optionally delete its local branch).
    pub fn remove_worktree(&self, slot_id: &str, delete_branch: bool) -> Result<()> {
        let slot = validate_identifier(slot_id, "工作副本标识")?;
        let mut reg = self.load_worktree_registry()?;
        let rec = reg.records.remove(&slot);
        if let Some(record) = &rec {
            let wt_str = record.worktree_dir.to_string_lossy().into_owned();
            let _ = run_git_raw(&self.repo_dir, &["worktree", "remove", "--force", &wt_str]);
            if record.worktree_dir.exists() {
                let _ = fs::remove_dir_all(&record.worktree_dir);
            }
            let _ = run_git_raw(&self.repo_dir, &["worktree", "prune"]);
            if delete_branch {
                let _ = run_git_raw(&self.repo_dir, &["branch", "-D", &record.branch]);
            }
        }
        self.save_worktree_registry(&reg)?;
        Ok(())
    }

    /// Stage and commit changes inside an employee's task worktree onto its
    /// private branch, enforcing:
    /// 1. `.godot/` and runtime scratch dirs (`_shared/`, `_inputs/`, `_tmp/`)
    ///    are NEVER tracked.
    /// 2. Large-asset policy (Git LFS or `ArtifactStore` pointer offloading).
    /// 3. Skeleton/module ownership policy (`project.godot` protection).
    pub fn commit_worktree(
        &self,
        slot_id: &str,
        opts: &CommitWorktreeOptions,
    ) -> Result<CommitResult> {
        let slot = validate_identifier(slot_id, "工作副本标识")?;
        let mut reg = self.load_worktree_registry()?;
        let record = reg
            .records
            .get(&slot)
            .cloned()
            .ok_or_else(|| anyhow!("未找到工作副本记录：{slot}"))?;
        ensure!(
            record.worktree_dir.is_dir(),
            "工作副本目录不存在：{}",
            record.worktree_dir.display()
        );

        let ownership = self.load_ownership()?.unwrap_or_default();

        // 1. Enforce large-asset policy before staging.
        let offloaded_assets =
            self.enforce_large_asset_policy(&record.worktree_dir, &ownership.large_asset_policy)?;

        // 2. Stage all non-ignored files, explicitly excluding forbidden runtime/cache dirs.
        run_git(&record.worktree_dir, &["add", "-A"])?;
        for forbidden in [".godot", "_shared", "_inputs", "_tmp"] {
            let _ = run_git_raw(
                &record.worktree_dir,
                &["reset", "-q", "HEAD", "--", forbidden],
            );
            let _ = run_git_raw(
                &record.worktree_dir,
                &[
                    "rm",
                    "-r",
                    "--cached",
                    "--ignore-unmatch",
                    "--quiet",
                    forbidden,
                ],
            );
        }

        // Verify no `.godot/` path ended up in the index.
        if opts.enforce_godot_hygiene {
            let tracked = self.list_staged_or_tracked_files(&record.worktree_dir)?;
            let godot_leaks: Vec<String> = tracked
                .into_iter()
                .filter(|p| p == ".godot" || p.starts_with(".godot/"))
                .collect();
            ensure!(
                godot_leaks.is_empty(),
                "禁止将 `.godot/` 引擎缓存纳入 Git 跟踪：{}",
                godot_leaks.join("、")
            );
        }

        // Collect files changed in this commit.
        let staged_out = run_git(&record.worktree_dir, &["diff", "--cached", "--name-only"])?;
        let changed_files: Vec<String> = staged_out
            .lines()
            .map(normalize_rel_path)
            .filter(|s| !s.is_empty())
            .collect();

        if changed_files.is_empty() && !opts.allow_empty {
            let head = run_git(&record.worktree_dir, &["rev-parse", "HEAD"])?
                .trim()
                .to_owned();
            return Ok(CommitResult {
                git_ref: GitRef::new(head, Some(record.branch.clone()), Some("no changes".into())),
                changed_files: Vec::new(),
                offloaded_assets,
                created_commit: false,
            });
        }

        // 3. Enforce ownership rules on changed files (relative to staged diff).
        if opts.enforce_ownership {
            let violations = ownership.check_violations(
                &record.owner_id,
                &record.allowed_prefixes,
                record.allow_protected_paths,
                &changed_files,
            );
            if !violations.is_empty() {
                // Unstage to leave worktree clean of invalid staged state.
                let _ = run_git_raw(&record.worktree_dir, &["reset", "-q"]);
                bail!("所有权规范拦截提交：{}", violations.join("；"));
            }
        }

        let author = opts.author_name.as_deref().unwrap_or(&record.owner_id);
        let mut commit_args = vec!["commit", "-m", &opts.message];
        if opts.allow_empty {
            commit_args.push("--allow-empty");
        }
        run_git_with_author(
            &record.worktree_dir,
            &commit_args,
            author,
            opts.author_email.as_deref(),
        )?;

        let commit = run_git(&record.worktree_dir, &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();

        if let Some(entry) = reg.records.get_mut(&slot) {
            entry.latest_commit = Some(commit.clone());
        }
        self.save_worktree_registry(&reg)?;

        Ok(CommitResult {
            git_ref: GitRef::new(commit, Some(record.branch), Some(opts.message.clone())),
            changed_files,
            offloaded_assets,
            created_commit: true,
        })
    }

    fn enforce_large_asset_policy(
        &self,
        worktree_dir: &Path,
        policy: &LargeAssetPolicy,
    ) -> Result<Vec<String>> {
        if policy.mode == LargeAssetMode::Direct {
            return Ok(Vec::new());
        }
        let lfs_active = self.repo_dir.join(".gitattributes").is_file()
            && fs::read_to_string(self.repo_dir.join(".gitattributes"))
                .map(|s| s.contains("filter=lfs"))
                .unwrap_or(false)
            && Self::is_git_lfs_available();

        let mut offloaded = Vec::new();
        let mut stack = vec![worktree_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if ft.is_dir() {
                    if matches!(
                        name_str.as_ref(),
                        ".git" | ".godot" | "_shared" | "_inputs" | "_tmp" | "node_modules"
                    ) {
                        continue;
                    }
                    stack.push(p);
                    continue;
                }
                if !ft.is_file() || name_str.ends_with(ASSET_POINTER_SUFFIX) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.len() < policy.threshold_bytes {
                    continue;
                }
                let rel = normalize_rel_path(
                    &p.strip_prefix(worktree_dir).unwrap_or(&p).to_string_lossy(),
                );
                if matches!(rel.as_str(), ".gitignore" | ".gitattributes")
                    || rel.starts_with(".ai-company/")
                {
                    continue;
                }
                let tracked_by_lfs = lfs_active && matches_any_glob(&rel, &policy.lfs_patterns);
                match policy.mode {
                    LargeAssetMode::GitLfsRequired => {
                        ensure!(
                            tracked_by_lfs,
                            "大资源 `{rel}`（{} 字节）超过阈值且未匹配 Git LFS 规则",
                            meta.len()
                        );
                    }
                    LargeAssetMode::GitLfsOrArtifact if tracked_by_lfs => {
                        // Handled cleanly by Git LFS filter.
                    }
                    LargeAssetMode::GitLfsOrArtifact | LargeAssetMode::ArtifactPointers => {
                        let Some(artifacts_dir) = &self.artifacts_dir else {
                            bail!(
                                "大资源 `{rel}`（{} 字节）超过阈值，但既未启用 Git LFS 也未配置制品存储",
                                meta.len()
                            );
                        };
                        let store = ArtifactStore::new(artifacts_dir.clone())?;
                        let art_ref = store.capture_file(worktree_dir, &rel)?;
                        let pointer_rel = format!("{rel}{ASSET_POINTER_SUFFIX}");
                        let pointer_abs = safe_join(worktree_dir, &pointer_rel)?;
                        let pointer = AssetPointerFile {
                            schema_version: 1,
                            kind: "ai_company_artifact_pointer".into(),
                            target_path: rel.clone(),
                            artifact: art_ref,
                        };
                        write_json_atomic(&pointer_abs, &pointer)?;
                        fs::remove_file(&p).with_context(|| {
                            format!("替换大资源为制品指针时移除原文件失败：{rel}")
                        })?;
                        offloaded.push(rel);
                    }
                    LargeAssetMode::Direct => {}
                }
            }
        }
        Ok(offloaded)
    }

    fn list_staged_or_tracked_files(&self, dir: &Path) -> Result<Vec<String>> {
        let out = run_git(dir, &["ls-files"])?;
        Ok(out
            .lines()
            .map(normalize_rel_path)
            .filter(|s| !s.is_empty())
            .collect())
    }

    /// Non-destructive merge conflict and ownership pre-check using
    /// `git merge-tree --write-tree`. Never mutates any worktree or ref.
    pub fn check_merge_conflicts(
        &self,
        source_branch: &str,
        target_branch: Option<&str>,
    ) -> Result<MergeCheckReport> {
        let ownership = self.load_ownership()?.unwrap_or_default();
        let target = target_branch.unwrap_or(&ownership.default_branch);
        let target_sha = self.resolve_rev(target)?;
        let source_sha = self.resolve_rev(source_branch)?;

        let changed_files = self.branch_changed_files(&target_sha, &source_sha)?;

        // Check ownership violations for the source branch if registered.
        let reg = self.load_worktree_registry()?;
        let ownership_violations = reg
            .records
            .values()
            .find(|r| r.branch == source_branch)
            .map(|rec| {
                ownership.check_violations(
                    &rec.owner_id,
                    &rec.allowed_prefixes,
                    rec.allow_protected_paths,
                    &changed_files,
                )
            })
            .unwrap_or_default();

        let out = run_git_raw(
            &self.repo_dir,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                &target_sha,
                &source_sha,
            ],
        )?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (has_conflicts, conflicting_files) = if out.status.success() {
            (false, Vec::new())
        } else {
            let mut files = BTreeSet::new();
            // Output format of `git merge-tree --write-tree --name-only`:
            // line 0: <tree-oid>
            // lines 1..blank: conflicting file paths
            // after blank: human-readable CONFLICT (...) info messages
            for line in stdout.lines().skip(1) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                files.insert(normalize_rel_path(trimmed));
            }
            (true, files.into_iter().collect())
        };

        Ok(MergeCheckReport {
            source_branch: source_branch.to_owned(),
            target_branch: target.to_owned(),
            has_conflicts,
            conflicting_files,
            changed_files,
            ownership_violations,
        })
    }

    fn ensure_integration_worktree(&self, target_branch: &str) -> Result<PathBuf> {
        validate_branch_name(target_branch)?;
        let wt_dir = self.integration_worktree_dir(target_branch);
        if wt_dir.is_dir() && wt_dir.join(".git").exists() {
            // Ensure target_branch is checked out and clean if not mid-merge.
            let _ = run_git_raw(&wt_dir, &["checkout", target_branch]);
            return win_acl::normalize_dir_path(&wt_dir);
        }
        if let Some(parent) = wt_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        // If `repo_dir` itself currently has `target_branch` checked out, detach
        // `repo_dir` at HEAD so the dedicated integration worktree can cleanly
        // own `target_branch` without `already used by worktree` errors.
        let current_main = run_git_raw(&self.repo_dir, &["symbolic-ref", "--short", "HEAD"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        if current_main.as_deref() == Some(target_branch) {
            run_git(&self.repo_dir, &["checkout", "--detach", "HEAD"])?;
        }

        let wt_str = wt_dir.to_string_lossy().into_owned();
        run_git(&self.repo_dir, &["worktree", "add", &wt_str, target_branch])?;
        win_acl::normalize_dir_path(&wt_dir)
    }

    fn sync_main_repo_head_if_detached(&self, target_branch: &str) {
        if let Ok(sha) = self.resolve_rev(target_branch) {
            let detached = run_git_raw(&self.repo_dir, &["symbolic-ref", "--short", "HEAD"])
                .map(|o| !o.status.success())
                .unwrap_or(false);
            if detached {
                let _ = run_git_raw(&self.repo_dir, &["checkout", "--detach", &sha]);
            }
        }
    }

    /// Merge `source_branch` into `target_branch` (default `main`) using a
    /// dedicated integration worktree. Creates a backup ref before merging so
    /// rollback is always deterministic.
    pub fn merge_branch(&self, opts: &MergeOptions) -> Result<MergeReport> {
        let ownership = self.load_ownership()?.unwrap_or_default();
        let target = opts
            .target_branch
            .as_deref()
            .unwrap_or(&ownership.default_branch);
        let previous_commit = self.resolve_rev(target)?;
        let source_commit = self.resolve_rev(&opts.source_branch)?;

        let changed_files = self.branch_changed_files(&previous_commit, &source_commit)?;

        if opts.enforce_ownership {
            let reg = self.load_worktree_registry()?;
            if let Some(rec) = reg
                .records
                .values()
                .find(|r| r.branch == opts.source_branch)
            {
                let violations = ownership.check_violations(
                    &rec.owner_id,
                    &rec.allowed_prefixes,
                    rec.allow_protected_paths,
                    &changed_files,
                );
                ensure!(
                    violations.is_empty(),
                    "合并被所有权规范拦截：{}",
                    violations.join("；")
                );
            }
        }

        let backup_ref = self.create_backup_ref(target, &previous_commit)?;

        // Check if already ancestor (up-to-date).
        let is_ancestor = run_git_raw(
            &self.repo_dir,
            &[
                "merge-base",
                "--is-ancestor",
                &source_commit,
                &previous_commit,
            ],
        )?
        .status
        .success();
        if is_ancestor {
            return Ok(MergeReport {
                status: MergeStatus::AlreadyUpToDate,
                source_branch: opts.source_branch.clone(),
                target_branch: target.to_owned(),
                previous_commit: previous_commit.clone(),
                backup_ref,
                merged_commit: Some(previous_commit),
                conflicting_files: Vec::new(),
                changed_files: Vec::new(),
                integration_worktree: None,
            });
        }

        let wt = self.ensure_integration_worktree(target)?;
        // Abort any stale merge if starting a fresh merge attempt.
        if wt.join(".git").exists() {
            let _ = run_git_raw(&wt, &["merge", "--abort"]);
        }

        let msg = opts.message.clone().unwrap_or_else(|| {
            format!("merge: integrate `{}` into `{target}`", opts.source_branch)
        });
        let mut args = vec!["merge", "--no-ff", "-m", &msg];
        match opts.strategy {
            ConflictStrategy::Ours => {
                args.push("-X");
                args.push("ours");
            }
            ConflictStrategy::Theirs => {
                args.push("-X");
                args.push("theirs");
            }
            ConflictStrategy::AbortAndReport | ConflictStrategy::KeepForResolution => {}
        }
        args.push(&opts.source_branch);

        let merge_out = run_git_raw_with_author(&wt, &args, "AI Company Integrator", None)?;
        if merge_out.status.success() {
            let merged_commit = run_git(&wt, &["rev-parse", "HEAD"])?.trim().to_owned();
            self.sync_main_repo_head_if_detached(target);
            if let Some(pub_name) = &opts.publish_as {
                self.publish_commit(
                    pub_name,
                    &merged_commit,
                    Some(target.to_owned()),
                    opts.published_by.as_deref().unwrap_or("integrator"),
                    Some(msg),
                )?;
            }
            return Ok(MergeReport {
                status: MergeStatus::Merged,
                source_branch: opts.source_branch.clone(),
                target_branch: target.to_owned(),
                previous_commit,
                backup_ref,
                merged_commit: Some(merged_commit),
                conflicting_files: Vec::new(),
                changed_files,
                integration_worktree: Some(wt),
            });
        }

        // Gather unmerged conflicting paths.
        let conflict_out = run_git_raw(&wt, &["diff", "--name-only", "--diff-filter=U"])?;
        let conflicts: Vec<String> = String::from_utf8_lossy(&conflict_out.stdout)
            .lines()
            .map(normalize_rel_path)
            .filter(|s| !s.is_empty())
            .collect();

        if conflicts.is_empty() {
            let stderr = String::from_utf8_lossy(&merge_out.stderr);
            let stdout = String::from_utf8_lossy(&merge_out.stdout);
            let _ = run_git_raw(&wt, &["merge", "--abort"]);
            bail!(
                "Git 合并失败（非冲突错误）：{}\n{}",
                stdout.trim(),
                stderr.trim()
            );
        }

        match opts.strategy {
            ConflictStrategy::KeepForResolution => Ok(MergeReport {
                status: MergeStatus::ConflictedPendingResolution,
                source_branch: opts.source_branch.clone(),
                target_branch: target.to_owned(),
                previous_commit,
                backup_ref,
                merged_commit: None,
                conflicting_files: conflicts,
                changed_files,
                integration_worktree: Some(wt),
            }),
            _ => {
                let _ = run_git_raw(&wt, &["merge", "--abort"]);
                Ok(MergeReport {
                    status: MergeStatus::ConflictedAborted,
                    source_branch: opts.source_branch.clone(),
                    target_branch: target.to_owned(),
                    previous_commit,
                    backup_ref,
                    merged_commit: None,
                    conflicting_files: conflicts,
                    changed_files,
                    integration_worktree: None,
                })
            }
        }
    }

    /// Resolve pending merge conflicts inside the integration worktree for
    /// `target_branch`, verify no conflict markers remain, and finalize the
    /// merge commit.
    pub fn resolve_conflicts_and_commit(
        &self,
        target_branch: Option<&str>,
        resolutions: &BTreeMap<String, ConflictResolution>,
        message: Option<&str>,
    ) -> Result<GitRef> {
        let ownership = self.load_ownership()?.unwrap_or_default();
        let target = target_branch.unwrap_or(&ownership.default_branch);
        let wt = self.ensure_integration_worktree(target)?;

        for (raw_path, resolution) in resolutions {
            let rel = normalize_rel_path(raw_path);
            ensure!(!rel.is_empty(), "冲突文件路径不能为空");
            match resolution {
                ConflictResolution::Ours => {
                    run_git(&wt, &["checkout", "--ours", "--", &rel])?;
                    run_git(&wt, &["add", "--", &rel])?;
                }
                ConflictResolution::Theirs => {
                    run_git(&wt, &["checkout", "--theirs", "--", &rel])?;
                    run_git(&wt, &["add", "--", &rel])?;
                }
                ConflictResolution::Content(bytes) => {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        ensure!(
                            !contains_conflict_markers(text),
                            "已解决文件 `{rel}` 仍包含未清理的 Git 冲突标记"
                        );
                    }
                    let abs = safe_join(&wt, &rel)?;
                    if let Some(parent) = abs.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&abs, bytes)?;
                    run_git(&wt, &["add", "--", &rel])?;
                }
            }
        }

        // Ensure no unmerged files remain.
        let remaining_out = run_git(&wt, &["diff", "--name-only", "--diff-filter=U"])?;
        let remaining: Vec<String> = remaining_out
            .lines()
            .map(normalize_rel_path)
            .filter(|s| !s.is_empty())
            .collect();
        ensure!(
            remaining.is_empty(),
            "仍有未解决的冲突文件：{}",
            remaining.join("、")
        );

        let commit_msg = message.unwrap_or("merge: resolve conflicts");
        run_git_with_author(
            &wt,
            &["commit", "-m", commit_msg],
            "AI Company Integrator",
            None,
        )?;
        let commit = run_git(&wt, &["rev-parse", "HEAD"])?.trim().to_owned();
        self.sync_main_repo_head_if_detached(target);
        Ok(GitRef::new(
            commit,
            Some(target.to_owned()),
            Some(commit_msg.to_owned()),
        ))
    }

    pub fn abort_pending_merge(&self, target_branch: Option<&str>) -> Result<()> {
        let ownership = self.load_ownership()?.unwrap_or_default();
        let target = target_branch.unwrap_or(&ownership.default_branch);
        let wt = self.integration_worktree_dir(target);
        if wt.is_dir() {
            let _ = run_git_raw(&wt, &["merge", "--abort"]);
        }
        Ok(())
    }

    /// Roll back `target_branch` either by creating a history-preserving revert
    /// commit (`RollbackMode::RevertCommit` targeting `commit_ref`) or resetting
    /// the branch pointer directly to `commit_ref` (`RollbackMode::ResetToCommit`).
    pub fn rollback_branch(
        &self,
        target_branch: Option<&str>,
        commit_ref: &str,
        mode: RollbackMode,
    ) -> Result<RollbackReport> {
        let ownership = self.load_ownership()?.unwrap_or_default();
        let target = target_branch.unwrap_or(&ownership.default_branch);
        let previous_commit = self.resolve_rev(target)?;
        let target_sha = self.resolve_rev(commit_ref)?;
        let backup_ref = self.create_backup_ref(target, &previous_commit)?;
        let wt = self.ensure_integration_worktree(target)?;
        let _ = run_git_raw(&wt, &["merge", "--abort"]);

        let resulting_commit = match mode {
            RollbackMode::ResetToCommit => {
                run_git(&wt, &["reset", "--hard", &target_sha])?;
                run_git(&wt, &["rev-parse", "HEAD"])?.trim().to_owned()
            }
            RollbackMode::RevertCommit => {
                // Determine whether `target_sha` is a merge commit (>=2 parents).
                let parents_line = run_git(
                    &self.repo_dir,
                    &["rev-list", "--parents", "-n", "1", &target_sha],
                )?;
                let parent_count = parents_line.split_whitespace().count().saturating_sub(1);
                let mut args = vec!["revert", "--no-edit"];
                if parent_count >= 2 {
                    args.push("-m");
                    args.push("1");
                }
                args.push(&target_sha);
                let res = run_git_raw_with_author(&wt, &args, "AI Company Integrator", None)?;
                if !res.status.success() {
                    let _ = run_git_raw(&wt, &["revert", "--abort"]);
                    bail!(
                        "回滚提交 `{target_sha}` 产生冲突并已中止：{}",
                        String::from_utf8_lossy(&res.stderr).trim()
                    );
                }
                run_git(&wt, &["rev-parse", "HEAD"])?.trim().to_owned()
            }
        };

        self.sync_main_repo_head_if_detached(target);
        Ok(RollbackReport {
            branch: target.to_owned(),
            mode,
            previous_commit,
            backup_ref,
            resulting_commit,
        })
    }

    /// Explicitly mark a commit as published/accepted so testers and authorized
    /// downstream employees can reconstruct or mount it.
    pub fn publish_commit(
        &self,
        ref_name: &str,
        commit_or_rev: &str,
        branch: Option<String>,
        published_by: &str,
        note: Option<String>,
    ) -> Result<PublishedRefRecord> {
        let safe_name = validate_identifier(ref_name, "发布引用名")?;
        let commit = self.resolve_rev(commit_or_rev)?;
        run_git(
            &self.repo_dir,
            &[
                "update-ref",
                &format!("refs/published/{safe_name}"),
                &commit,
            ],
        )?;

        let rec = PublishedRefRecord {
            name: safe_name.clone(),
            commit: commit.clone(),
            branch,
            published_by: published_by.trim().to_owned(),
            published_at_epoch_s: now_epoch_s(),
            note,
        };
        let mut reg = self.load_published_registry()?;
        reg.commits.insert(commit);
        reg.refs.insert(safe_name, rec.clone());
        self.save_published_registry(&reg)?;
        Ok(rec)
    }

    /// Check whether `commit_or_rev` is visible under `auth`. Unpublished
    /// employee draft branches/commits are strictly denied to other employees
    /// and external testers.
    pub fn verify_access(&self, commit_or_rev: &str, auth: &ReconstructionAuth) -> Result<String> {
        let sha = self.resolve_rev(commit_or_rev)?;
        if let ReconstructionAuth::AuthorizedReviewer { expected_commit } = auth {
            if let Ok(expected_sha) = self.resolve_rev(expected_commit) {
                if expected_sha == sha {
                    return Ok(sha);
                }
            }
            bail!("验收快照仅授权访问指定提交 `{expected_commit}`，拒绝访问 `{commit_or_rev}`");
        }
        let pub_reg = self.load_published_registry()?;
        if pub_reg.commits.contains(&sha) {
            return Ok(sha);
        }
        // Also allow commits explicitly reachable as ancestors of any published ref
        // (e.g., an earlier baseline commit on main), while NEVER allowing unmerged
        // draft branches.
        for pub_sha in &pub_reg.commits {
            let is_anc = run_git_raw(
                &self.repo_dir,
                &["merge-base", "--is-ancestor", &sha, pub_sha],
            )
            .is_ok_and(|o| o.status.success());
            if is_anc {
                return Ok(sha);
            }
        }
        if let ReconstructionAuth::OwnerOrPublished { caller_id } = auth {
            let wt_reg = self.load_worktree_registry()?;
            for rec in wt_reg.records.values() {
                if rec.owner_id != *caller_id {
                    continue;
                }
                if rec.latest_commit.as_deref() == Some(sha.as_str()) {
                    return Ok(sha);
                }
                if let Ok(branch_tip) = self.resolve_rev(&rec.branch) {
                    if branch_tip == sha {
                        return Ok(sha);
                    }
                    let is_anc = run_git_raw(
                        &self.repo_dir,
                        &["merge-base", "--is-ancestor", &sha, &branch_tip],
                    )
                    .is_ok_and(|o| o.status.success());
                    if is_anc {
                        return Ok(sha);
                    }
                }
            }
        }
        bail!("未授权访问未发布草稿提交 `{commit_or_rev}`（{sha}）：仅已发布成果或本人草稿可见");
    }

    /// List refs visible to `caller_id` (`None` = external tester / published only).
    /// Unpublished drafts belonging to other owners are never returned.
    pub fn list_visible_refs(&self, caller_id: Option<&str>) -> Result<Vec<GitRef>> {
        let mut out = Vec::new();
        let pub_reg = self.load_published_registry()?;
        for rec in pub_reg.refs.values() {
            out.push(GitRef::new(
                rec.commit.clone(),
                rec.branch
                    .clone()
                    .or_else(|| Some(format!("published/{}", rec.name))),
                rec.note.clone(),
            ));
        }
        if let Some(caller) = caller_id {
            let wt_reg = self.load_worktree_registry()?;
            for rec in wt_reg.records.values() {
                if rec.owner_id == caller {
                    if let Some(commit) = &rec.latest_commit {
                        out.push(GitRef::new(
                            commit.clone(),
                            Some(rec.branch.clone()),
                            Some(format!("draft worktree {}", rec.slot_id)),
                        ));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Cleanly reconstruct an authorized commit into `dest_dir` for a tester or
    /// downstream consumer:
    /// - Verifies authorization first (`PublishedOnly` blocks unaccepted drafts!).
    /// - Exports ONLY the committed files (NO `.git` folder, NO draft branches,
    ///   NO `.godot/` cache).
    /// - Smudges Git LFS objects if LFS is configured, and hydrates any
    ///   `.ai-asset.json` pointers from `ArtifactStore` with SHA-256 verification.
    pub fn reconstruct_commit(
        &self,
        commit_or_rev: &str,
        dest_dir: &Path,
        auth: &ReconstructionAuth,
    ) -> Result<ReconstructReport> {
        let sha = self.verify_access(commit_or_rev, auth)?;
        fs::create_dir_all(dest_dir)
            .with_context(|| format!("创建重建目标目录失败：{}", dest_dir.display()))?;
        let dest_dir = win_acl::normalize_dir_path(dest_dir)?;

        // Check out the single commit into a temporary detached worktree so Git
        // filters (including Git LFS smudge) run cleanly, then copy all tracked
        // files (excluding `.git` and `.godot`) into `dest_dir`.
        let temp_wt = self
            .admin_dir()
            .join("reconstruct_tmp")
            .join(format!("rc_{}", uuid::Uuid::new_v4().simple()));
        if let Some(parent) = temp_wt.parent() {
            fs::create_dir_all(parent)?;
        }
        struct TempWorktreeGuard {
            repo_dir: PathBuf,
            temp_wt: PathBuf,
        }
        impl Drop for TempWorktreeGuard {
            fn drop(&mut self) {
                let s = self.temp_wt.to_string_lossy().into_owned();
                let _ = run_git_raw(&self.repo_dir, &["worktree", "remove", "--force", &s]);
                let _ = fs::remove_dir_all(&self.temp_wt);
                let _ = run_git_raw(&self.repo_dir, &["worktree", "prune"]);
            }
        }
        let _guard = TempWorktreeGuard {
            repo_dir: self.repo_dir.clone(),
            temp_wt: temp_wt.clone(),
        };

        let temp_wt_str = temp_wt.to_string_lossy().into_owned();
        run_git(
            &self.repo_dir,
            &["worktree", "add", "--detach", &temp_wt_str, &sha],
        )?;

        let lfs_smudged = temp_wt.join(".gitattributes").is_file()
            && fs::read_to_string(temp_wt.join(".gitattributes"))
                .map(|s| s.contains("filter=lfs"))
                .unwrap_or(false)
            && Self::is_git_lfs_available();

        let mut file_count = 0u64;
        let mut hydrated_assets = Vec::new();
        let artifact_store = match &self.artifacts_dir {
            Some(dir) => Some(ArtifactStore::new(dir.clone())?),
            None => None,
        };

        let mut stack = vec![temp_wt.clone()];
        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir)?;
            for entry in entries.flatten() {
                let src = entry.path();
                let ft = entry.file_type()?;
                if ft.is_symlink() {
                    continue;
                }
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str == ".git" || name_str == ".godot" {
                    continue;
                }
                let rel = normalize_rel_path(
                    &src.strip_prefix(&temp_wt).unwrap_or(&src).to_string_lossy(),
                );
                if ft.is_dir() {
                    stack.push(src);
                    continue;
                }
                if ft.is_file() {
                    if rel.ends_with(ASSET_POINTER_SUFFIX) {
                        if let Ok(pointer) =
                            serde_json::from_slice::<AssetPointerFile>(&fs::read(&src)?)
                        {
                            if pointer.kind == "ai_company_artifact_pointer" {
                                let store = artifact_store.as_ref().ok_or_else(|| {
                                    anyhow!(
                                        "重建资产指针 `{}` 需要配置制品存储（artifacts_dir）",
                                        pointer.target_path
                                    )
                                })?;
                                let target_dst = safe_join(&dest_dir, &pointer.target_path)?;
                                store
                                    .materialize_artifact_to_path(&pointer.artifact, &target_dst)?;
                                hydrated_assets.push(pointer.target_path);
                                file_count += 1;
                                continue;
                            }
                        }
                    }
                    let dst = safe_join(&dest_dir, &rel)?;
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(&src, &dst).with_context(|| format!("复制重建文件失败：{rel}"))?;
                    file_count += 1;
                }
            }
        }

        Ok(ReconstructReport {
            commit: sha,
            dest_dir,
            file_count,
            hydrated_assets,
            lfs_smudged,
        })
    }

    /// Return a compact `git diff --stat` and file list for a commit (useful
    /// for review snapshots and P0-6 integration verification).
    pub fn commit_diff_summary(&self, commit_or_rev: &str) -> Result<String> {
        let sha = self.resolve_rev(commit_or_rev)?;
        run_git(&self.repo_dir, &["show", "--stat", "--oneline", &sha])
    }

    /// Return a bounded text-only unified diff patch for `commit_or_rev`
    /// (binary files are summarized without dumping raw binary bytes).
    pub fn commit_diff_patch(&self, commit_or_rev: &str, max_bytes: usize) -> Result<String> {
        let sha = self.resolve_rev(commit_or_rev)?;
        let raw = run_git(
            &self.repo_dir,
            &[
                "show",
                "--no-color",
                "--stat",
                "--patch",
                "--diff-filter=ACDMRT",
                &sha,
            ],
        )?;
        Ok(truncate_utf8(&raw, max_bytes))
    }

    /// Return `git diff --stat` between two revisions (e.g. baseline..integrated).
    pub fn diff_stat_between(&self, base_rev: &str, head_rev: &str) -> Result<String> {
        let base = self.resolve_rev(base_rev)?;
        let head = self.resolve_rev(head_rev)?;
        run_git(
            &self.repo_dir,
            &["diff", "--no-color", "--stat", &format!("{base}..{head}")],
        )
    }

    /// Merge `source_ref` (branch name or commit SHA) directly into an existing
    /// controlled worktree (`slot_id`, e.g. an integration worktree checked out
    /// on `integrate/<slot>`). Records a backup ref before merging and supports
    /// conflict detection/reporting without corrupting `main`.
    pub fn merge_into_worktree(
        &self,
        slot_id: &str,
        source_ref: &str,
        strategy: ConflictStrategy,
        message: Option<&str>,
    ) -> Result<MergeReport> {
        let slot = validate_identifier(slot_id, "工作副本标识")?;
        let mut reg = self.load_worktree_registry()?;
        let record = reg
            .records
            .get(&slot)
            .cloned()
            .ok_or_else(|| anyhow!("未找到集成工作副本记录：{slot}"))?;
        ensure!(
            record.worktree_dir.is_dir(),
            "集成工作副本目录不存在：{}",
            record.worktree_dir.display()
        );

        let wt = &record.worktree_dir;
        let previous_commit = run_git(wt, &["rev-parse", "HEAD"])?.trim().to_owned();
        let source_commit = self.resolve_rev(source_ref)?;
        let changed_files = self.branch_changed_files(&previous_commit, &source_commit)?;
        let backup_ref = self.create_backup_ref(&record.branch, &previous_commit)?;

        let is_ancestor = run_git_raw(
            &self.repo_dir,
            &[
                "merge-base",
                "--is-ancestor",
                &source_commit,
                &previous_commit,
            ],
        )?
        .status
        .success();
        if is_ancestor {
            return Ok(MergeReport {
                status: MergeStatus::AlreadyUpToDate,
                source_branch: source_ref.to_owned(),
                target_branch: record.branch,
                previous_commit: previous_commit.clone(),
                backup_ref,
                merged_commit: Some(previous_commit),
                conflicting_files: Vec::new(),
                changed_files: Vec::new(),
                integration_worktree: Some(wt.clone()),
            });
        }

        let _ = run_git_raw(wt, &["merge", "--abort"]);
        let msg = message
            .map(str::to_owned)
            .unwrap_or_else(|| format!("merge: integrate `{source_ref}` into `{}`", record.branch));
        let mut args = vec!["merge", "--no-ff", "-m", &msg];
        match strategy {
            ConflictStrategy::Ours => {
                args.push("-X");
                args.push("ours");
            }
            ConflictStrategy::Theirs => {
                args.push("-X");
                args.push("theirs");
            }
            ConflictStrategy::AbortAndReport | ConflictStrategy::KeepForResolution => {}
        }
        args.push(&source_commit);

        let merge_out = run_git_raw_with_author(wt, &args, "AI Company Integrator", None)?;
        if merge_out.status.success() {
            let merged_commit = run_git(wt, &["rev-parse", "HEAD"])?.trim().to_owned();
            if let Some(entry) = reg.records.get_mut(&slot) {
                entry.latest_commit = Some(merged_commit.clone());
            }
            self.save_worktree_registry(&reg)?;
            return Ok(MergeReport {
                status: MergeStatus::Merged,
                source_branch: source_ref.to_owned(),
                target_branch: record.branch,
                previous_commit,
                backup_ref,
                merged_commit: Some(merged_commit),
                conflicting_files: Vec::new(),
                changed_files,
                integration_worktree: Some(wt.clone()),
            });
        }

        let conflict_out = run_git_raw(wt, &["diff", "--name-only", "--diff-filter=U"])?;
        let conflicts: Vec<String> = String::from_utf8_lossy(&conflict_out.stdout)
            .lines()
            .map(normalize_rel_path)
            .filter(|s| !s.is_empty())
            .collect();
        if conflicts.is_empty() {
            let stderr = String::from_utf8_lossy(&merge_out.stderr);
            let stdout = String::from_utf8_lossy(&merge_out.stdout);
            let _ = run_git_raw(wt, &["merge", "--abort"]);
            bail!(
                "集成工作副本合并失败（非冲突错误）：{} {}",
                stdout.trim(),
                stderr.trim()
            );
        }

        match strategy {
            ConflictStrategy::KeepForResolution => Ok(MergeReport {
                status: MergeStatus::ConflictedPendingResolution,
                source_branch: source_ref.to_owned(),
                target_branch: record.branch,
                previous_commit,
                backup_ref,
                merged_commit: None,
                conflicting_files: conflicts,
                changed_files,
                integration_worktree: Some(wt.clone()),
            }),
            _ => {
                let _ = run_git_raw(wt, &["merge", "--abort"]);
                Ok(MergeReport {
                    status: MergeStatus::ConflictedAborted,
                    source_branch: source_ref.to_owned(),
                    target_branch: record.branch,
                    previous_commit,
                    backup_ref,
                    merged_commit: None,
                    conflicting_files: conflicts,
                    changed_files,
                    integration_worktree: Some(wt.clone()),
                })
            }
        }
    }

    pub fn branch_changed_files(&self, base_sha: &str, head_sha: &str) -> Result<Vec<String>> {
        let out = run_git(
            &self.repo_dir,
            &["diff", "--name-only", &format!("{base_sha}...{head_sha}")],
        )?;
        Ok(out
            .lines()
            .map(normalize_rel_path)
            .filter(|s| !s.is_empty())
            .collect())
    }

    fn create_backup_ref(&self, target_branch: &str, commit: &str) -> Result<String> {
        let slug: String = target_branch
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let backup = format!("refs/ai-company/backups/{slug}/{stamp}");
        run_git(&self.repo_dir, &["update-ref", &backup, commit])?;
        Ok(backup)
    }

    fn load_worktree_registry(&self) -> Result<WorktreeRegistry> {
        let path = self.worktree_registry_path();
        if !path.is_file() {
            return Ok(WorktreeRegistry::default());
        }
        Ok(serde_json::from_slice(&fs::read(&path)?)?)
    }

    fn save_worktree_registry(&self, reg: &WorktreeRegistry) -> Result<()> {
        fs::create_dir_all(self.admin_dir())?;
        write_json_atomic(&self.worktree_registry_path(), reg)
    }

    fn load_published_registry(&self) -> Result<PublishedRegistry> {
        let path = self.published_registry_path();
        if !path.is_file() {
            return Ok(PublishedRegistry::default());
        }
        Ok(serde_json::from_slice(&fs::read(&path)?)?)
    }

    fn save_published_registry(&self, reg: &PublishedRegistry) -> Result<()> {
        fs::create_dir_all(self.admin_dir())?;
        write_json_atomic(&self.published_registry_path(), reg)
    }
}

pub fn godot_gitignore_content() -> String {
    concat!(
        "# Godot 4 engine caches (NEVER commit .godot/)\n",
        ".godot/\n",
        ".mono/\n",
        "data_*/\n",
        "*.translation\n\n",
        "# Keep *.import and *.uid sidecars tracked so uid:// links stay consistent across branches!\n",
        "!*.import\n",
        "!*.uid\n\n",
        "# AI Company runtime scratch & mounted reference directories\n",
        "_shared/\n",
        "_inputs/\n",
        "_tmp/\n",
        ".DS_Store\n",
        "Thumbs.db\n"
    )
    .to_owned()
}

pub fn godot_gitattributes_content(policy: &LargeAssetPolicy, enable_lfs: bool) -> String {
    let mut out = String::from(concat!(
        "# Consistent line endings for Godot text scenes, resources, and scripts\n",
        "* text=auto eol=lf\n",
        "*.gd text eol=lf\n",
        "*.tscn text eol=lf\n",
        "*.tres text eol=lf\n",
        "*.godot text eol=lf\n",
        "*.import text eol=lf\n",
        "*.uid text eol=lf\n",
        "*.json text eol=lf\n"
    ));
    if enable_lfs && !policy.lfs_patterns.is_empty() {
        out.push_str("\n# Binary / large assets managed by Git LFS\n");
        for pat in &policy.lfs_patterns {
            out.push_str(&format!("{pat} filter=lfs diff=lfs merge=lfs -text\n"));
        }
    }
    out
}

pub fn validate_branch_name(branch: &str) -> Result<()> {
    ensure!(
        !branch.is_empty()
            && branch.len() <= 200
            && !branch.starts_with('/')
            && !branch.ends_with('/')
            && !branch.starts_with('-')
            && !branch.ends_with(".lock")
            && !branch.contains("..")
            && !branch.contains("//")
            && !branch.contains("@{")
            && !branch.contains(['\\', '\0', '~', '^', ':', '?', '*', '['])
            && !branch.chars().any(|c| c.is_whitespace() || c.is_control()),
        "无效的 Git 分支名：{branch}"
    );
    Ok(())
}

fn contains_conflict_markers(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("<<<<<<<") || line == "=======" || line.starts_with(">>>>>>>"))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [truncated {} bytes]",
        &text[..end],
        text.len().saturating_sub(end)
    )
}

fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_owned()
}

fn normalize_prefix(raw: &str) -> String {
    normalize_rel_path(raw)
}

fn matches_any_glob(rel_path: &str, patterns: &[String]) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    patterns.iter().any(|pat| {
        let p = pat.trim().to_ascii_lowercase();
        if let Some(ext) = p.strip_prefix("*.") {
            lower.ends_with(&format!(".{ext}"))
        } else {
            lower == p
        }
    })
}

fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    let norm = normalize_rel_path(rel);
    ensure!(!norm.is_empty(), "相对路径不能为空");
    let mut out = root.to_path_buf();
    for comp in Path::new(&norm).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            _ => bail!("非法相对路径：{rel}"),
        }
    }
    Ok(out)
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn write_json_atomic<T: Serialize>(target: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let tmp = target.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, &bytes).with_context(|| format!("写入临时文件失败：{}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, target) {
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

fn configure_git_cmd(cmd: &mut Command) {
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GCM_INTERACTIVE", "never");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

fn run_git_raw(cwd: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args([
            "-c",
            "core.quotepath=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "gc.auto=0",
        ])
        .args(args);
    configure_git_cmd(&mut cmd);
    cmd.output()
        .with_context(|| format!("执行 git {:?} 失败（cwd={}）", args, cwd.display()))
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = run_git_raw(cwd, args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "git {:?} 失败（exit={:?}）：{} {}",
            args,
            out.status.code(),
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_git_raw_with_author(
    cwd: &Path,
    args: &[&str],
    author_name: &str,
    author_email: Option<&str>,
) -> Result<Output> {
    let email = author_email.unwrap_or("employee@ai-company.local");
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args([
            "-c",
            "core.quotepath=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "gc.auto=0",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", author_name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", author_name)
        .env("GIT_COMMITTER_EMAIL", email);
    configure_git_cmd(&mut cmd);
    cmd.output()
        .with_context(|| format!("执行 git {:?} 失败（cwd={}）", args, cwd.display()))
}

fn run_git_with_author(
    cwd: &Path,
    args: &[&str],
    author_name: &str,
    author_email: Option<&str>,
) -> Result<String> {
    let out = run_git_raw_with_author(cwd, args, author_name, author_email)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "git {:?} 失败（exit={:?}）：{} {}",
            args,
            out.status.code(),
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_git_commit(
    cwd: &Path,
    message: &str,
    author_name: &str,
    author_email: Option<&str>,
) -> Result<String> {
    run_git_with_author(cwd, &["commit", "-m", message], author_name, author_email)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_store::{ProjectQuota, ProjectStore};
    use std::env;

    fn temp_project(name: &str) -> (PathBuf, ProjectLayout, ProjectGitRepo) {
        let root = env::temp_dir().join(format!(
            "ai-company-gitrepo-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = ProjectStore::new(root.clone(), ProjectQuota::default()).unwrap();
        let (layout, _, _) = store
            .init_or_open("game_collab", Some("Collab Game"), Some("4.8"))
            .unwrap();
        let repo = ProjectGitRepo::from_layout(&layout).unwrap();
        (root, layout, repo)
    }

    #[test]
    fn skeleton_first_parallel_modules_ownership_and_draft_isolation() {
        let (root, _layout, repo) = temp_project("parallel");

        // Before baseline skeleton exists, parallel worktree creation MUST fail.
        let err = repo.create_worktree(&WorktreeCreateOptions {
            slot_id: "emp_a".into(),
            branch: "feat/player".into(),
            owner_id: "emp_a".into(),
            base_ref: None,
            allowed_prefixes: vec!["scripts/player".into()],
            allow_protected_paths: false,
        });
        assert!(err.is_err(), "must enforce baseline skeleton first");

        // Initialize baseline skeleton on main.
        let mut module_owners = BTreeMap::new();
        module_owners.insert(
            "emp_a".into(),
            vec!["scripts/player".into(), "scenes/player".into()],
        );
        module_owners.insert(
            "emp_b".into(),
            vec!["scripts/hud".into(), "scenes/hud".into()],
        );
        let skeleton = GodotSkeletonSpec {
            project_name: "Collab RPG".into(),
            godot_version_lock: "4.8".into(),
            skeleton_owner: "tech_lead".into(),
            large_asset_policy: LargeAssetPolicy {
                mode: LargeAssetMode::Direct,
                ..LargeAssetPolicy::default()
            },
            module_owners,
            ..GodotSkeletonSpec::default()
        };
        let baseline = repo.init_godot_skeleton(&skeleton).unwrap();
        assert_eq!(baseline.branch.as_deref(), Some("main"));

        // Spawn two parallel employee worktrees.
        let wt_a = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "emp_a_player".into(),
                branch: "feat/player".into(),
                owner_id: "emp_a".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts/player".into(), "scenes/player".into()],
                allow_protected_paths: false,
            })
            .unwrap();
        let wt_b = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "emp_b_hud".into(),
                branch: "feat/hud".into(),
                owner_id: "emp_b".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts/hud".into(), "scenes/hud".into()],
                allow_protected_paths: false,
            })
            .unwrap();

        // Ownership guard: emp_a cannot mutate protected `project.godot`.
        fs::write(
            wt_a.worktree_dir.join("project.godot"),
            "config_version=5\n; hacked\n",
        )
        .unwrap();
        let bad_commit = repo.commit_worktree(
            "emp_a_player",
            &CommitWorktreeOptions {
                message: "try edit project.godot".into(),
                ..CommitWorktreeOptions::default()
            },
        );
        assert!(
            bad_commit.is_err(),
            "protected project.godot edit must fail"
        );
        // Restore project.godot in emp_a's worktree.
        run_git(&wt_a.worktree_dir, &["checkout", "--", "project.godot"]).unwrap();

        // Both employees develop their own modules in parallel, plus `.godot/` cache
        // files that MUST never be tracked in Git.
        fs::create_dir_all(wt_a.worktree_dir.join("scripts/player")).unwrap();
        fs::create_dir_all(wt_a.worktree_dir.join(".godot")).unwrap();
        fs::write(
            wt_a.worktree_dir.join(".godot/uid_cache.bin"),
            b"local-cache-never-track",
        )
        .unwrap();
        fs::write(
            wt_a.worktree_dir.join("scripts/player/hero.gd"),
            "extends Node\nfunc hp() -> int:\n\treturn 100\n",
        )
        .unwrap();
        let commit_a = repo
            .commit_worktree(
                "emp_a_player",
                &CommitWorktreeOptions {
                    message: "feat(player): add hero controller".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();
        assert!(commit_a.created_commit);
        assert!(!commit_a
            .changed_files
            .iter()
            .any(|p| p.starts_with(".godot")));

        fs::create_dir_all(wt_b.worktree_dir.join("scripts/hud")).unwrap();
        fs::write(
            wt_b.worktree_dir.join("scripts/hud/panel.gd"),
            "extends Node\nfunc title() -> String:\n\treturn \"HUD\"\n",
        )
        .unwrap();
        let commit_b = repo
            .commit_worktree(
                "emp_b_hud",
                &CommitWorktreeOptions {
                    message: "feat(hud): add hud panel".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();
        assert!(commit_b.created_commit);

        // Unauthorized draft isolation: tester and emp_b CANNOT reconstruct emp_a's draft!
        let tester_unauth = root.join("tester_unauth");
        assert!(repo
            .reconstruct_commit(
                &commit_a.git_ref.commit,
                &tester_unauth,
                &ReconstructionAuth::PublishedOnly
            )
            .is_err());
        assert!(repo
            .reconstruct_commit(
                &commit_a.git_ref.commit,
                &tester_unauth,
                &ReconstructionAuth::OwnerOrPublished {
                    caller_id: "emp_b".into()
                }
            )
            .is_err());
        // emp_b's visible refs list must not leak emp_a's draft branch.
        let emp_b_refs = repo.list_visible_refs(Some("emp_b")).unwrap();
        assert!(!emp_b_refs
            .iter()
            .any(|r| r.branch.as_deref() == Some("feat/player")));

        // Pre-merge conflict check is clean for both modules.
        let chk_a = repo.check_merge_conflicts("feat/player", None).unwrap();
        assert!(!chk_a.has_conflicts);
        assert!(chk_a.ownership_violations.is_empty());

        // Merge both branches sequentially into main and publish release.
        let m1 = repo
            .merge_branch(&MergeOptions::into_main("feat/player"))
            .unwrap();
        assert_eq!(m1.status, MergeStatus::Merged);

        let mut opt_b = MergeOptions::into_main("feat/hud");
        opt_b.publish_as = Some("rc1".into());
        opt_b.published_by = Some("tech_lead".into());
        let m2 = repo.merge_branch(&opt_b).unwrap();
        assert_eq!(m2.status, MergeStatus::Merged);
        let merged_sha = m2.merged_commit.clone().unwrap();

        // Tester reconstructs the published commit cleanly (no .git, no .godot).
        let tester_dir = root.join("tester_clean");
        let rec = repo
            .reconstruct_commit(&merged_sha, &tester_dir, &ReconstructionAuth::PublishedOnly)
            .unwrap();
        assert!(tester_dir.join("project.godot").is_file());
        assert!(tester_dir.join("scripts/player/hero.gd").is_file());
        assert!(tester_dir.join("scripts/hud/panel.gd").is_file());
        assert!(!tester_dir.join(".git").exists());
        assert!(!tester_dir.join(".godot").exists());
        assert!(rec.file_count >= 6);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn conflict_detection_resolution_and_rollback_modes() {
        let (root, _layout, repo) = temp_project("conflict");
        let skeleton = GodotSkeletonSpec {
            large_asset_policy: LargeAssetPolicy {
                mode: LargeAssetMode::Direct,
                ..LargeAssetPolicy::default()
            },
            ..GodotSkeletonSpec::default()
        };
        let baseline = repo.init_godot_skeleton(&skeleton).unwrap();

        let wt1 = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "dev1".into(),
                branch: "feat/balance_a".into(),
                owner_id: "dev1".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts".into()],
                allow_protected_paths: false,
            })
            .unwrap();
        let wt2 = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "dev2".into(),
                branch: "feat/balance_b".into(),
                owner_id: "dev2".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts".into()],
                allow_protected_paths: false,
            })
            .unwrap();

        // Both branches modify `scripts/main.gd` on the same lines.
        fs::write(
            wt1.worktree_dir.join("scripts/main.gd"),
            "extends Node\nconst SPEED := 200\nfunc _ready() -> void:\n\tpass\n",
        )
        .unwrap();
        repo.commit_worktree(
            "dev1",
            &CommitWorktreeOptions {
                message: "set speed 200".into(),
                ..CommitWorktreeOptions::default()
            },
        )
        .unwrap();

        fs::write(
            wt2.worktree_dir.join("scripts/main.gd"),
            "extends Node\nconst SPEED := 350\nfunc _ready() -> void:\n\tpass\n",
        )
        .unwrap();
        repo.commit_worktree(
            "dev2",
            &CommitWorktreeOptions {
                message: "set speed 350".into(),
                ..CommitWorktreeOptions::default()
            },
        )
        .unwrap();

        // Merge dev1 cleanly.
        let m1 = repo
            .merge_branch(&MergeOptions::into_main("feat/balance_a"))
            .unwrap();
        assert_eq!(m1.status, MergeStatus::Merged);
        let after_m1 = m1.merged_commit.unwrap();

        // Non-destructive conflict check detects `scripts/main.gd`.
        let chk = repo.check_merge_conflicts("feat/balance_b", None).unwrap();
        assert!(chk.has_conflicts);
        assert_eq!(chk.conflicting_files, vec!["scripts/main.gd"]);

        // Merge with AbortAndReport reports conflict and leaves main untouched.
        let m2_abort = repo
            .merge_branch(&MergeOptions::into_main("feat/balance_b"))
            .unwrap();
        assert_eq!(m2_abort.status, MergeStatus::ConflictedAborted);
        assert_eq!(m2_abort.conflicting_files, vec!["scripts/main.gd"]);
        assert_eq!(repo.resolve_rev("main").unwrap(), after_m1);

        // Merge with KeepForResolution, reject unresolved markers, then resolve cleanly.
        let mut keep_opts = MergeOptions::into_main("feat/balance_b");
        keep_opts.strategy = ConflictStrategy::KeepForResolution;
        let m2_keep = repo.merge_branch(&keep_opts).unwrap();
        assert_eq!(m2_keep.status, MergeStatus::ConflictedPendingResolution);

        let mut bad_res = BTreeMap::new();
        bad_res.insert(
            "scripts/main.gd".into(),
            ConflictResolution::Content(
                b"<<<<<<< HEAD\nconst SPEED := 200\n=======\n>>>>>>>".to_vec(),
            ),
        );
        assert!(repo
            .resolve_conflicts_and_commit(None, &bad_res, Some("bad"))
            .is_err());

        let mut good_res = BTreeMap::new();
        good_res.insert(
            "scripts/main.gd".into(),
            ConflictResolution::Content(
                b"extends Node\nconst SPEED := 275\nfunc _ready() -> void:\n\tpass\n".to_vec(),
            ),
        );
        let resolved = repo
            .resolve_conflicts_and_commit(None, &good_res, Some("merge: blend speed to 275"))
            .unwrap();
        assert_ne!(resolved.commit, after_m1);

        // Rollback mode 1: RevertCommit (history-preserving revert back to SPEED := 200).
        let rev = repo
            .rollback_branch(None, &resolved.commit, RollbackMode::RevertCommit)
            .unwrap();
        let pub_rev = repo
            .publish_commit(
                "after_revert",
                &rev.resulting_commit,
                Some("main".into()),
                "lead",
                None,
            )
            .unwrap();
        let check_dir = root.join("check_revert");
        repo.reconstruct_commit(
            &pub_rev.commit,
            &check_dir,
            &ReconstructionAuth::PublishedOnly,
        )
        .unwrap();
        let reverted_src = fs::read_to_string(check_dir.join("scripts/main.gd")).unwrap();
        assert!(reverted_src.contains("SPEED := 200"));

        // Rollback mode 2: ResetToCommit back to baseline.
        let rst = repo
            .rollback_branch(None, &baseline.commit, RollbackMode::ResetToCommit)
            .unwrap();
        assert_eq!(rst.resulting_commit, baseline.commit);
        assert_eq!(repo.resolve_rev("main").unwrap(), baseline.commit);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn large_asset_artifact_pointer_offload_and_hydration_roundtrip() {
        let (root, _layout, repo) = temp_project("large_asset");
        let skeleton = GodotSkeletonSpec {
            large_asset_policy: LargeAssetPolicy {
                mode: LargeAssetMode::ArtifactPointers,
                threshold_bytes: 1024, // Low threshold for fast test
                lfs_patterns: Vec::new(),
            },
            ..GodotSkeletonSpec::default()
        };
        repo.init_godot_skeleton(&skeleton).unwrap();

        let wt = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "art_emp".into(),
                branch: "feat/big_tex".into(),
                owner_id: "art_emp".into(),
                base_ref: None,
                allowed_prefixes: vec!["assets".into()],
                allow_protected_paths: false,
            })
            .unwrap();

        fs::create_dir_all(wt.worktree_dir.join("assets/textures")).unwrap();
        let mut big_png = b"\x89PNG\r\n\x1a\n".to_vec();
        big_png.resize(8192, 0x5A);
        fs::write(wt.worktree_dir.join("assets/textures/boss.png"), &big_png).unwrap();

        let committed = repo
            .commit_worktree(
                "art_emp",
                &CommitWorktreeOptions {
                    message: "feat(art): add boss texture".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();
        assert_eq!(committed.offloaded_assets, vec!["assets/textures/boss.png"]);
        assert!(committed
            .changed_files
            .contains(&"assets/textures/boss.png.ai-asset.json".to_owned()));

        let mut mopts = MergeOptions::into_main("feat/big_tex");
        mopts.publish_as = Some("art_v1".into());
        let merged = repo.merge_branch(&mopts).unwrap();
        assert_eq!(merged.status, MergeStatus::Merged);

        let dest = root.join("hydrated_test");
        let rec = repo
            .reconstruct_commit(
                merged.merged_commit.as_deref().unwrap(),
                &dest,
                &ReconstructionAuth::PublishedOnly,
            )
            .unwrap();
        assert_eq!(rec.hydrated_assets, vec!["assets/textures/boss.png"]);
        assert_eq!(
            fs::read(dest.join("assets/textures/boss.png")).unwrap(),
            big_png
        );
        assert!(!dest.join("assets/textures/boss.png.ai-asset.json").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_lfs_tracks_large_binary_and_reconstructs_exact_bytes_when_installed() {
        if !ProjectGitRepo::is_git_lfs_available() {
            return;
        }
        let (root, _layout, repo) = temp_project("lfs");
        let skeleton = GodotSkeletonSpec {
            large_asset_policy: LargeAssetPolicy {
                mode: LargeAssetMode::GitLfsRequired,
                threshold_bytes: 1024,
                ..LargeAssetPolicy::default()
            },
            ..GodotSkeletonSpec::default()
        };
        repo.init_godot_skeleton(&skeleton).unwrap();
        let st = repo.status().unwrap();
        assert!(st.git_lfs_configured);

        let wt = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "lfs_art".into(),
                branch: "feat/lfs-tex".into(),
                owner_id: "lfs_art".into(),
                base_ref: None,
                allowed_prefixes: vec!["assets".into()],
                allow_protected_paths: false,
            })
            .unwrap();
        fs::create_dir_all(wt.worktree_dir.join("assets")).unwrap();
        let mut payload = b"\x89PNG\r\n\x1a\n".to_vec();
        payload.resize(4096, 0xAB);
        fs::write(wt.worktree_dir.join("assets/lfs_hero.png"), &payload).unwrap();

        let committed = repo
            .commit_worktree(
                "lfs_art",
                &CommitWorktreeOptions {
                    message: "feat(art): add LFS-tracked texture".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();
        assert!(committed.offloaded_assets.is_empty());

        // Verify Git stored an LFS pointer inside the object database, not raw blob.
        let raw_blob = run_git(
            repo.repo_dir(),
            &[
                "show",
                &format!("{}:assets/lfs_hero.png", committed.git_ref.commit),
            ],
        )
        .unwrap();
        assert!(
            raw_blob.contains("git-lfs.github.com/spec/v1"),
            "expected LFS pointer in git object db, got: {raw_blob}"
        );

        let mut mopts = MergeOptions::into_main("feat/lfs-tex");
        mopts.publish_as = Some("lfs_v1".into());
        let merged = repo.merge_branch(&mopts).unwrap();
        assert_eq!(merged.status, MergeStatus::Merged);

        let dest = root.join("lfs_reconstruct");
        let rec = repo
            .reconstruct_commit(
                merged.merged_commit.as_deref().unwrap(),
                &dest,
                &ReconstructionAuth::PublishedOnly,
            )
            .unwrap();
        assert!(rec.lfs_smudged);
        assert_eq!(fs::read(dest.join("assets/lfs_hero.png")).unwrap(), payload);

        let _ = fs::remove_dir_all(&root);
    }
}
