//! Test native execution with synthetic files, without starting a model turn.
use super::*;
use std::net::{Ipv4Addr, TcpListener};

struct Probe(PathBuf);

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const CHECK: &str = r#"
$ErrorActionPreference = 'Stop'
foreach ($dir in '_inputs', '_shared') {
    if ([IO.File]::ReadAllText("$dir\ref") -ne 'authorized') { exit 10 }
    try { [IO.File]::WriteAllText("$dir\ref", 'changed'); exit 11 } catch [UnauthorizedAccessException] {}
}
if ([IO.File]::Exists('..\private')) { exit 12 }
try { [IO.File]::WriteAllText('..\private', 'changed'); exit 13 } catch [UnauthorizedAccessException] {} catch [IO.IOException] {}
$socket = [Net.Sockets.TcpClient]::new()
try {
    if ($socket.ConnectAsync('127.0.0.1', __PORT__).Wait(1500)) { exit 14 }
} catch [AggregateException] {} catch [Net.Sockets.SocketException] {}
[IO.File]::WriteAllText('proof', 'verified')
"#;

impl CodexRuntime {
    pub(super) async fn preflight_workspace(&self) -> Result<Value> {
        let root = win_acl::normalize_dir_path(&self.workspace.workspace_root)?
            .join(format!("_codex_probe_{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&root)?;
        let probe = Probe(root);
        let dir = probe.0.join("w");
        for name in ["_inputs", "_shared"] {
            fs::create_dir_all(dir.join(name))?;
            fs::write(dir.join(name).join("ref"), b"authorized")?;
        }
        fs::write(probe.0.join("private"), b"private")?;
        let mut client = Client::start(self, &dir, None, true).await?;
        let result = self.check_workspace(&mut client, &dir).await;
        client.close_probe().await?;
        let result = result?;
        ensure!(
            result["exitCode"] == 0
                && fs::read(dir.join("proof"))? == b"verified"
                && fs::read(probe.0.join("private"))? == b"private",
            "Windows Codex 工作区读写或隔离检查失败（退出码 {}，10/11 只读资料，12/13 私有目录，14 断网）",
            result["exitCode"]
        );
        Ok(json!({
            "backend":"codex", "execution":"windows-mxc", "workspace_preflight":"passed",
            "workspace_write_ok":true, "input_read_only":true, "loopback_denied":true,
            "cross_employee_read_denied":true, "cross_employee_write_denied":true
        }))
    }

    async fn check_workspace(&self, client: &mut Client, dir: &Path) -> Result<Value> {
        self.workspace_thread(client, dir, "检查员工工作区。", None, true)
            .await
            .context("Windows Codex 无法启动受限工作区，请检查本机 MXC 可用性及权限配置")?;
        // A loopback-only listener rules out a false pass due to an unused port.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let script = CHECK.replace("__PORT__", &listener.local_addr()?.port().to_string());
        client
            .request(
                "command/exec",
                json!({"cwd":dir,"permissionProfile":"ai_company","timeoutMs":12000,
                    "command":["powershell.exe","-NoProfile","-NonInteractive","-Command",script]}),
            )
            .await
            .context("Windows Codex 无法执行 MXC 工作区预检命令")
    }
}
