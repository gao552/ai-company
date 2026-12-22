//! The team owns the shared directory. The platform only snapshots the
//! specifically submitted version. It never switches the team's branch.
use super::*;
#[path = "isolated_git.rs"]
pub(super) mod isolated_git;
use ai_company_application::delivery::{valid_rel_path, OutputStore};

pub(super) fn isolated() -> bool {
    env::var_os("AI_COMPANY_EXECUTION_EPOCH")
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty())
}

pub(super) fn authorized_project(job: &Job) -> bool {
    job.coordination
        .as_ref()
        .and_then(|v| v["project"]["id"].as_str())
        .is_some_and(|id| {
            !id.is_empty() && env::var("AI_COMPANY_PROJECT_SOURCE").as_deref() == Ok(id)
        })
}

pub(super) fn team_path() -> Option<PathBuf> {
    env::var_os("AI_COMPANY_TEAM_WORKSPACE")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

fn location(root: &std::path::Path, scope: &Value) -> Option<PathBuf> {
    let mut dir = root.to_owned();
    for field in ["department_dir", "group_dir"] {
        if field == "group_dir" && scope[field].is_null() {
            break;
        }
        let segment = scope[field].as_str()?;
        if segment.is_empty() || segment.starts_with('.') || segment.contains(['/', '\\', ':']) {
            return None;
        }
        dir.push(segment);
        if !dir.exists() {
            std::fs::create_dir_all(&dir).ok()?;
        }
        let meta = std::fs::symlink_metadata(&dir).ok()?;
        if !meta.is_dir()
            || meta.file_type().is_symlink()
            || !dir
                .canonicalize()
                .ok()?
                .starts_with(root.canonicalize().ok()?)
        {
            return None;
        }
    }
    Some(dir)
}

pub(super) fn path_for(job: &Job) -> Option<PathBuf> {
    if isolated() {
        return None;
    }
    let project = &job.coordination.as_ref()?["project"];
    if env::var("AI_COMPANY_PROJECT_SOURCE").ok()?.as_str() != project["id"].as_str()? {
        return None;
    }
    location(&team_path()?, &project["workspace"])
}

fn nearest_repo(dir: &std::path::Path) -> Option<ProjectGitRepo> {
    nearest_repo_at(&team_path()?, dir)
}

fn nearest_repo_at(root: &std::path::Path, dir: &std::path::Path) -> Option<ProjectGitRepo> {
    let mut here = dir;
    while here.starts_with(root) {
        if here.join(".git").is_dir() {
            let shared = root.parent()?;
            let repo = ProjectGitRepo::new(
                here.to_owned(),
                shared.join("worktrees"),
                Some(shared.join("cache/tmp")),
                Some(shared.join("artifacts")),
            )
            .ok()?;
            return repo.head_commit().ok().flatten().map(|_| repo);
        }
        here = here.parent()?;
    }
    None
}

pub(super) fn repository(job: &Job, session: Option<&RuntimeSession>) -> Option<ProjectGitRepo> {
    if isolated() {
        return None;
    }
    if team_path().is_some() {
        nearest_repo(&path_for(job)?)
    } else {
        resolve_git_repo(session)
    }
}

pub(super) fn capture(job: &Job, value: &Value, store: Option<&ArtifactStore>) -> Option<Value> {
    capture_from(&path_for(job)?, value["workspace"].as_str()?, store?)
}

pub(super) fn submission_from(
    root: &std::path::Path,
    ctx: &DeliveryContext<'_>,
    key: &str,
    supplied: &Value,
    expected: Option<&str>,
) -> Option<Value> {
    let rel = supplied["workspace"].as_str()?;
    let store = ctx.artifact_store?;
    // DSH workspace-write runs in the private task folder. Only a missing
    // shared basename can refer to its namesake there. Never mask a rejected
    // shared entry (including a dangling link) or a failed permission check.
    let private_file = ctx.dsh_workspace_write
        && !ctx.isolated
        && !ctx.shared_cwd
        && supplied.as_object()?.len() == 1
        && rel == key
        && !rel.contains('/')
        && private_path(rel)
        && std::fs::symlink_metadata(root.join(rel))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if !private_file {
        return capture_from(root, rel, store);
    }
    let file = private_capture(ctx, rel)?;
    if !matches_kind(&file, "artifact") {
        return None;
    }
    if expected == Some("text") {
        let bytes = store.read_blob_bytes(file["sha256"].as_str()?).ok()?;
        return Some(Value::String(String::from_utf8(bytes).ok()?));
    }
    Some(file)
}

pub(super) fn private_path(rel: &str) -> bool {
    valid_rel_path(rel)
        && rel.split('/').all(|part| {
            let folded = part.to_ascii_lowercase();
            let stem = folded.split('.').next().unwrap_or_default().trim_end();
            !part.ends_with([' ', '.'])
                && !part.contains(['<', '>', '"', '|', '?', '*'])
                && !matches!(folded.as_str(), "_inputs" | "_shared" | "_tmp" | ".git")
                && !matches!(stem, "nul" | "con" | "prn" | "aux" | "conin$" | "conout$")
                && !["com", "lpt"].iter().any(|prefix| {
                    stem.strip_prefix(*prefix)
                        .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
                })
        })
}

/// Select bytes only from the immutable snapshot captured by this turn's
/// harness. Never traverse a live employee directory or a model-supplied ID.
fn private_capture(ctx: &DeliveryContext<'_>, rel: &str) -> Option<Value> {
    let store = ctx.artifact_store?;
    let current = ctx.latest_manifest?;
    if rel != "." && !private_path(rel) {
        return None;
    }
    let snapshot = store.load_manifest(&current.manifest_id).ok()?;
    if snapshot.file_count == 0 || &snapshot.to_ref() != current {
        return None;
    }
    if rel == "." {
        if snapshot
            .entries
            .iter()
            .any(|entry| !private_path(&entry.path))
        {
            return None;
        }
        return serde_json::to_value(current).ok();
    }
    let stage = store
        .root()
        .join(format!("delivery-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&stage).ok()?;
    let guard = TempDirGuard(stage);
    let prefix = format!("{rel}/");
    let mut selected = Vec::new();
    for mut entry in snapshot.entries {
        let single = entry.path == rel;
        if !single && !entry.path.starts_with(&prefix) {
            continue;
        }
        if !private_path(&entry.path) {
            return None;
        }
        if !single {
            entry.path = entry.path.strip_prefix(&prefix)?.to_owned();
        }
        let destination = guard.0.join(&entry.path);
        std::fs::create_dir_all(destination.parent()?).ok()?;
        let blob = store.blob_path(&entry.sha256).ok()?;
        if !std::fs::symlink_metadata(&blob).ok()?.is_file() {
            return None;
        }
        let mut src = std::fs::File::open(blob).ok()?;
        let mut dst = std::fs::File::create_new(destination).ok()?;
        if std::io::copy(&mut src, &mut dst).ok()? != entry.size_bytes {
            return None;
        }
        drop(dst);
        if single {
            let file = store.capture_file(&guard.0, rel).ok()?;
            return (file.sha256 == entry.sha256 && file.size_bytes == entry.size_bytes)
                .then(|| json!(file));
        }
        selected.push(entry);
    }
    if selected.is_empty() {
        return None;
    }
    let subset = store
        .capture_directory(&guard.0, &CaptureOptions::default())
        .ok()?;
    (subset.entries == selected).then(|| json!(subset.to_ref()))
}

/// Inputs are authorized only in structured assignment fields. A reference
/// quoted inside a handbook, a note, or a previous answer is not a grant.
fn approved_reference(job: &Job, value: &Value) -> bool {
    let Ok(data) = serde_json::from_str::<Value>(&job.prompt) else {
        return false;
    };
    let contains = |v: &Value| {
        v.as_object()
            .is_some_and(|m| m.values().any(|x| x == value))
    };
    if job.purpose == "integrate"
        && data["deliveries"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| contains(&item["outputs"])))
    {
        return true;
    }
    // The handoff layer can forward a child's already-frozen Git commit.
    // A new or arbitrary Git hash must never be resolved against a host repo.
    !matches_kind(value, "git_ref")
        && (contains(&data["resolved_inputs"])
            || (job.purpose == "integrate" && contains(&data["inputs"])))
}

pub(super) fn private_output(
    job: &Job,
    ctx: &DeliveryContext<'_>,
    key: &str,
    supplied: &Value,
    expected: Option<&str>,
) -> Option<Value> {
    let alias = supplied.as_str().filter(|path| {
        path.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && !ext.is_empty() && ext.bytes().all(|c| c.is_ascii_alphanumeric())
        }) && (*path == key || path.replace('.', "_") == key)
    });
    let value = if let Some(path) = supplied.get("workspace") {
        if supplied.as_object()?.len() != 1 {
            return None;
        }
        private_capture(ctx, path.as_str()?)?
    } else if supplied.is_object() {
        if approved_reference(job, supplied) {
            supplied.clone()
        } else {
            let local = match supplied["ref_type"].as_str()? {
                "git_ref" => isolated_git::for_job(job, key, ctx.artifact_store?, supplied)?,
                "manifest" => private_capture(ctx, ".")?,
                "artifact" => private_capture(ctx, supplied["path"].as_str()?)?,
                _ => return None,
            };
            if &local != supplied {
                return None;
            }
            local
        }
    } else if matches!(expected, Some("manifest" | "artifact")) {
        let rel = if supplied.is_null() {
            key
        } else {
            supplied.as_str()?
        };
        private_capture(ctx, rel)?
    } else if supplied.is_null() || alias.is_some() {
        let rel = alias.unwrap_or(key);
        if !private_path(rel) {
            return None;
        }
        if expected == Some("text") || ctx.latest_manifest.is_none() {
            json!(ctx.files.get(rel)?)
        } else {
            private_capture(ctx, rel)?
        }
    } else {
        supplied.clone()
    };
    if !is_valid_output_value(&value) || expected.is_some_and(|kind| !matches_kind(&value, kind)) {
        return None;
    }
    if matches_kind(&value, "manifest") && value["file_count"].as_u64()? == 0 {
        return None;
    }
    if (matches_kind(&value, "manifest") || matches_kind(&value, "artifact"))
        && !verify_reference_with_store(&value, ctx.artifact_store, None)
    {
        return None;
    }
    Some(value)
}

pub(super) fn capture_from(
    root: &std::path::Path,
    rel: &str,
    store: &ArtifactStore,
) -> Option<Value> {
    let root = root.canonicalize().ok()?;
    let path = if rel == "." {
        root.clone()
    } else {
        let name = ai_company_harness::artifact_store::validate_rel_path_str(rel).ok()?;
        let mut path = root.clone();
        for part in std::path::Path::new(&name).components() {
            path.push(part);
            if std::fs::symlink_metadata(&path)
                .ok()?
                .file_type()
                .is_symlink()
            {
                return None;
            }
        }
        let canonical = path.canonicalize().ok()?;
        if !canonical.starts_with(&root) {
            return None;
        }
        canonical
    };
    if path.is_dir() {
        let manifest = store
            .capture_directory(&path, &CaptureOptions::default())
            .ok()?;
        serde_json::to_value(manifest.to_ref()).ok()
    } else {
        serde_json::to_value(store.capture_file(&root, rel).ok()?).ok()
    }
}

// Resolve Git once, before review. Removing a branch or changing HEAD later
// cannot change the approved bytes consumed by another job.
fn freeze(value: &Value, store: &ArtifactStore, repo: Option<&ProjectGitRepo>) -> Result<Value> {
    ensure!(
        verify_reference_with_store(value, Some(store), repo),
        "invalid output reference"
    );
    if !matches_kind(value, "git_ref") {
        return Ok(value.clone());
    }
    let repo = repo.context("no repository")?;
    let sha = value["commit"].as_str().context("no commit")?;
    let dest = store
        .root()
        .join(format!("capture-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dest)?;
    let guard = TempDirGuard(dest);
    repo.reconstruct_commit(
        sha,
        &guard.0,
        &ReconstructionAuth::AuthorizedReviewer {
            expected_commit: sha.to_owned(),
        },
    )?;
    Ok(serde_json::to_value(
        store
            .capture_directory(&guard.0, &CaptureOptions::default())?
            .to_ref(),
    )?)
}

impl OutputStore for Workspace {
    fn freeze_submission(
        &self,
        project: Option<uuid::Uuid>,
        scope: &Value,
        task: uuid::Uuid,
        employee: uuid::Uuid,
        key: &str,
        reference: &Value,
    ) -> Option<Value> {
        if isolated() && matches_kind(reference, "git_ref") {
            return isolated_git::for_submission(project, task, employee, key, reference);
        }
        self.freeze(project, scope, reference)
    }

    fn freeze(&self, project: Option<uuid::Uuid>, scope: &Value, value: &Value) -> Option<Value> {
        if let Some(source) = env::var_os("AI_COMPANY_PROJECT_SOURCE") {
            if project.map(|id| id.to_string()).as_deref()
                != source.to_str().filter(|s| !s.is_empty())
            {
                return None;
            }
        }
        let store = resolve_artifact_store(None)?;
        if isolated() {
            if matches_kind(value, "manifest") && value["file_count"].as_u64()? == 0 {
                return None;
            }
            return freeze(value, &store, None).ok();
        }
        let repo = if let Some(root) = team_path() {
            nearest_repo(&location(&root, scope)?)
        } else {
            resolve_git_repo(None)
        };
        freeze(value, &store, repo.as_ref()).ok()
    }
}

pub(super) async fn pin_inputs(
    db: &Database,
    job: &Job,
    mounts: &mut Vec<InputMount>,
) -> Result<()> {
    if job
        .coordination
        .as_ref()
        .is_some_and(|c| c["project"]["base_stage"].is_object())
    {
        if let Some(values) = db.stage_inputs(job).await?.as_object() {
            for (n, (key, v)) in values.iter().enumerate() {
                let input_name = format!("stage_{n}_{key}");
                if matches_kind(v, "manifest") {
                    mounts.push(InputMount::Manifest {
                        input_name,
                        manifest: serde_json::from_value(v.clone())?,
                    });
                } else if matches_kind(v, "artifact") {
                    mounts.push(InputMount::Artifact {
                        input_name,
                        artifact: serde_json::from_value(v.clone())?,
                    });
                }
            }
        }
    }
    if mounts
        .iter()
        .any(|m| matches!(m, InputMount::GitRef { .. }))
    {
        let pinned = db.pinned_git_inputs(job).await?;
        for mount in mounts.iter_mut() {
            if let InputMount::GitRef {
                input_name,
                git_ref,
            } = mount
            {
                if let Some(manifest) = pinned.get(&git_ref.commit) {
                    *mount = InputMount::Manifest {
                        input_name: input_name.clone(),
                        manifest: serde_json::from_value(manifest.clone())?,
                    };
                } else {
                    ensure!(
                        !isolated() && team_path().is_none(),
                        "上游版本缺少已验收的快照，无法交接"
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> Job {
        let employee = ai_company_domain::EmploymentId::generate();
        Job {
            images: vec![],
            coordination: None,
            id: employee.into_uuid(),
            employment: employee,
            name: String::new(),
            position: String::new(),
            prompt: json!({"work_prompt":"提交文件","delivery_keys":["out"]}).to_string(),
            progress: String::new(),
            purpose: "execute".into(),
            steps: 1,
        }
    }

    #[test]
    fn dsh_workspace_write_recovers_only_missing_same_name_snapshot_files() {
        let root = env::temp_dir().join(format!("dsh-output-{}", uuid::Uuid::new_v4()));
        let _guard = TempDirGuard(root.clone());
        let store = ArtifactStore::new(root.join("store")).unwrap();
        let ws = root.join("work");
        let team = root.join("team");
        std::fs::create_dir_all(&team).unwrap();
        std::fs::create_dir_all(ws.join("dir")).unwrap();
        std::fs::write(ws.join("dir/data"), "nested").unwrap();
        std::fs::write(ws.join("result.svg"), "<svg/>").unwrap();
        let snapshot = store
            .capture_directory(&ws, &CaptureOptions::default())
            .unwrap()
            .to_ref();
        std::fs::write(ws.join("result.svg"), "changed after capture").unwrap();
        let files = ai_company_harness::Files::new();
        let mut ctx = DeliveryContext {
            isolated: false,
            dsh_workspace_write: true,
            artifact_store: Some(&store),
            latest_manifest: Some(&snapshot),
            workspace_dir: Some(&ws),
            ..DeliveryContext::inline(&files)
        };
        let key = "result.svg";
        let submitted = json!({"workspace":key});
        let get =
            |ctx: &DeliveryContext<'_>, kind| submission_from(&team, ctx, key, &submitted, kind);
        assert_eq!(get(&ctx, Some("text")).unwrap(), "<svg/>");
        let artifact = get(&ctx, None).unwrap();
        assert!(matches_kind(&artifact, "artifact"));
        assert_eq!(artifact["size_bytes"], 6);
        assert!(submission_from(&team, &ctx, "other", &submitted, None).is_none());
        for path in ["dir", "dir/data", "_inputs", "../result.svg"] {
            assert!(submission_from(&team, &ctx, path, &json!({"workspace":path}), None).is_none());
        }
        ctx.dsh_workspace_write = false;
        assert!(get(&ctx, None).is_none());
        ctx.dsh_workspace_write = true;
        ctx.shared_cwd = true;
        assert!(get(&ctx, None).is_none());
        ctx.shared_cwd = false;
        std::fs::write(team.join(key), "shared content").unwrap();
        let shared = get(&ctx, Some("text")).unwrap();
        assert_eq!(shared, capture_from(&team, key, &store).unwrap());
        assert_ne!(shared["sha256"], artifact["sha256"]);
    }

    #[test]
    fn private_submission_uses_only_named_snapshot_bytes_and_preserves_types() {
        let root = env::temp_dir().join(format!("isolated-output-{}", uuid::Uuid::new_v4()));
        let _guard = TempDirGuard(root.clone());
        let store = ArtifactStore::new(root.join("store")).unwrap();
        let ws = root.join("work");
        for dir in ["files/sub", "files2", "empty", "_shared", "_inputs", ".git"] {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
        }
        let bytes = b"\x00\xffpayload";
        std::fs::write(ws.join("files/sub/data.bin"), bytes).unwrap();
        std::fs::write(ws.join("files/说明.md"), "notes").unwrap();
        std::fs::write(ws.join("files2/not-selected"), "unrelated").unwrap();
        std::fs::write(ws.join("_inputs/ref"), "input").unwrap();
        let snapshot = store
            .capture_directory(&ws, &CaptureOptions::default())
            .unwrap()
            .to_ref();
        std::fs::write(ws.join("files/sub/data.bin"), "changed after capture").unwrap();
        std::fs::write(ws.join("draft"), "not in snapshot").unwrap();
        let empty = ai_company_harness::Files::new();
        let ctx = DeliveryContext {
            isolated: true,
            artifact_store: Some(&store),
            latest_manifest: Some(&snapshot),
            workspace_dir: Some(&ws),
            ..DeliveryContext::inline(&empty)
        };
        let mut job = task();
        job.prompt = json!({
            "work_prompt":"交付约定",
            "delivery_keys":["folder","item","summary","n"],
            "output_kinds":{"folder":"manifest","item":"artifact","summary":"text","n":"integer"}
        })
        .to_string();
        let mut step = Step {
            outcome: Outcome::Done,
            progress: json!({"progress":"ok","outputs":{
                "folder":{"workspace":"files"},
                "item":{"workspace":"files/sub/data.bin"},
                "summary":"signed off", "n":3
            }})
            .to_string(),
            input_tokens: 0,
            output_tokens: 0,
        };
        finish_delivery(&job, &mut step, &ctx);
        assert_eq!(step.outcome, Outcome::Done);
        let result: Value = serde_json::from_str(&step.progress).unwrap();
        let outputs = &result["outputs"];
        assert_eq!(outputs["summary"], "signed off");
        assert_eq!(outputs["n"], 3);
        assert_eq!(outputs["folder"]["file_count"], 2);
        assert_eq!(outputs["folder"]["binary_file_count"], 1);
        assert_eq!(outputs["item"]["size_bytes"], bytes.len());
        let restored = root.join("consumer");
        store
            .materialize_manifest(
                outputs["folder"]["manifest_id"].as_str().unwrap(),
                &restored,
            )
            .unwrap();
        assert_eq!(std::fs::read(restored.join("sub/data.bin")).unwrap(), bytes);
        assert!(!restored.join("files2").exists());
        assert_eq!(private_capture(&ctx, ".").unwrap(), json!(snapshot));
        for path in [
            "",
            "..",
            "../outside",
            "/absolute",
            "C:/outside",
            r"files\sub\data.bin",
            "_inputs/ref",
            "_shared",
            ".git",
            "_tmp",
            "files/../sub",
            "files//sub",
            "files:NUL",
            "empty",
            "draft",
            "NUL.txt",
        ] {
            assert!(private_capture(&ctx, path).is_none(), "accepted {path:?}");
        }
        assert!(private_output(
            &job,
            &ctx,
            "out",
            &json!({"workspace":"files"}),
            Some("artifact")
        )
        .is_none());
        assert!(private_output(
            &job,
            &ctx,
            "out",
            &json!({"workspace":"files/sub/data.bin"}),
            Some("manifest")
        )
        .is_none());
        assert!(private_output(
            &job,
            &ctx,
            "out",
            &json!({"workspace":"files"}),
            Some("text")
        )
        .is_none());
        assert!(private_output(
            &job,
            &ctx,
            "out",
            &json!({"workspace":"files","ref_type":"manifest"}),
            None
        )
        .is_none());
        assert!(
            private_output(&job, &ctx, "out", &json!("not-a-commit"), Some("git_ref")).is_none()
        );
    }

    #[test]
    fn private_submission_rejects_empty_and_unassigned_global_references() {
        let root = env::temp_dir().join(format!("isolated-auth-{}", uuid::Uuid::new_v4()));
        let _guard = TempDirGuard(root.clone());
        let store = ArtifactStore::new(root.join("store")).unwrap();
        let ws = root.join("work");
        std::fs::create_dir(&ws).unwrap();
        let blank = store
            .capture_directory(&ws, &CaptureOptions::default())
            .unwrap()
            .to_ref();
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("out"), "other bytes").unwrap();
        let unrelated = store
            .capture_directory(&other, &CaptureOptions::default())
            .unwrap()
            .to_ref();
        let artifact = store.capture_file(&other, "out").unwrap();
        let files = ai_company_harness::Files::new();
        let ctx = DeliveryContext {
            isolated: true,
            artifact_store: Some(&store),
            latest_manifest: Some(&blank),
            workspace_dir: Some(&other),
            ..DeliveryContext::inline(&files)
        };
        let mut job = task();
        assert!(private_capture(&ctx, ".").is_none());
        assert!(private_output(&job, &ctx, "out", &json!({"workspace":"out"}), None).is_none());
        for reference in [json!(unrelated), json!(artifact)] {
            job.purpose = "execute".into();
            job.prompt = json!({"work_prompt":"任务","training":{"example":reference}}).to_string();
            assert!(private_output(&job, &ctx, "out", &reference, None).is_none());
            job.prompt =
                json!({"work_prompt":"任务","resolved_inputs":{"approved":reference}}).to_string();
            assert_eq!(
                private_output(&job, &ctx, "out", &reference, None),
                Some(reference.clone())
            );
            job.purpose = "integrate".into();
            job.prompt = json!({"deliveries":[{"outputs":{"prior":reference}}]}).to_string();
            assert_eq!(
                private_output(&job, &ctx, "out", &reference, None),
                Some(reference)
            );
        }
        job.prompt = json!({"deliveries":[{"outputs":{"prior":blank}}]}).to_string();
        assert!(private_output(&job, &ctx, "out", &json!(blank), None).is_none());
    }

    #[test]
    fn department_and_group_share_only_their_selected_paths() {
        let root = env::temp_dir().join(format!("shared-layout-{}", uuid::Uuid::new_v4()));
        let _guard = TempDirGuard(root.clone());
        let team = root.join("repo");
        let group = json!({"department_dir":"dept-研究-001","group_dir":"group-甲-123"});
        let dir = location(&team, &group).unwrap();
        let dept = location(&team, &json!({"department_dir":"dept-研究-001"})).unwrap();
        assert_eq!(dir.parent(), Some(dept.as_path()));
        assert!(!team.join(".git").exists());
        assert!(location(&team, &json!({"department_dir":"../outside"})).is_none());
        std::fs::write(dir.join("draft"), "shared").unwrap();
        assert_eq!(
            std::fs::read_to_string(location(&team, &group).unwrap().join("draft")).unwrap(),
            "shared"
        );
        let outer = ProjectGitRepo::new(team.clone(), root.join("worktrees"), None, None).unwrap();
        outer
            .commit_custom_baseline(&Default::default(), "team root")
            .unwrap();
        assert_eq!(
            nearest_repo_at(&team, &dir).unwrap().repo_dir(),
            outer.repo_dir()
        );
        let local = ProjectGitRepo::new(dir.clone(), root.join("worktrees"), None, None).unwrap();
        local
            .commit_custom_baseline(&Default::default(), "local")
            .unwrap();
        assert_eq!(
            nearest_repo_at(&team, &dir).unwrap().repo_dir(),
            local.repo_dir()
        );
        assert_eq!(
            nearest_repo_at(&team, &dept).unwrap().repo_dir(),
            outer.repo_dir()
        );
    }

    #[test]
    fn ordinary_directory_and_team_selected_commit_stay_fixed() {
        let root = env::temp_dir().join(format!("team-files-{}", uuid::Uuid::new_v4()));
        let _guard = TempDirGuard(root.clone());
        let dir = root.join("shared");
        let store = ArtifactStore::new(root.join("store")).unwrap();
        std::fs::create_dir_all(dir.join("set")).unwrap();
        let file = dir.join("set/data.bin");
        let data = b"\0first\xff";
        std::fs::write(&file, data).unwrap();
        let original = capture_from(&dir, "set", &store).unwrap();
        let item = capture_from(&dir, "set/data.bin", &store).unwrap();
        assert!(matches_kind(&item, "artifact"));
        assert!(capture_from(&dir, "../store", &store).is_none());
        assert!(!dir.join(".git").exists());
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .args([
                    "-c",
                    "user.name=Team",
                    "-c",
                    "user.email=team@example.test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-b", "team-selected"]);
        git(&["add", "set/data.bin"]);
        git(&["commit", "-m", "candidate"]);
        let sha = git(&["rev-parse", "HEAD"]);
        let repo = ProjectGitRepo::new(dir.clone(), root.join("work"), None, None).unwrap();
        let submitted = json!({"ref_type":"git_ref","commit":sha});
        let snap = freeze(&submitted, &store, Some(&repo)).unwrap();
        assert!(freeze(&submitted, &store, None).is_err());
        assert!(freeze(
            &json!({"ref_type":"git_ref","commit":&sha[..9]}),
            &store,
            Some(&repo)
        )
        .is_err());
        std::fs::write(&file, b"next").unwrap();
        git(&["commit", "-am", "second"]);
        assert_eq!(git(&["branch", "--show-current"]), "team-selected");
        assert_ne!(git(&["rev-parse", "HEAD"]), sha);
        let restored = root.join("consumer");
        store
            .materialize_manifest(snap["manifest_id"].as_str().unwrap(), &restored)
            .unwrap();
        assert_eq!(std::fs::read(restored.join("set/data.bin")).unwrap(), data);
        store
            .materialize_manifest(
                original["manifest_id"].as_str().unwrap(),
                &root.join("earlier"),
            )
            .unwrap();
        assert_eq!(std::fs::read(root.join("earlier/data.bin")).unwrap(), data);
        assert!(repo.status().unwrap().published_refs.is_empty());
    }
}
