"""PoC Part 3:
Verify custom company MCP tools mounted onto sdk-minimal + env isolation.
"""
from __future__ import annotations

import json
import os
import shutil
import sys
from pathlib import Path

from deepseek_harness import DeepSeekHarness
from gateway_proxy import start_proxy

ROOT = Path(__file__).resolve().parent
WORK = ROOT / "work_emp001_mcp"
if WORK.exists():
    shutil.rmtree(WORK)
WORK.mkdir(parents=True)

WORKSPACE = WORK / "workspace"
shutil.copytree(ROOT / "sample_repo", WORKSPACE)
DSH_HOME = WORK / ".dsh"
DSH_HOME.mkdir(parents=True)

LOG_PATH = WORK / "gateway.jsonl"
STATE_PATH = WORK / "submitted_task.json"
PROXY_TOKEN = "poc-emp001-mcp-token"
proxy, port = start_proxy(PROXY_TOKEN, LOG_PATH)
base_url = f"http://127.0.0.1:{port}/v1"

for k in ("HHH_API_KEY", "DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL", "DATABASE_URL"):
    os.environ.pop(k, None)

PATCH = str(ROOT / "poc_mcp_patch.yml")
ENV = {
    "HHH_PROXY_BASE_URL": base_url,
    "HHH_PROXY_KEY": PROXY_TOKEN,
    "DSH_PERMISSION_MODE": "danger-full-access",
    "COMPANY_MCP_PYTHON": sys.executable,
    "COMPANY_MCP_SCRIPT": str(ROOT / "mock_company_mcp.py"),
    "MOCK_EMPLOYEE_ID": "emp-001",
    "MOCK_STATE_PATH": str(STATE_PATH),
}

try:
    print(f"[PoC-MCP] Proxy listening on {base_url}")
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
        result = agent.run(
            "你现在作为公司员工上班了。请先调用公司工具查询你名下的任务，按照任务要求检查并修复当前工作目录的代码、运行全部单元测试确认通过，最后调用公司工具提交任务成果。",
            session_id="employee-001-mcp-001",
        )
        print("[finish_reason]:", result.finish_reason)
        print("[final_response]:", result.final_response)

    print("\n[Submitted state file]:")
    if STATE_PATH.exists():
        print(STATE_PATH.read_text(encoding="utf-8"))
    else:
        print("NOT SUBMITTED!")

    if LOG_PATH.exists():
        lines = [json.loads(l) for l in LOG_PATH.read_text(encoding="utf-8").splitlines()]
        print(f"[Gateway calls]: {len(lines)}, tools_count on first call: {lines[0].get('tools_count')}")
finally:
    proxy.shutdown()
    proxy.server_close()
