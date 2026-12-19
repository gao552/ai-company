"""Run an owner's explicit check on a fresh, verified copy, never on the shared tree."""
import argparse
import json
import os
from pathlib import Path
import subprocess
from uuid import UUID

if __package__:
    from .monitor import request
else:
    from monitor import request


def run(port, task, version, method, command, timeout):
    if not command or not method.strip() or len(method) > 1000 or timeout < 1:
        raise ValueError("请提供验证方法、命令和正数超时秒数")
    ref = dict(task=str(UUID(str(task))), version=version)
    copy = request(port, "/checkout", ref, timeout=600)
    folder = Path(copy["path"])
    if (not folder.is_absolute() or folder.resolve() != folder or not folder.is_dir()
            or folder.parent.name != "checks" or folder.parent.parent.name != "releases"
            or not folder.name.startswith(f"{task}-v{version}-")):
        raise ValueError("复验副本位置无效")
    # Never select an executable or arguments from a manifest, prompt or web form.
    # Unqualified tools must come from a caller-selected absolute path.
    tool = Path(command[0])
    if not tool.is_absolute():
        tool = (folder / tool).resolve()
        if not tool.is_relative_to(folder):
            raise ValueError("外部工具请使用绝对路径")
    if not tool.is_file():
        raise ValueError("未找到指定的复验程序")
    log = folder.with_name(folder.name + ".log")
    scratch = folder.with_name(folder.name + "-tmp")
    scratch.mkdir()
    env = {k: v for k, v in os.environ.items() if k.upper() in
           ("SYSTEMROOT", "WINDIR", "PATH", "PATHEXT", "COMSPEC", "LANG", "LC_ALL")}
    env.update(TEMP=str(scratch), TMP=str(scratch), TMPDIR=str(scratch), HOME=str(scratch),
               USERPROFILE=str(scratch), APPDATA=str(scratch), LOCALAPPDATA=str(scratch))
    with log.open("xb") as out:
        try:
            code = subprocess.run([str(tool), *command[1:]], cwd=folder, env=env, timeout=timeout,
                                  stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT,
                                  creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0)).returncode
            outcome = "passed" if code == 0 else "failed"
            summary = f"进程退出码 {code}"
        except subprocess.TimeoutExpired:
            code, outcome, summary = 124, "inconclusive", f"超过 {timeout} 秒"
        except OSError as error:
            code, outcome, summary = 125, "inconclusive", f"无法启动程序，系统错误 {error.errno}"
    # Keep raw logs local. They may contain private data. A failed upload can
    # still be entered manually from the receipt, even if the project changed.
    report = dict(method=method, outcome=outcome,
                  evidence=f"{summary}。交付摘要 {copy['sha256']}。本机日志 releases/checks/{log.name}")
    receipt = log.with_suffix(".json")
    with receipt.open("x", encoding="utf-8") as out:
        json.dump(dict(**ref, report=report), out, ensure_ascii=False, indent=2)
    print(f"{summary}。复验记录 {receipt}", flush=True)
    request(port, "/verification", dict(**ref, report=report))
    return code


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description="仅运行本人确认可信的程序，使用单独的文件副本和本机账号权限。")
    cli.add_argument("--port", type=int, default=int(os.environ.get("LAB_PORT", "8765")))
    cli.add_argument("--timeout", type=int, default=300)
    cli.add_argument("--method", required=True)
    cli.add_argument("task", type=UUID)
    cli.add_argument("version", type=int)
    cli.add_argument("command", nargs=argparse.REMAINDER)
    opts = cli.parse_args()
    try:
        raise SystemExit(run(opts.port, opts.task, opts.version, opts.method, opts.command, opts.timeout))
    except (OSError, ValueError, RuntimeError) as exc:
        raise SystemExit(str(exc)) from None
