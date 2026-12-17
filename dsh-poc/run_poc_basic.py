"""PoC Part 1 & 2:
1. Drive DeepSeekHarness (sdk + poc_patch.yml -> llm-pi-ai openai-completions)
   against local H800 via loopback proxy.
2. Verify autonomous file inspection, edit, test execution, and session resume.
"""
from __future__ import annotations

import os
import shutil
from pathlib import Path

from deepseek_harness import DeepSeekHarness
from gateway_proxy import start_proxy

ROOT = Path(__file__).resolve().parent
WORK = ROOT / "work_emp001"
if WORK.exists():
    shutil.rmtree(WORK)
WORK.mkdir(parents=True)

WORKSPACE = WORK / "workspace"
shutil.copytree(ROOT / "sample_repo", WORKSPACE)
DSH_HOME = WORK / ".dsh"
DSH_HOME.mkdir(parents=True)

LOG_PATH = WORK / "gateway.jsonl"
PROXY_TOKEN = "poc-emp001-token"
proxy, port = start_proxy(PROXY_TOKEN, LOG_PATH)
base_url = f"http://127.0.0.1:{port}/v1"

# Strip any real upstream credentials from parent env before spawning runtime.
for k in ("HHH_API_KEY", "DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL", "DATABASE_URL"):
    os.environ.pop(k, None)

SESSION_ID = "employee-001-poc-001"
PATCH = str(ROOT / "poc_minimal_patch.yml")
ENV = {
    "HHH_PROXY_BASE_URL": base_url,
    "HHH_PROXY_KEY": PROXY_TOKEN,
    "DSH_PERMISSION_MODE": "danger-full-access",
}

try:
    print(f"[PoC] Proxy listening on {base_url}")
    with DeepSeekHarness(
        provider="hhh",
        model="deepseek-v4.1-flash",
        cwd=str(WORKSPACE),
        dsh_home=str(DSH_HOME),
        dsh_bin=str(ROOT / "dsh_win.cmd"),
        profile="sdk-minimal",
        patches=(PATCH,),
        env=ENV,
        request_timeout_seconds=120.0,
    ) as agent:
        r1 = agent.run(
            "检查当前工作目录的 Python 项目，运行单元测试找出失败原因，修复 bug 后再次运行测试验证全部通过。回复中简要说明你改了什么、测试结果以及一个随机暗号: ALPHA-739。",
            session_id=SESSION_ID,
        )
        print("[Turn 1 finish_reason]:", r1.finish_reason)
        print("[Turn 1 response]:", r1.final_response)

    # Fresh harness instance resuming the same session_id & dsh_home
    with DeepSeekHarness(
        provider="hhh",
        model="deepseek-v4.1-flash",
        cwd=str(WORKSPACE),
        dsh_home=str(DSH_HOME),
        dsh_bin=str(ROOT / "dsh_win.cmd"),
        profile="sdk-minimal",
        patches=(PATCH,),
        env=ENV,
        request_timeout_seconds=120.0,
    ) as agent2:
        session = agent2.resume_session(SESSION_ID)
        r2 = session.run("不用改代码了，直接告诉我刚才我们约定的暗号是什么，以及修复后的 calc.py 函数行为。")
        print("[Turn 2 (resumed) finish_reason]:", r2.finish_reason)
        print("[Turn 2 (resumed) response]:", r2.final_response)

    sessions_dir = DSH_HOME / "sessions"
    session_files = list(sessions_dir.rglob("*.jsonl")) if sessions_dir.exists() else []
    print(f"[Session files]: {[str(p.relative_to(DSH_HOME)) for p in session_files]}")
    print(f"[Gateway calls]: {len(LOG_PATH.read_text(encoding='utf-8').splitlines()) if LOG_PATH.exists() else 0}")
    print("[calc.py after fix]:")
    print((WORKSPACE / "calc.py").read_text(encoding="utf-8"))
finally:
    proxy.shutdown()
    proxy.server_close()
