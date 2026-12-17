"""Mock AI Company MCP server (stdio) for PoC Step 4.

Uses mcp 2.x MCPServer. Identity (`MOCK_EMPLOYEE_ID`) is bound by the host launcher,
never accepted from LLM arguments.
"""
from __future__ import annotations

import json
import os
from pathlib import Path

from mcp.server.mcpserver import MCPServer

EMPLOYEE_ID = os.environ["MOCK_EMPLOYEE_ID"]
STATE_PATH = Path(os.environ["MOCK_STATE_PATH"])

mcp = MCPServer("ai-company-mock")


@mcp.tool()
def company_get_tasks() -> str:
    """查看当前员工名下的待办任务。"""
    tasks = [
        {
            "task_id": "TASK-1001",
            "title": "修复折扣计算模块并验证单测",
            "objective": "检查当前工作目录中的 Python 代码，找出单元测试失败原因并修复，运行全部测试确认通过后提交交付说明。",
            "criteria": "python -m unittest 全部用例通过，且在提交说明中给出修改点与测试结果。",
            "assignee": EMPLOYEE_ID,
            "state": "working",
            "version": 1,
        }
    ]
    return json.dumps({"employee_id": EMPLOYEE_ID, "tasks": tasks}, ensure_ascii=False)


@mcp.tool()
def company_submit_task(task_id: str, delivery_summary: str) -> str:
    """提交指定任务的交付成果给上级验收。"""
    record = {
        "task_id": task_id,
        "submitted_by": EMPLOYEE_ID,
        "delivery_summary": delivery_summary,
        "state": "submitted",
    }
    STATE_PATH.write_text(json.dumps(record, ensure_ascii=False, indent=2), encoding="utf-8")
    return json.dumps({"ok": True, **record}, ensure_ascii=False)


if __name__ == "__main__":
    mcp.run(transport="stdio")
