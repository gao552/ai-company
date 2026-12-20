"""One empty, tool-free company Codex thread per decision. No host tools."""

import base64
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import threading
import time
import tomllib

MODEL, EFFORT = "gpt-6.1-terra", "ultra"
IMAGE = "sha256:c3d0fa9a63ec72b4313097c07b27f0ebf3341696564325fe9c5d0eedccaa0179"


def save(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".part")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(path)


def digest(blob):
    return hashlib.sha256(blob).hexdigest()


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def launch(root):
    home = Path(os.environ["LOCALAPPDATA"]) / "AICompany/codex/official-astra"
    cfg = tomllib.loads((home / "config.toml").read_text(encoding="utf-8"))
    if cfg.get("model_provider") != "openai" or "openai" in cfg.get("model_providers", {}):
        raise RuntimeError("Expected the dedicated company OpenAI client")
    if home.resolve() == (Path.home() / ".codex").resolve():
        raise RuntimeError("Personal home not allowed")
    exe = shutil.which("codex.exe")
    if not exe:
        raise FileNotFoundError("codex.exe")
    args = [exe, "app-server", "--stdio"]
    for x in (
        "project_root_markers=[]",
        "features.hooks=false",
        "features.apps=false",
        "features.plugins=false",
        "features.memories=false",
        "features.multi_agent=false",
        "features.multi_agent_v2=false",
        "web_search=disabled",
        "check_for_update_on_startup=false",
        f'model="{MODEL}"',
        f'model_reasoning_effort="{EFFORT}"',
    ):
        args.extend(["-c", x])
    keys = (
        "PATH PATHEXT USERPROFILE USERNAME LOCALAPPDATA APPDATA PROGRAMDATA PROGRAMFILES "
        "PROGRAMFILES(X86) SYSTEMROOT WINDIR COMSPEC SYSTEMDRIVE HOME LANG LC_ALL TERM TMP TEMP "
        "TMPDIR HTTP_PROXY HTTPS_PROXY NO_PROXY ALL_PROXY SSL_CERT_FILE SSL_CERT_DIR"
    ).split()
    env = {k: os.environ[k] for k in keys if k in os.environ}
    env["CODEX_HOME"] = str(home)
    control = root / "control"
    control.mkdir(exist_ok=True, parents=True)
    return subprocess.Popen(
        args,
        cwd=control,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )


def invoke(root, tag, system, prompt, images=(), *, timeout=1200):
    """Reuse only a completed request with the same visible input. Charge failed attempts separately."""
    folder = root / "calls" / tag
    payload = {
        "model": MODEL,
        "effort": EFFORT,
        "system": system,
        "prompt": prompt,
        "images": [digest(p.read_bytes()) for p in images],
    }
    request, output = folder / "request.json", folder / "result.json"
    if request.exists() and read(request) != payload:
        raise RuntimeError(f"Changed trial inputs for {tag}. Use a new experiment directory.")
    if output.exists():
        return read(output)["answer"]
    save(request, payload)
    begin = time.monotonic()
    stat = {
        "tag": tag,
        "started": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "usage": None,
        "model": MODEL,
        "effort": EFFORT,
    }
    num = len(list(folder.glob("attempt-*.json"))) + 1
    logfile = folder / f"attempt-{num}.json"
    save(logfile, stat)
    print(time.strftime("%H:%M:%S"), "start", tag, num, flush=True)
    proc = launch(root)
    timer = threading.Timer(timeout, proc.kill)
    timer.daemon = True
    timer.start()

    def send(**msg):
        proc.stdin.write(json.dumps(msg, ensure_ascii=False).encode() + b"\n")
        proc.stdin.flush()

    def receive():
        line = proc.stdout.readline(32 * 1024 * 1024)
        if not line.endswith(b"\n"):
            raise RuntimeError("company client stopped or timed out")
        msg = json.loads(line)
        if "id" in msg and "method" in msg:
            raise RuntimeError("client requested an operation")
        if msg.get("method") in ("model/rerouted", "model/reroute", "thread/modelRerouted"):
            raise RuntimeError("model rerouted")
        return msg

    def rpc(i, method, params):
        send(id=i, method=method, params=params)
        while True:
            m = receive()
            if m.get("id") == i:
                if "result" not in m:
                    raise RuntimeError(f"{method} {str(m.get('error',{}).get('message',''))[:220]}")
                return m["result"]

    try:
        rpc(
            1,
            "initialize",
            {
                "clientInfo": {"name": "ai_company", "version": "0.1.0"},
                "capabilities": {"experimentalApi": True},
            },
        )
        send(method="initialized", params={})
        th = rpc(
            2,
            "thread/start",
            {
                "ephemeral": True,
                "isolatedDynamicTools": True,
                "environments": [],
                "dynamicTools": [],
                "model": MODEL,
                "baseInstructions": "你是公司员工。依据本次任务和已给材料工作。仅返回本次要求的内容。没有宿主或网络工具。"
                "只制作原创作品，不创作音乐、旋律、节奏伴奏或已有曲目。不得调用其他模型。",
                "developerInstructions": system,
            },
        )
        sandbox = th.get("sandbox", {})
        if not (
            th.get("isolatedDynamicTools")
            and th["thread"].get("ephemeral")
            and th.get("model") == MODEL
            and sandbox.get("type") == "readOnly"
            and sandbox.get("networkAccess") is False
            and th.get("modelProvider", "openai") == "openai"
        ):
            raise RuntimeError("isolation or model mismatch")
        tid = th["thread"]["id"]
        stat.update(
            confirmed=th["model"],
            default_effort=th.get("reasoningEffort"),
            isolation="ephemeral isolatedDynamicTools, readOnly, no network, no tools",
        )
        save(logfile, stat)
        inp = [{"type": "text", "text": prompt, "text_elements": []}]
        inp.extend(
            {
                "type": "image",
                "url": "data:image/jpeg;base64," + base64.b64encode(p.read_bytes()).decode(),
            }
            for p in images
        )
        tr = rpc(3, "turn/start", {"threadId": tid, "input": inp, "effort": EFFORT})
        turn = tr["turn"]["id"]
        answer = ""
        while True:
            msg = receive()
            m, p = msg.get("method"), msg.get("params", {})
            if p.get("threadId") != tid:
                continue
            if m == "thread/tokenUsage/updated":
                stat["usage"] = p["tokenUsage"].get("total") or p["tokenUsage"]["last"]
            if m == "item/completed":
                item = p["item"]
                if item["type"] == "agentMessage" and item.get("phase") in (None, "final_answer"):
                    answer = item["text"]
                if item["type"] in (
                    "commandExecution",
                    "fileChange",
                    "mcpToolCall",
                    "webSearch",
                    "dynamicToolCall",
                ):
                    raise RuntimeError("unexpected tool")
            if m == "turn/completed" and p["turn"]["id"] == turn:
                if p["turn"]["status"] != "completed" or not answer.strip():
                    err = p["turn"].get("error") or {}
                    raise RuntimeError("turn failed: " + str(err.get("message", "no output"))[:280])
                break
        stat.update(elapsed_s=round(time.monotonic() - begin, 2), ok=True)
        save(output, dict(stat, answer=answer))
        print(time.strftime("%H:%M:%S"), "done", tag, stat["elapsed_s"], stat["usage"], flush=True)
        return answer
    except Exception as exc:
        stat.update(elapsed_s=round(time.monotonic() - begin, 2), ok=False, error=str(exc)[:380])
        raise
    finally:
        save(logfile, stat)
        timer.cancel()
        proc.stdin.close()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        proc.stdout.close()
