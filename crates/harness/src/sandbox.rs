//! One disposable container per call. Only validated text snapshots cross
//! stdin/stdout. No host directory, environment or Docker socket is mounted.
use super::{tools::valid_files, Files};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

struct Container(String);
impl Drop for Container {
    fn drop(&mut self) {
        // Also stop detached work when the caller drops the future.
        if !self.0.is_empty() {
            let name = std::mem::take(&mut self.0);
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = std::process::Command::new("docker")
                    .args(["rm", "-f", &name])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            });
        }
    }
}

#[derive(Deserialize)]
struct Reply {
    files: Files,
    exit: i32,
    output: String,
    truncated: bool,
}

pub async fn run(
    files: &mut Files,
    image: &str,
    name: &str,
    command: &str,
) -> Result<Value, &'static str> {
    let mut guard = Container(format!("ai-work-{}", uuid::Uuid::new_v4().simple()));
    let mut child = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--pull=never",
            "-i",
            "--name",
            &guard.0,
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--user=65534:65534",
            "--pids-limit=48",
            "--memory=256m",
            "--cpus=1",
            "--tmpfs=/work:rw,nosuid,nodev,size=16m,mode=1777",
            "--tmpfs=/tmp:rw,nosuid,nodev,size=16m,mode=1777",
            "--workdir=/work",
            "--entrypoint=python3",
            image,
            "-I",
            "-B",
            "-c",
            include_str!("worker.py"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "sandbox unavailable")?;
    let input = serde_json::to_vec(&json!({"files":files,"tool":name,"command":command}))
        .map_err(|_| "invalid workspace")?;
    let mut data = Vec::new();
    let result = timeout(Duration::from_secs(35), async {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&input).await?;
        drop(stdin);
        child
            .stdout
            .take()
            .unwrap()
            .take(14 * 1024 * 1024)
            .read_to_end(&mut data)
            .await?;
        child.wait().await
    })
    .await
    .map_err(|_| "sandbox timeout")?
    .map_err(|_| "sandbox I/O error")?;
    if !result.success() {
        return Err("sandbox failed or output files exceeded limits");
    }
    guard.0.clear();
    let reply: Reply = serde_json::from_slice(&data).map_err(|_| "invalid sandbox response")?;
    if !valid_files(&reply.files) || reply.output.len() > 131072 {
        return Err("invalid sandbox output");
    }
    *files = reply.files;
    Ok(json!({"exit":reply.exit,"output":reply.output,"truncated":reply.truncated}))
}
