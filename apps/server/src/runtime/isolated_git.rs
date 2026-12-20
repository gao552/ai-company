//! A worker nominates a commit. The server records an opaque receipt only after
//! an isolated export and an independent, immutable artifact capture. Neither a
//! branch name nor a model-provided manifest authorizes access to the store.
use super::*;
use std::{fs, io::Write, path::Path};
use uuid::Uuid;

struct Grant<'a> {
    project: Uuid,
    task: Uuid,
    employee: Uuid,
    key: &'a str,
}

fn parameters() -> Option<(Uuid, String)> {
    let project = env::var("AI_COMPANY_PROJECT_SOURCE").ok()?.parse().ok()?;
    let epoch = env::var("AI_COMPANY_EXECUTION_EPOCH").ok()?;
    (!epoch.is_empty()).then_some((project, epoch))
}

fn candidate(input: &Value, expected_git: bool) -> Option<Value> {
    let (commit, repo) = if let Some(s) = input.as_str().filter(|_| expected_git) {
        (s, ".")
    } else {
        if !matches_kind(input, "git_ref")
            || input.as_object()?.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "ref_type" | "commit" | "repo" | "branch" | "summary"
                )
            })
        {
            return None;
        }
        (
            input["commit"].as_str()?,
            input["repo"].as_str().unwrap_or("."),
        )
    };
    if commit.len() != 40
        || !commit.bytes().all(|c| c.is_ascii_hexdigit())
        || (repo != "." && !super::private_path(repo))
    {
        return None;
    }
    // Only the commit and its relative origin are attested. A mutable branch
    // label is not an identity and must not affect subsequent reconstruction.
    let mut value = json!({"ref_type":"git_ref","commit":commit.to_ascii_lowercase(),"repo":repo});
    for key in ["branch", "summary"] {
        if let Some(v) = input.get(key) {
            value[key] = v.clone();
        }
    }
    Some(value)
}

fn record(
    store: &ArtifactStore,
    authorization: &Grant<'_>,
    epoch: &str,
    job: &Job,
    mut reference: Value,
    dir: &Path,
) -> Result<Value> {
    let snapshot = store.capture_directory(dir, &CaptureOptions::default())?;
    ensure!(
        snapshot.file_count != 0
            && snapshot.skipped_ignored.is_empty()
            && snapshot
                .entries
                .iter()
                .all(|e| super::private_path(&e.path)),
        "incomplete Git export"
    );
    let manifest = json!(snapshot.to_ref());
    ensure!(
        verify_reference_with_store(&manifest, Some(store), None),
        "invalid Git snapshot"
    );
    let receipts = store.root().join("git-receipts");
    fs::create_dir_all(&receipts)?;
    let tag = Uuid::new_v4().simple().to_string();
    reference["receipt"] = json!(tag);
    let stamp = json!({
        "version":1,"project":authorization.project,"task":authorization.task,
        "employee":authorization.employee,"key":authorization.key,"job":job.id,
        "step":job.steps,"epoch":epoch,"reference":reference,"manifest":manifest
    });
    let mut out = fs::File::create_new(receipts.join(format!("{tag}.json")))?;
    out.write_all(&serde_json::to_vec(&stamp)?)?;
    out.sync_all()?;
    Ok(reference)
}

fn checked(store: &ArtifactStore, reference: &Value, project: Uuid, epoch: &str) -> Option<Value> {
    let tag = reference["receipt"].as_str()?;
    if tag.len() != 32 || !tag.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let file = store
        .root()
        .join("git-receipts")
        .join(format!("{tag}.json"));
    let meta = fs::symlink_metadata(&file).ok()?;
    if !meta.is_file() || meta.len() > 128 * 1024 {
        return None;
    }
    let stamp: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    let manifest = &stamp["manifest"];
    if stamp["version"] != 1
        || stamp["reference"] != *reference
        || stamp["project"] != json!(project)
        || stamp["epoch"] != epoch
        || !matches_kind(reference, "git_ref")
        || !matches_kind(manifest, "manifest")
        || manifest["file_count"].as_u64()? == 0
        || !verify_reference_with_store(manifest, Some(store), None)
    {
        return None;
    }
    Some(stamp)
}

fn bound(record: &Value, grant: &Grant<'_>) -> bool {
    record["project"] == json!(grant.project)
        && record["task"] == json!(grant.task)
        && record["employee"] == json!(grant.employee)
        && record["key"] == grant.key
}

pub(super) fn for_submission(
    project: Option<Uuid>,
    task: Uuid,
    employee: Uuid,
    key: &str,
    reference: &Value,
) -> Option<Value> {
    let (source, epoch) = parameters()?;
    if Some(source) != project {
        return None;
    }
    let store = resolve_artifact_store(None)?;
    let stamp = checked(&store, reference, source, &epoch)?;
    let grant = Grant {
        project: source,
        task,
        employee,
        key,
    };
    bound(&stamp, &grant).then(|| stamp["manifest"].clone())
}

pub(super) fn for_job(
    job: &Job,
    key: &str,
    store: &ArtifactStore,
    reference: &Value,
) -> Option<Value> {
    let (source, epoch) = parameters()?;
    let stamp = checked(store, reference, source, &epoch)?;
    (stamp["job"] == json!(job.id)
        && stamp["step"] == job.steps
        && stamp["employee"] == json!(job.employment.into_uuid())
        && stamp["key"] == key)
        .then(|| reference.clone())
}

/// Called exclusively for server-provided submitted outputs and self-review.
pub(in crate::runtime) fn evidence(store: &ArtifactStore, reference: &Value) -> Option<Value> {
    let (source, epoch) = parameters()?;
    let stamp = checked(store, reference, source, &epoch)?;
    Some(stamp["manifest"].clone())
}

async fn issue(
    store: &ArtifactStore,
    root: &Path,
    job: &Job,
    grant: &Grant<'_>,
    epoch: &str,
    reference: Value,
) -> Result<Value> {
    let stage = store
        .root()
        .join(format!("commit-{}", Uuid::new_v4().simple()));
    fs::create_dir(&stage)?;
    let guard = TempDirGuard(stage);
    ai_company_harness::export_isolated_commit(
        root,
        reference["repo"].as_str().context("no repo")?,
        reference["commit"].as_str().context("no commit")?,
        &guard.0,
    )
    .await?;
    record(store, grant, epoch, job, reference, &guard.0)
}

pub(in crate::runtime) async fn certify(
    db: &Database,
    job: &Job,
    ctx: &DeliveryContext<'_>,
    step: &mut Step,
) -> Result<()> {
    if !ctx.isolated || !matches!(job.purpose.as_str(), "execute" | "integrate") {
        return Ok(());
    }
    let Ok(mut answer) = serde_json::from_str::<Value>(&step.progress) else {
        return Ok(());
    };
    if answer["progress"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty())
        || answer.get("action").is_some_and(|a| a != "done")
    {
        return Ok(());
    }
    let Some(keys) = delivery_keys(job) else {
        return Ok(());
    };
    let kinds = output_kinds(job);
    let mut nominees = Vec::new();
    for key in keys {
        let supplied = &answer["outputs"][&key];
        if super::approved_reference(job, supplied) {
            continue;
        }
        let required = kinds.get(&key).map(String::as_str);
        if required.is_some_and(|kind| kind != "git_ref") {
            continue;
        }
        if let Some(reference) = candidate(supplied, required == Some("git_ref")) {
            nominees.push((key, reference));
        }
    }
    if nominees.is_empty() {
        return Ok(());
    }
    let (project, task) = db
        .git_output_scope(job)
        .await?
        .context("invalid Git grant")?;
    let (source, epoch) = parameters().context("missing Git project")?;
    ensure!(source == project, "invalid Git project");
    let workspace = PathBuf::from(
        env::var_os("RUNTIME_DSH_WORKSPACE_ROOT").context("missing isolated workspace")?,
    )
    .join(&job.id.simple().to_string()[..12])
    .join("w");
    let root = ctx.workspace_dir.context("no private git workspace")?;
    ensure!(
        fs::canonicalize(root)? == fs::canonicalize(&workspace)?,
        "wrong Git workspace"
    );
    let store = ctx.artifact_store.context("no Git artifact store")?;
    for (key, reference) in nominees {
        let grant = Grant {
            project,
            task,
            employee: job.employment.into_uuid(),
            key: &key,
        };
        match issue(store, &workspace, job, &grant, &epoch, reference).await {
            Ok(v) => answer["outputs"][&key] = v,
            Err(_) => {
                // A rejected nomination remains a delivery error. The normal
                // feedback and retry policy must still run, without host paths.
                tracing::warn!(target:"company_lab", "isolated-git-rejected {}", job.id);
                answer["outputs"][&key] = json!({"ref_type":"git_ref"});
            }
        }
    }
    step.progress = answer.to_string();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_local_full_git_revisions_can_be_nominated() {
        let sha = "a1".repeat(20);
        let reference = json!({"ref_type":"git_ref","commit":sha,"repo":"sub/工程"});
        assert_eq!(candidate(&reference, false), Some(reference.clone()));
        assert_eq!(candidate(&json!(sha), true).unwrap()["repo"], ".");
        assert!(candidate(&json!(sha), false).is_none());
        for path in [
            "../peer",
            "x/.git",
            "_INPUTS/x",
            "sub/_shared",
            "D:/host",
            "/work",
            "link\\x",
            "NUL",
        ] {
            let mut item = reference.clone();
            item["repo"] = json!(path);
            assert!(candidate(&item, false).is_none(), "{path}");
        }
        let mut forged = reference;
        forged["receipt"] = json!(Uuid::new_v4().simple().to_string());
        assert!(candidate(&forged, true).is_none());
        for bad in [
            "aabb1234",
            "HEAD",
            "main",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaz",
        ] {
            assert!(candidate(&json!(bad), true).is_none());
        }
    }

    #[test]
    fn receipts_bind_immutable_bytes_to_project_epoch_task_employee_and_output() {
        let dir = env::temp_dir().join(format!("git-ticket-{}", Uuid::new_v4().simple()));
        fs::create_dir(&dir).unwrap();
        let guard = TempDirGuard(dir);
        let path = guard.0.join("store");
        let store = ArtifactStore::new(path.clone()).unwrap();
        let exported = guard.0.join("export");
        fs::create_dir(&exported).unwrap();
        let employee = ai_company_domain::EmploymentId::generate();
        let job = Job {
            images: vec![],
            coordination: None,
            id: Uuid::new_v4(),
            employment: employee,
            name: String::new(),
            position: String::new(),
            prompt: String::new(),
            progress: String::new(),
            purpose: "execute".into(),
            steps: 2,
        };
        let grant = Grant {
            project: Uuid::new_v4(),
            task: Uuid::new_v4(),
            employee: employee.into_uuid(),
            key: "package",
        };
        let nominated = candidate(&json!("a1".repeat(20)), true).unwrap();
        assert!(record(&store, &grant, "first", &job, nominated.clone(), &exported).is_err());
        fs::write(exported.join("binary.bin"), [0, 255, 12]).unwrap();
        let value = record(&store, &grant, "first", &job, nominated, &exported).unwrap();
        fs::write(exported.join("binary.bin"), b"uncommitted").unwrap();
        drop(store);
        let reopened = ArtifactStore::new(path).unwrap();
        let proof = checked(&reopened, &value, grant.project, "first").unwrap();
        assert!(bound(&proof, &grant));
        assert!(!bound(
            &proof,
            &Grant {
                key: "other",
                ..grant
            }
        ));
        assert!(!bound(
            &proof,
            &Grant {
                employee: Uuid::new_v4(),
                ..grant
            }
        ));
        assert!(!bound(
            &proof,
            &Grant {
                task: Uuid::new_v4(),
                ..grant
            }
        ));
        assert!(checked(&reopened, &value, grant.project, "second").is_none());
        assert!(checked(&reopened, &value, Uuid::new_v4(), "first").is_none());
        let mut forged = value.clone();
        forged["commit"] = json!("b2".repeat(20));
        assert!(checked(&reopened, &forged, grant.project, "first").is_none());
        forged["receipt"] = json!("../forged");
        assert!(checked(&reopened, &forged, grant.project, "first").is_none());
        let id = proof["manifest"]["manifest_id"].as_str().unwrap();
        let target = guard.0.join("downstream");
        reopened.materialize_manifest(id, &target).unwrap();
        assert_eq!(fs::read(target.join("binary.bin")).unwrap(), [0, 255, 12]);
        let sha = &reopened.load_manifest(id).unwrap().entries[0].sha256;
        fs::remove_file(reopened.blob_path(sha).unwrap()).unwrap();
        assert!(checked(&reopened, &value, grant.project, "first").is_none());
    }

    /// The inputs live in a random test directory. The parent never sets process-wide
    /// production variables, and the child sees neither a database nor a model.
    #[tokio::test]
    #[ignore = "requires local Docker and AI_COMPANY_TEST_ISOLATED_IMAGE"]
    async fn isolated_git_receipt_review_and_handoff() {
        use ai_company_application::delivery::OutputStore;
        use std::process::Command;
        if env::var_os("TEST_GIT_RECEIPT_CHILD").is_none() {
            let root = env::temp_dir().join(format!("gr-{}", Uuid::new_v4().simple()));
            fs::create_dir(&root).unwrap();
            let _guard = TempDirGuard(root.clone());
            let mut cmd = Command::new(env::current_exe().unwrap());
            cmd.args([
                "--ignored",
                "--exact",
                "runtime::workspace::isolated_git::tests::isolated_git_receipt_review_and_handoff",
            ])
            .env("TEST_GIT_RECEIPT_CHILD", "1")
            .env("AI_COMPANY_ARTIFACTS_ROOT", root.join("artifacts"))
            .env("AI_COMPANY_EXECUTION_EPOCH", "receipt_test")
            .env(
                "AI_COMPANY_EXEC_IMAGE",
                env::var("AI_COMPANY_TEST_ISOLATED_IMAGE").unwrap(),
            )
            .env("AI_COMPANY_PROJECT_SOURCE", Uuid::new_v4().to_string())
            .env_remove("DATABASE_URL")
            .env_remove("TEST_DATABASE_URL");
            let output = cmd.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let (project, epoch) = parameters().unwrap();
        assert_eq!(epoch, "receipt_test");
        let store = resolve_artifact_store(None).unwrap();
        let dir = store.root().parent().unwrap();
        assert!(dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("gr-"));
        let root = dir.join("owner");
        fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([
                    "-c",
                    "core.autocrlf=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "--template="]);
        fs::write(root.join("sample.bin"), [255, 0, 3, 5]).unwrap();
        git(&["add", "sample.bin"]);
        git(&["commit", "-q", "-m", "test"]);
        let hash = git(&["rev-parse", "HEAD"]);
        fs::write(root.join("sample.bin"), b"new working tree").unwrap();
        let employee = ai_company_domain::EmploymentId::generate();
        let job=Job {id:Uuid::new_v4(), employment:employee, purpose:"execute".into(),
            name:String::new(), position:String::new(), progress:String::new(), steps:1,
            coordination:None,images:vec![],
            prompt:json!({"work_prompt":"test","delivery_keys":["source"],"output_kinds":{"source":"git_ref"}}).to_string()};
        let grant = Grant {
            project,
            task: Uuid::new_v4(),
            employee: employee.into_uuid(),
            key: "source",
        };
        let item = issue(
            &store,
            &root,
            &job,
            &grant,
            &epoch,
            candidate(&json!(hash), true).unwrap(),
        )
        .await
        .unwrap();
        let files = ai_company_harness::Files::new();
        let ctx = DeliveryContext {
            isolated: true,
            artifact_store: Some(&store),
            ..DeliveryContext::inline(&files)
        };
        let mut step = Step {
            outcome: Outcome::Done,
            input_tokens: 0,
            output_tokens: 0,
            progress: json!({"action":"done","progress":"test","outputs":{"source":item}})
                .to_string(),
        };
        finish_delivery(&job, &mut step, &ctx);
        assert_eq!(step.outcome, Outcome::Done);
        let answer: Value = serde_json::from_str(&step.progress).unwrap();
        assert_eq!(answer["outputs"]["source"], item);
        let freeze = |task, owner| {
            Workspace.freeze_submission(Some(project), &Value::Null, task, owner, "source", &item)
        };
        assert!(freeze(Uuid::new_v4(), grant.employee).is_none());
        assert!(freeze(grant.task, Uuid::new_v4()).is_none());
        let manifest = freeze(grant.task, grant.employee).unwrap();
        let review = dir.join("review");
        let bundle = crate::runtime::evidence::build_evidence_bundle(
            answer["outputs"].as_object().unwrap(),
            Some(&store),
            None,
            Some(&review),
        )
        .await
        .unwrap();
        assert!(bundle.is_engineering_delivery);
        assert_eq!(
            fs::read(review.join("submitted/source/sample.bin")).unwrap(),
            [255, 0, 3, 5]
        );
        let target = dir.join("consumer");
        store
            .materialize_manifest(manifest["manifest_id"].as_str().unwrap(), &target)
            .unwrap();
        assert_eq!(fs::read(target.join("sample.bin")).unwrap(), [255, 0, 3, 5]);
        assert!(!target.join(".git").exists());
    }
}
