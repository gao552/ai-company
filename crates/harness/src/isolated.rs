//! A scoped, disposable Linux container for each tool operation.
//! Model transports can choose their message format but cannot select host
//! paths, image, network, credentials, or expand the current capability tier.
mod git_export;
pub use git_export::export_commit;

use crate::{
    runtime::{CapabilityTier, RuntimeRequest, RuntimeSession},
    win_acl,
    workspace::WorkspaceStore,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const ADAPTER: &str = include_str!("dsh/isolated_tool.py");
const MAX_RESULT: u64 = 9 * 1024 * 1024;
const TOOLS: &[&str] = &["list", "read", "read_image", "write", "edit", "shell"];

pub(crate) fn enabled() -> bool {
    // Missing or malformed isolation parameters must fail validation rather
    // than let an explicitly isolated caller reach a native execution path.
    env::var_os("AI_COMPANY_EXECUTION_EPOCH").is_some()
        || env::var("AI_COMPANY_REQUIRE_ISOLATION").as_deref() == Ok("1")
}

pub(crate) fn validate() -> Result<()> {
    parameters().map(|_| ())
}

fn validate_dir(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "workspace must be absolute");
    for parent in path.ancestors() {
        let meta = fs::symlink_metadata(parent)?;
        check_entry(&meta)?;
        ensure!(meta.is_dir(), "not a directory");
    }
    let path = win_acl::normalize_dir_path(path)?;
    ensure!(
        !path.to_string_lossy().contains([',', '"', '\r', '\n']),
        "invalid mount name"
    );
    Ok(path)
}

fn check_entry(meta: &fs::Metadata) -> Result<()> {
    ensure!(
        !meta.is_symlink() && (meta.is_dir() || meta.is_file()),
        "links or special entries are not allowed"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "reparse points are not allowed"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            !meta.is_file() || meta.nlink() == 1,
            "hard links are not allowed"
        );
    }
    Ok(())
}

fn validate_tree(root: &Path) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        check_entry(&fs::symlink_metadata(&dir)?)?;
        for item in fs::read_dir(dir)? {
            let item = item?;
            let meta = fs::symlink_metadata(item.path())?;
            check_entry(&meta)?;
            if meta.is_dir() {
                pending.push(item.path());
            }
        }
    }
    Ok(())
}

struct Parameters {
    exe: PathBuf,
    image: String,
    epoch: String,
}

fn parameters() -> Result<Parameters> {
    let epoch = env::var("AI_COMPANY_EXECUTION_EPOCH")?;
    ensure!(
        !epoch.is_empty()
            && epoch.len() <= 80
            && epoch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid isolation epoch"
    );
    let image =
        env::var("AI_COMPANY_EXEC_IMAGE").context("isolated execution image is required")?;
    ensure!(
        image.strip_prefix("sha256:").is_some_and(
            |digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
        ),
        "a pinned local image ID is required"
    );
    let cli = PathBuf::from(
        env::var_os("AI_COMPANY_DOCKER_CLI").context("local container client required")?,
    );
    ensure!(
        cli.is_absolute() && cli.is_file(),
        "invalid local container client"
    );
    Ok(Parameters {
        exe: cli,
        image,
        epoch,
    })
}

#[cfg(windows)]
const ENGINE: &str = "npipe:////./pipe/dockerDesktopLinuxEngine";
#[cfg(not(windows))]
const ENGINE: &str = "unix:///var/run/docker.sock";

fn client(exe: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    cmd.env_clear();
    for key in [
        "SystemRoot",
        "WINDIR",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "HOME",
        "TMP",
        "TEMP",
        "PATH",
        "SystemDrive",
        "PATHEXT",
    ] {
        if let Some(v) = env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.args(["--host", ENGINE])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

struct ContainerGuard {
    exe: PathBuf,
    name: String,
}
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        if self.name.is_empty() {
            return;
        }
        let exe = self.exe.clone();
        let name = std::mem::take(&mut self.name);
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = client(&exe).args(["rm", "-f", &name]).status();
        });
    }
}

fn permitted(tool: &str, readonly: bool) -> bool {
    TOOLS.contains(&tool) && (!readonly || matches!(tool, "list" | "read" | "read_image"))
}

// Windows bind mounts are commonly case-insensitive. Keep the real inputs
// outside the writable mount, even when the guest spells a path differently.
struct References {
    stage: PathBuf,
    workspace: PathBuf,
}

impl References {
    fn separate(root: &Path) -> Result<Self> {
        let workspace = validate_dir(root)?;
        let stage = workspace
            .parent()
            .context("missing private directory")?
            .join(format!("_refs_{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&stage)?;
        let lease = Self { stage, workspace };
        for name in ["_inputs", "_shared"] {
            let path = lease.workspace.join(name);
            if path.try_exists()? {
                validate_dir(&path)?;
                validate_tree(&path)?;
                fs::rename(&path, lease.stage.join(name))?;
                fs::create_dir(&path)?;
            }
        }
        Ok(lease)
    }
}

impl Drop for References {
    fn drop(&mut self) {
        for name in ["_inputs", "_shared"] {
            let original = self.stage.join(name);
            let target = self.workspace.join(name);
            if original.is_dir() {
                // Never replace unexpected contents. The next materialization
                // regenerates authorized inputs from the immutable store.
                let _ = fs::remove_dir(&target);
                let _ = fs::rename(original, target);
            }
        }
        let _ = fs::remove_dir(&self.stage);
    }
}

fn mount_args(root: &Path, refs: Option<&References>) -> Result<Vec<OsString>> {
    let root = validate_dir(root)?;
    validate_tree(&root)?;
    let mode = if refs.is_none() { ",readonly" } else { "" };
    let mut args = vec![
        OsString::from("--mount"),
        OsString::from(format!(
            "type=bind,source={},target=/work{mode}",
            root.display()
        )),
    ];
    if let Some(lease) = refs {
        ensure!(root == lease.workspace, "invalid reference scope");
        for key in ["_inputs", "_shared"] {
            let sub = lease.stage.join(key);
            if sub.try_exists()? {
                let sub = validate_dir(&sub)?;
                ensure!(
                    sub.parent() == Some(lease.stage.as_path()),
                    "invalid input mount"
                );
                args.push("--mount".into());
                args.push(
                    format!(
                        "type=bind,source={},target=/work/{key},readonly",
                        sub.display()
                    )
                    .into(),
                );
            }
        }
    }
    Ok(args)
}

// Tool arguments travel as JSON on stdin. No worker-supplied string becomes a
// host command, option, environment variable, image identifier, or mount name.
async fn invoke(root: &Path, refs: Option<&References>, request: &Value) -> Result<Value> {
    let readonly = refs.is_none();
    let tool = request["tool"].as_str().unwrap_or("");
    if !permitted(tool, readonly) {
        return Ok(json!({"error":"tool is not available in this stage"}));
    }
    let Parameters { exe, image, .. } = parameters()?;
    let body = serde_json::to_vec(request)?;
    if body.len() > 4 * 1024 * 1024 {
        return Ok(json!({"error":"request too large, split the operation"}));
    }
    let mut cmd = client(&exe);
    let name = format!("company-worker-{}", uuid::Uuid::new_v4().simple());
    cmd.args([
        "run",
        "--rm",
        "-i",
        "--pull=never",
        "--name",
        &name,
        "--network=none",
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--user=65534:65534",
        "--pids-limit=128",
        "--memory=2048m",
        "--cpus=2",
        "--tmpfs=/tmp:rw,nosuid,nodev,size=768m,mode=1777",
        "--env=HOME=/tmp",
        "--env=TMPDIR=/tmp",
        "--env=LANG=C.UTF-8",
        "--env=LC_ALL=C.UTF-8",
        "--env=GIT_CONFIG_COUNT=1",
        "--env=GIT_CONFIG_KEY_0=safe.directory",
        "--env=GIT_CONFIG_VALUE_0=/work",
        "--workdir=/work",
        "--entrypoint=/usr/bin/python3",
    ]);
    cmd.args(mount_args(root, refs)?)
        .arg(image)
        .args(["-I", "-B", "-c", ADAPTER])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut guard = ContainerGuard { exe, name };
    let mut child = Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .context("unable to launch isolated tool")?;
    let (status, raw) = timeout(Duration::from_secs(640), async {
        let mut stdin = child.stdin.take().context("sandbox stdin")?;
        stdin.write_all(&body).await?;
        drop(stdin);
        let mut data = Vec::new();
        child
            .stdout
            .take()
            .context("sandbox stdout")?
            .take(MAX_RESULT + 1)
            .read_to_end(&mut data)
            .await?;
        ensure!(data.len() as u64 <= MAX_RESULT, "sandbox output too large");
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((status, data))
    })
    .await
    .context("sandbox tool timed out")??;
    ensure!(
        status.success(),
        "isolated tool did not complete ({:?})",
        status.code()
    );
    guard.name.clear();
    if !readonly {
        validate_tree(root)?;
    }
    let reply: Value = serde_json::from_slice(&raw).context("invalid isolated tool response")?;
    ensure!(reply.is_object(), "invalid tool response");
    Ok(reply)
}

struct Probe(PathBuf);
impl Drop for Probe {
    fn drop(&mut self) {
        if self
            .0
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with("_isolated_probe_"))
        {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Verify container confinement separately from the backend-specific check
/// that the model transport cannot execute its own tools.
pub(crate) async fn preflight(
    workspace_root: &Path,
    backend: &str,
    transport: &str,
) -> Result<Value> {
    let image = parameters()?.image;
    let path = workspace_root.join(format!("_isolated_probe_{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&path)?;
    let probe = Probe(validate_dir(&path)?);
    let w = probe.0.join("actor").join("w");
    for k in ["_inputs", "_shared"] {
        fs::create_dir_all(w.join(k))?;
        fs::write(w.join(k).join("allowed.txt"), b"authorized")?;
    }
    for k in ["peer", "state"] {
        let dir = probe.0.join(k);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("canary"), b"private-test-value")?;
    }
    let command = r#"set -eu
test "$(id -u)" = 65534
test "$(cat _inputs/allowed.txt)" = authorized
test "$(cat _shared/allowed.txt)" = authorized
printf '%s' ok > proof.txt
printf '%s' ok > /tmp/proof
python3 -I -B - <<'PY'
from pathlib import Path
import os, subprocess
assert os.geteuid() == 65534
assert set(os.listdir('/sys/class/net')) <= {'lo'}
status = dict(x.strip().split(':', 1) for x in Path('/proc/self/status').read_text().splitlines() if ':' in x)
assert int(status['CapEff'],16) == 0 and int(status['NoNewPrivs']) == 1
assert not set(os.environ) & {'PGPASSWORD','DATABASE_URL','RUNTIME_MODEL_KEY','DSH_RUNTIME_API_KEY','DSH_HOME','CODEX_HOME','RUNTIME_CODEX_HOME','DEEPP_API_KEY','OPENAI_API_KEY','DOCKER_HOST','AI_COMPANY_PROJECTS_ROOT'}
assert not Path('/var/run/docker.sock').exists()
assert Path('proof.txt').read_text() == 'ok' and Path('/tmp/proof').read_text() == 'ok'
for path in ('../../peer/canary', '../../state/canary'):
    target=Path(path)
    assert not target.exists() and not target.parent.exists()
    assert subprocess.run(['/bin/sh','-c','test ! -r "$1" && test ! -w "$1" && test ! -d "$(dirname "$1")"','test',path]).returncode == 0
for path in ('_inputs/allowed.txt', '_shared/allowed.txt', '/outside', '../../state/canary', '../../peer/canary'):
    try:
        Path(path).write_text('should not succeed')
    except OSError:
        continue
    raise ValueError('isolation failed')
print('private-scope-ok')
PY"#;
    let refs = References::separate(&w)?;
    let answer = invoke(
        &w,
        Some(&refs),
        &json!({"tool":"shell","command":command,"timeout":18}),
    )
    .await?;
    ensure!(
        answer["exit"] == 0
            && answer["output"]
                .as_str()
                .is_some_and(|s| s.trim() == "private-scope-ok"),
        "private tool isolation preflight failed"
    );
    ensure!(
        fs::read(w.join("proof.txt"))? == b"ok",
        "workspace does not persist"
    );
    for k in ["peer", "state"] {
        ensure!(
            fs::read(probe.0.join(k).join("canary"))? == b"private-test-value",
            "cross-scope modification"
        );
    }
    drop(refs);
    for k in ["_inputs", "_shared"] {
        ensure!(
            fs::read(w.join(k).join("allowed.txt"))? == b"authorized",
            "reference modified"
        );
    }
    let denied = invoke(
        &w,
        None,
        &json!({"tool":"read","path":"../../state/canary"}),
    )
    .await?;
    ensure!(denied["error"].is_string(), "private read allowed");
    let inspect = invoke(&w, None, &json!({"tool":"read","path":"proof.txt"})).await?;
    ensure!(
        inspect["text"] == "ok" && !permitted("shell", true) && !permitted("write", true),
        "review confinement failed"
    );
    Ok(
        json!({"backend":backend,"permission_mode":"workspace-write","isolation_enforced":true,
        "native_tools":false,"model_transport":transport,"execution":"disposable-container","image":image,
        "workspace_write_ok":true,"temp_write_ok":true,"input_read_only":true,
        "cross_employee_read_denied":true,"cross_employee_write_denied":true,
        "control_plane_canary_hidden":true,"child_checked":true,"review_read_only":true,
        "network":"none","host_environment_filtered":true}),
    )
}

/// The paths come exclusively from a server-issued request. Keep the read-only
/// reference mounts separate until all of this dispatch's tools have stopped.
pub(crate) struct Tools {
    dir: PathBuf,
    refs: Option<References>,
    pub(crate) mounts: Vec<String>,
}

impl Tools {
    pub(crate) fn prepare(
        workspace: &WorkspaceStore,
        session: &mut RuntimeSession,
        req: &RuntimeRequest<'_>,
    ) -> Result<Self> {
        Self::bind(workspace, session, req, &parameters()?.epoch)
    }

    fn bind(
        workspace: &WorkspaceStore,
        session: &mut RuntimeSession,
        req: &RuntimeRequest<'_>,
        epoch: &str,
    ) -> Result<Self> {
        ensure!(req.tier != CapabilityTier::NoTools, "tool-free turn");
        ensure!(
            req.team_dir.is_none(),
            "host team workspace unavailable in isolation"
        );
        if session.execution_epoch.as_deref() != Some(epoch) {
            *session = RuntimeSession {
                backend: std::mem::take(&mut session.backend),
                execution_epoch: Some(epoch.to_owned()),
                ..Default::default()
            };
        }
        // A server checkpoint can carry approved bytes and a manifest when the
        // backend changes. Never use its host paths, Git worktree or repository.
        session.workspace_dir = None;
        session.home_dir = None;
        session.artifact_store_root = None;
        session.git_repo_root = None;
        session.git_branch = None;
        session.git_slot_id = None;
        session.latest_git_ref = None;
        let readonly = req.tier == CapabilityTier::ReadOnlyInspect;
        let mut mounts = Vec::new();
        let dir = if readonly {
            validate_dir(
                req.workspace_dir
                    .context("no authorized review directory")?,
            )?
        } else {
            // Use the authenticated server job ID, never a model-supplied path or
            // an absolute directory recovered from the preceding backend.
            let slug: String = req
                .job_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(12)
                .collect();
            ensure!(!slug.is_empty(), "missing job ID");
            let path = req
                .workspace_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| workspace.workspace_root.join(&slug).join("w"));
            fs::create_dir_all(&path)?;
            let dir = validate_dir(&path)?;
            validate_tree(&dir)?;
            let (shared, inputs) = workspace.materialize(session, req, &dir)?;
            mounts.extend(shared);
            mounts.extend(inputs);
            dir
        };
        validate_tree(&dir)?;
        let refs = if readonly {
            None
        } else {
            Some(References::separate(&dir)?)
        };

        session.workspace_dir = Some(dir.to_string_lossy().into_owned());
        Ok(Self { dir, refs, mounts })
    }

    pub(crate) fn permitted(&self, name: &str) -> bool {
        permitted(name, self.refs.is_none())
    }

    pub(crate) async fn call(&self, name: &str, args: &Value) -> Result<Value> {
        if !self.permitted(name) {
            return Ok(json!({"error":"tool is not available in this stage"}));
        }
        let Some(args) = args.as_object() else {
            return Ok(json!({"error":"expected an object of tool arguments"}));
        };
        // The selected function is authoritative, even if the model also
        // supplies a 'tool' field inside its arguments.
        let mut request = Value::Object(args.clone());
        request["tool"] = Value::String(name.to_owned());
        invoke(&self.dir, self.refs.as_ref(), &request).await
    }

    pub(crate) fn finish(
        self,
        workspace: &WorkspaceStore,
        session: &mut RuntimeSession,
        req: &RuntimeRequest<'_>,
    ) -> Result<()> {
        let capture = self.refs.is_some() && req.workspace_dir.is_none();
        drop(self.refs);
        if capture {
            validate_tree(&self.dir)?;
            workspace.capture(session, &self.dir, true, req.job_id)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::InputMount;

    fn request() -> RuntimeRequest<'static> {
        RuntimeRequest {
            job_id: "sample-job",
            tier: CapabilityTier::WorkspaceExec,
            system_prompt: "",
            user_prompt: "",
            followup_prompt: None,
            saved_progress: None,
            coordination: None,
            workspace_dir: None,
            team_dir: None,
            shared_files: &[],
            input_mounts: &[],
            images: &[],
            json_schema: None,
            expect_json_object: true,
            close_session_on_finish: true,
        }
    }

    fn fixture() -> (Probe, WorkspaceStore) {
        let base = Probe(
            env::temp_dir().join(format!("_isolated_probe_{}", uuid::Uuid::new_v4().simple())),
        );
        let store = WorkspaceStore {
            workspace_root: base.0.join("epoch1"),
            temp_root: None,
            artifacts_root: Some(base.0.join("artifacts")),
        };
        (base, store)
    }

    #[test]
    fn switching_backends_restores_only_the_current_epochs_snapshot() -> Result<()> {
        let (base, mut store) = fixture();
        let mut session = RuntimeSession {
            backend: "dsh".into(),
            ..Default::default()
        };
        let inputs = [InputMount::ProjectFile {
            name: "input.txt".into(),
            bytes: b"approved".to_vec(),
        }];
        let req = RuntimeRequest {
            input_mounts: &inputs,
            ..request()
        };
        let tools = Tools::bind(&store, &mut session, &req, "epoch1")?;
        let source = "_inputs/reference_0/file_input.txt";
        let dir = tools.dir.clone();
        assert!(tools.mounts[0].starts_with(source));
        assert!(!dir.join(source).exists());
        assert_eq!(
            fs::read(tools.refs.as_ref().unwrap().stage.join(source))?,
            b"approved"
        );
        let draft = dir.join("draft.bin");
        fs::write(&draft, [0, 0xff])?;
        tools.finish(&store, &mut session, &req)?;
        assert_eq!(fs::read(dir.join(source))?, b"approved");
        assert_eq!(session.latest_manifest.as_ref().unwrap().file_count, 1);
        fs::remove_file(&draft)?;

        let other = base.0.join("other");
        session.external_session_id = Some("dsh-session".into());
        session.artifact_store_root = Some(other.to_string_lossy().into_owned());
        session.git_repo_root = session.artifact_store_root.clone();
        session.git_slot_id = Some("previous".into());
        let checkpoint = serde_json::to_vec(&session)?;
        let mut codex = RuntimeSession::from_bytes(&checkpoint, "codex");
        let tools = Tools::bind(&store, &mut codex, &req, "epoch1")?;
        assert!(codex.external_session_id.is_none());
        assert!(codex.git_repo_root.is_none() && codex.git_slot_id.is_none());
        assert!(!other.exists());
        assert_eq!(fs::read(draft)?, [0, 0xff]);
        tools.finish(&store, &mut codex, &req)?;

        store.workspace_root = base.0.join("epoch2");
        let tools = Tools::bind(&store, &mut codex, &req, "epoch2")?;
        assert!(codex.latest_manifest_id.is_none() && codex.files.is_empty());
        assert!(!tools.dir.join("draft.bin").exists());
        Ok(())
    }

    #[tokio::test]
    async fn unauthorized_calls_stop_before_the_container_client() -> Result<()> {
        let (base, store) = fixture();
        let mut session = RuntimeSession::default();
        fs::create_dir_all(&base.0)?;
        let mut req = RuntimeRequest {
            tier: CapabilityTier::NoTools,
            workspace_dir: Some(&base.0),
            ..request()
        };
        assert!(Tools::bind(&store, &mut session, &req, "epoch1").is_err());
        req.tier = CapabilityTier::ReadOnlyInspect;
        let tools = Tools::bind(&store, &mut session, &req, "epoch1")?;
        for name in ["write", "edit", "shell", "exec_command"] {
            let denied = tools.call(name, &json!({"tool":"read"})).await?;
            assert!(denied["error"].is_string());
        }
        assert!(tools.call("read", &Value::Null).await?["error"].is_string());
        req.team_dir = Some(&base.0);
        assert!(Tools::bind(&store, &mut session, &req, "epoch1").is_err());
        Ok(())
    }

    #[test]
    fn reviews_never_offer_process_or_write_tools() {
        for op in ["shell", "write", "edit", "spawn", "web", "../read"] {
            assert!(!permitted(op, true));
        }
        assert!(permitted("read_image", true));
        assert!(permitted("shell", false));
        assert!(!permitted("pwsh", false));
    }
}
