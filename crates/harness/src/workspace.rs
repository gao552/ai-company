//! Workspace preparation and delivery shared by local employee runtimes.
use crate::{
    artifact_store::{ArtifactStore, CaptureOptions},
    git_repo::{CommitWorktreeOptions, ProjectGitRepo, ReconstructionAuth, WorktreeCreateOptions},
    runtime::{InputMount, RuntimeRequest, RuntimeSession},
    Files,
};
use anyhow::{anyhow, Context, Result};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Component, Path, PathBuf},
};

const MAX_COLLECTED_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_COLLECTED_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_COLLECTED_FILES: usize = 128;

pub(crate) struct WorkspaceStore {
    pub workspace_root: PathBuf,
    pub temp_root: Option<PathBuf>,
    pub artifacts_root: Option<PathBuf>,
}

impl WorkspaceStore {
    pub fn artifact_store(&self) -> Result<ArtifactStore> {
        if let Some(root) = &self.artifacts_root {
            ArtifactStore::new(root.clone())
        } else {
            ArtifactStore::for_workspace_root(&self.workspace_root)
        }
    }

    pub fn git_repo(&self, session: Option<&RuntimeSession>) -> Option<ProjectGitRepo> {
        let artifacts = self
            .artifacts_root
            .clone()
            .or_else(|| self.artifact_store().ok().map(|s| s.root().to_path_buf()));
        if let Some(root) = session.and_then(|s| s.git_repo_root.as_deref()) {
            let p = PathBuf::from(root);
            if p.join(".git").exists() {
                if let Ok(repo) = ProjectGitRepo::new(
                    p,
                    self.workspace_root.clone(),
                    self.temp_root.clone(),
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
                        self.workspace_root.clone(),
                        self.temp_root.clone(),
                        artifacts.clone(),
                    ) {
                        if repo.head_commit().ok().flatten().is_some() {
                            return Some(repo);
                        }
                    }
                }
            }
        }
        ProjectGitRepo::discover_initialized_for_worktrees(&self.workspace_root)
    }

    pub fn prepare_git(
        &self,
        session: &mut RuntimeSession,
        req: &RuntimeRequest<'_>,
    ) -> Result<bool> {
        // If an initialized Git project repository with a baseline commit is
        // present and this job does not yet have a worktree, allocate an
        // isolated per-job branch & `git worktree` instead of a bare directory.
        // A team-owned workspace can contain a Git repository without opting
        // into managed branches, checkpoints or administrative merges.
        let team_owned =
            env::var_os("AI_COMPANY_TEAM_WORKSPACE").is_some_and(|dir| !dir.is_empty());
        if !team_owned && req.workspace_dir.is_none() && session.workspace_dir.is_none() {
            if let Some(repo) = self.git_repo(Some(session)) {
                if repo.require_baseline(None).is_ok() {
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
        Ok(team_owned)
    }

    pub fn materialize(
        &self,
        session: &mut RuntimeSession,
        req: &RuntimeRequest<'_>,
        ws_dir: &Path,
    ) -> Result<(Vec<String>, Vec<String>)> {
        session.workspace_dir = Some(ws_dir.to_string_lossy().into_owned());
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
                        .materialize_manifest(manifest_id, ws_dir)
                        .with_context(|| {
                            format!("还原工作区目录快照失败（manifest={manifest_id}）")
                        })?;
                    restored_from_manifest = true;
                }
            }
            if !restored_from_manifest && !session.files.is_empty() {
                for (rel, content) in &session.files {
                    if let Some(target) = safe_join(ws_dir, rel) {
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
            fs::remove_dir_all(&inputs_dir).context("clear previous authorized inputs")?;
        }
        let mut mounted_inputs = Vec::new();
        if !req.input_mounts.is_empty() {
            let store = self.artifact_store()?;
            fs::create_dir_all(&inputs_dir).context("create _inputs directory")?;
            for (idx, mount) in req.input_mounts.iter().enumerate() {
                match mount {
                    InputMount::ProjectFile { name, bytes } => {
                        let filename = format!("file_{}", sanitize_shared_name(name, idx));
                        let slot = format!("reference_{idx}");
                        let folder = inputs_dir.join(&slot);
                        fs::create_dir(&folder).context("create project reference folder")?;
                        fs::write(folder.join(&filename), bytes)
                            .context("write authorized project reference")?;
                        mounted_inputs
                            .push(format!("_inputs/{slot}/{filename} ({} bytes)", bytes.len()));
                    }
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

        Ok((shared_names, mounted_inputs))
    }

    pub fn capture(
        &self,
        session: &mut RuntimeSession,
        ws_dir: &Path,
        team_owned: bool,
        job_id: &str,
    ) -> Result<()> {
        // Capture the complete directory snapshot (all files, including binaries,
        // >128 files, >4 MiB single file, >16 MiB total) into the content-addressed
        // artifact store so NO project file is ever silently dropped.
        let store = self.artifact_store()?;
        let manifest = store
            .capture_directory(ws_dir, &CaptureOptions::default())
            .context("捕获工作区完整目录快照失败")?;
        session.artifact_store_root = Some(store.root().to_string_lossy().into_owned());
        session.latest_manifest_id = Some(manifest.manifest_id.clone());
        session.latest_manifest = Some(manifest.to_ref());
        // If this job runs in a managed Git worktree, checkpoint its changes
        // onto the job's private draft branch under the repository policy.
        if let Some(slot_id) = session.git_slot_id.as_deref().filter(|_| !team_owned) {
            if let Some(repo) = self.git_repo(Some(session)) {
                let commit_res = repo
                    .commit_worktree(
                        slot_id,
                        &CommitWorktreeOptions {
                            message: format!("chore(job): checkpoint {}", job_id),
                            author_name: None,
                            author_email: None,
                            allow_empty: false,
                            enforce_ownership: true,
                        },
                    )
                    .context("提交工作副本分支检查点失败")?;
                session.latest_git_ref = Some(commit_res.git_ref);
            }
        }
        // Retain small UTF-8 text files inline for backward compatibility with
        // inline text/SVG workflows; authoritative complete delivery uses the manifest.
        session.files = collect_workspace_files(ws_dir)?;
        Ok(())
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
                    "_shared" | "_inputs" | "_tmp" | ".git" | "node_modules" | "__pycache__"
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
