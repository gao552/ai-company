//! The team owns the shared directory. The platform only snapshots the
//! specifically submitted version. It never switches the team's branch.
use super::*;
use ai_company_application::delivery::OutputStore;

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
    if team_path().is_some() {
        nearest_repo(&path_for(job)?)
    } else {
        resolve_git_repo(session)
    }
}

pub(super) fn capture(job: &Job, value: &Value, store: Option<&ArtifactStore>) -> Option<Value> {
    capture_from(&path_for(job)?, value["workspace"].as_str()?, store?)
}

fn capture_from(root: &std::path::Path, rel: &str, store: &ArtifactStore) -> Option<Value> {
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
    fn freeze(&self, project: Option<uuid::Uuid>, scope: &Value, value: &Value) -> Option<Value> {
        if let Some(source) = env::var_os("AI_COMPANY_PROJECT_SOURCE") {
            if project.map(|id| id.to_string()).as_deref()
                != source.to_str().filter(|s| !s.is_empty())
            {
                return None;
            }
        }
        let store = resolve_artifact_store(None)?;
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
                    ensure!(team_path().is_none(), "上游版本缺少已验收的快照，无法交接");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
