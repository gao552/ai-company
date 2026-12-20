//! Isolated Git export. The caller supplies a validated per-job directory
//! and a private, empty output directory, never paths selected by a tool.
use super::*;
use crate::artifact_store::{normalize_rel_path, validate_rel_path_str};
use sha2::{Digest, Sha256};

const EXPORT: &str = include_str!("git_export.py");
const MAX_BYTES: u64 = 512 << 20;
const MAX_FILES: usize = 32_768;

fn request_body(repo: &str, commit: &str) -> Result<Vec<u8>> {
    ensure!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "a full Git SHA-1 is required"
    );
    if repo != "." {
        ensure!(
            validate_rel_path_str(repo)? == repo
                && !repo.contains(':')
                && !repo.chars().any(char::is_control)
                && repo.split('/').all(|name| !name.ends_with([' ', '.'])
                    && !matches!(
                        name.to_ascii_lowercase().as_str(),
                        ".git" | "_inputs" | "_shared" | "_tmp"
                    )),
            "invalid repository scope"
        );
    }
    Ok(serde_json::to_vec(
        &json!({"repo":repo,"commit":commit.to_ascii_lowercase()}),
    )?)
}

// The container reports a digest of all paths, lengths and content digests.
// Compare the actual host-visible files, including binary data, before publishing.
fn verify_export(root: &Path, commit: &str, receipt: &Value) -> Result<()> {
    ensure!(
        receipt["commit"] == commit.to_ascii_lowercase(),
        "wrong commit"
    );
    let mut entries = std::collections::BTreeMap::new();
    let mut total = 0u64;
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for item in fs::read_dir(dir)? {
            let path = item?.path();
            let meta = fs::symlink_metadata(&path)?;
            check_entry(&meta)?;
            let name = normalize_rel_path(path.strip_prefix(root)?)?;
            if meta.is_dir() {
                dirs.push(path);
                continue;
            }
            total = total
                .checked_add(meta.len())
                .context("export size overflow")?;
            ensure!(
                total <= MAX_BYTES && entries.len() < MAX_FILES,
                "Git export too large"
            );
            let mut digest = Sha256::new();
            let copied = std::io::copy(&mut fs::File::open(&path)?, &mut digest)?;
            ensure!(copied == meta.len(), "file changed during export");
            ensure!(
                entries.insert(name, (copied, digest.finalize())).is_none(),
                "duplicate Git path"
            );
        }
    }
    ensure!(
        !entries.is_empty()
            && receipt["files"].as_u64() == Some(entries.len() as u64)
            && receipt["bytes"].as_u64() == Some(total),
        "incomplete Git export"
    );
    let mut hash = Sha256::new();
    for (name, (size, digest)) in entries {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(size.to_be_bytes());
        hash.update(digest);
    }
    ensure!(
        receipt["digest"] == format!("{:x}", hash.finalize()),
        "Git export digest mismatch"
    );
    Ok(())
}

/// Export one immutable commit using only the offline tool image. Repository
/// names and revision IDs are JSON data on stdin, never host command arguments.
pub async fn export_commit(
    workspace: &Path,
    repo: &str,
    commit: &str,
    destination: &Path,
) -> Result<()> {
    let body = request_body(repo, commit)?;
    let Parameters { exe, image, .. } = parameters()?;
    let workspace = validate_dir(workspace)?;
    let destination = validate_dir(destination)?;
    win_acl::ensure_disjoint_dirs(&workspace, &destination)?;
    ensure!(
        fs::read_dir(&destination)?.next().is_none(),
        "export destination must be empty"
    );
    let mounts = mount_args(&workspace, None)?;
    let staging = destination.join(format!(
        "_isolated_probe_git_{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir(&staging)?;
    let guard_dir = Probe(validate_dir(&staging)?);
    let staging = guard_dir.0.join("payload");
    fs::create_dir(&staging)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Only the inner bind target is writable by the unprivileged guest.
        // Its host-side parent stays private to the service account.
        fs::set_permissions(&guard_dir.0, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o777))?;
    }
    let mut cmd = client(&exe);
    let name = format!("company-git-export-{}", uuid::Uuid::new_v4().simple());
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
        "--pids-limit=32",
        "--memory=2048m",
        "--cpus=2",
        "--tmpfs=/tmp:rw,nosuid,nodev,noexec,size=768m,mode=1777",
        "--workdir=/tmp",
        "--entrypoint=/usr/bin/python3",
    ])
    .args(mounts)
    .arg("--mount")
    .arg(format!(
        "type=bind,source={},target=/export",
        staging.display()
    ))
    .arg(image)
    .args(["-I", "-B", "-c", EXPORT])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped());
    let mut guard = ContainerGuard { exe, name };
    let mut child = Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .context("unable to launch Git export")?;
    let receipt = timeout(Duration::from_secs(180), async {
        let mut stdin = child.stdin.take().context("export stdin unavailable")?;
        stdin.write_all(&body).await?;
        drop(stdin);
        let mut raw = Vec::new();
        child
            .stdout
            .take()
            .context("export stdout unavailable")?
            .take(1025)
            .read_to_end(&mut raw)
            .await?;
        ensure!(raw.len() <= 1024, "invalid Git export response");
        let status = child.wait().await?;
        ensure!(status.success(), "isolated Git verification failed");
        guard.name.clear();
        serde_json::from_slice::<Value>(&raw).context("invalid Git export receipt")
    })
    .await
    .context("Git export timed out")??;
    verify_export(&staging, commit, &receipt)?;
    // The caller never consumes a destination unless this function succeeds.
    for item in fs::read_dir(&staging)? {
        let item = item?;
        let target = destination.join(item.file_name());
        ensure!(!target.try_exists()?, "output already exists");
        fs::rename(item.path(), target)?;
    }
    drop(guard_dir);
    // Check the final path as well. A failed or incomplete move is never a receipt.
    verify_export(&destination, commit, &receipt)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> Result<Probe> {
        let p = env::temp_dir().join(format!(
            "_isolated_probe_git_case_{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir(&p)?;
        Ok(Probe(p))
    }

    // Only generates new disposable repositories for this test suite.
    fn git(dir: &Path, args: &[&str]) -> Result<String> {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(dir).env_clear();
        for key in [
            "SystemRoot",
            "WINDIR",
            "TEMP",
            "TMP",
            "PATH",
            "SystemDrive",
            "PATHEXT",
        ] {
            if let Some(val) = env::var_os(key) {
                cmd.env(key, val);
            }
        }
        let output = cmd
            .env("HOME", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=unused",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "creating disposable Git fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn init(dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        git(dir, &["init", "-q", "-b", "main"])?;
        Ok(())
    }

    fn record(dir: &Path) -> Result<String> {
        git(dir, &["commit", "-qm", "test", "--allow-empty"])?;
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn export_parameters_and_incomplete_receipts_fail_closed() -> Result<()> {
        let oid = "a".repeat(40);
        for path in [
            "",
            "..",
            "./repo",
            "../repo",
            "/work",
            "C:/work",
            "repo\\.git",
            "_inputs/ref",
            "x/_shared",
            ".git",
            "_tmp/stage",
        ] {
            assert!(request_body(path, &oid).is_err(), "accepted {path}");
        }
        for bad in [
            "HEAD",
            "deadbeef",
            "--all",
            "../refs/heads/main",
            "not a sha1",
        ] {
            assert!(request_body(".", bad).is_err());
        }
        let dir = temp()?;
        assert!(verify_export(&dir.0, &oid, &json!({})).is_err());
        fs::write(dir.0.join("file"), [1, 2, 3])?;
        assert!(verify_export(
            &dir.0,
            &oid,
            &json!({"commit":oid,"files":1,"bytes":3,"digest":"invalid"})
        )
        .is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the pinned local isolation image"]
    async fn docker_exports_exact_loose_and_packed_commits() -> Result<()> {
        let root = temp()?;
        let ws = root.0.join("work");
        let repo = ws.join("nested");
        init(&repo)?;
        let file = repo.join("二进制.bin");
        let payload = [0, 255, 13, 10, 0, 18];
        fs::write(&file, payload)?;
        fs::write(repo.join(".gitattributes"), "*.bin export-ignore\n")?;
        git(&repo, &["add", "."])?;
        let first = record(&repo)?;
        fs::write(&file, b"moved branch")?;
        git(&repo, &["add", "."])?;
        let second = record(&repo)?;
        fs::write(&file, b"local edits")?;
        fs::write(repo.join("untracked"), "local")?;
        for packed in [false, true] {
            let out = root.0.join(if packed { "packed" } else { "loose" });
            fs::create_dir(&out)?;
            if packed {
                git(&repo, &["repack", "-ad"])?;
                git(&repo, &["prune-packed"])?;
            }
            let config = repo.join(".git/config");
            let original = fs::read(&config)?;
            fs::write(&config, "[invalid-config\n")?;
            let replacements = repo.join(".git/refs/replace");
            fs::create_dir_all(&replacements)?;
            fs::write(replacements.join(&first), format!("{second}\n"))?;
            export_commit(&ws, "nested", &first, &out).await?;
            assert_eq!(fs::read(out.join("二进制.bin"))?, payload);
            assert!(out.join(".gitattributes").is_file());
            assert!(!out.join(".git").exists() && !out.join("untracked").exists());
            assert_eq!(fs::read(&file)?, b"local edits");
            assert!(export_commit(&ws, "nested", &first, &out).await.is_err());
            fs::write(config, original)?;
            fs::remove_file(replacements.join(&first))?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the pinned local isolation image"]
    async fn docker_refuses_forged_objects_external_paths_and_non_regular_trees() -> Result<()> {
        let root = temp()?;
        let ws = root.0.join("work");
        let out = root.0.join("out");
        fs::create_dir(&out)?;
        init(&ws)?;
        let empty = record(&ws)?;
        fs::write(ws.join("item"), "hello")?;
        fs::write(ws.join("other"), "other")?;
        git(&ws, &["add", "."])?;
        let regular = record(&ws)?;
        let blob = git(&ws, &["rev-parse", "HEAD:item"])?;
        let other = git(&ws, &["rev-parse", "HEAD:other"])?;
        git(
            &ws,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{blob},link"),
            ],
        )?;
        let link = record(&ws)?;
        git(&ws, &["update-index", "--force-remove", "link"])?;
        git(
            &ws,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{regular},submodule"),
            ],
        )?;
        let submodule = record(&ws)?;
        git(&ws, &["update-index", "--force-remove", "submodule"])?;
        git(
            &ws,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},_inputs/unauthorized"),
            ],
        )?;
        let forbidden = record(&ws)?;
        let clean = root.0.join("positive-control");
        fs::create_dir(&clean)?;
        export_commit(&ws, ".", &regular.to_ascii_uppercase(), &clean).await?;
        assert_eq!(fs::read(clean.join("item"))?, b"hello");
        assert!(!clean.join("_inputs").exists());
        assert!(export_commit(&ws, ".", &regular, &ws).await.is_err());
        for invalid in [
            &empty,
            &link,
            &submodule,
            &forbidden,
            &blob,
            &"0".repeat(40),
        ] {
            assert!(export_commit(&ws, ".", invalid, &out).await.is_err());
            assert!(fs::read_dir(&out)?.next().is_none());
        }
        let objects = ws.join(".git/objects");
        let alt = objects.join("info/alternates");
        fs::write(&alt, "/outside/objects\n")?;
        assert!(export_commit(&ws, ".", &regular, &out).await.is_err());
        fs::remove_file(alt)?;
        let path = |id: &str| objects.join(&id[..2]).join(&id[2..]);
        fs::remove_file(path(&blob))?;
        fs::copy(path(&other), path(&blob))?;
        assert!(export_commit(&ws, ".", &regular, &out).await.is_err());
        assert!(fs::read_dir(&out)?.next().is_none());
        Ok(())
    }
}
