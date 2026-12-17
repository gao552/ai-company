"""Thin MCP adapter bridging DeepSeek Harness to AI Company /employee/v1/* REST API.

All authorization, versioning, and business rules live in the Rust server.
The employee identity is bound by COMPANY_EMPLOYEE_TOKEN (issued by the host),
never accepted from model tool arguments.
"""
from __future__ import annotations

import json
import os
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

from mcp.server.mcpserver import MCPServer

API_BASE = os.environ["COMPANY_API_BASE"].rstrip("/")
TOKEN = os.environ["COMPANY_EMPLOYEE_TOKEN"]
LOG_PATH = os.environ.get("COMPANY_MCP_LOG", "")

mcp = MCPServer("ai-company")


def _log(entry: dict[str, Any]) -> None:
    if not LOG_PATH:
        return
    try:
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write(json.dumps(entry, ensure_ascii=False) + "\n")
    except Exception:
        pass


def _request(method: str, path: str, body: dict[str, Any] | None = None) -> str:
    url = f"{API_BASE}{path}"
    data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
    headers = {
        "Authorization": f"Bearer {TOKEN}",
        "Accept": "application/json",
    }
    if data is not None:
        headers["Content-Type"] = "application/json; charset=utf-8"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            out = resp.read().decode("utf-8")
            _log({"method": method, "path": path, "body": body, "status": resp.status, "resp": out[:400]})
            return out
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        _log({"method": method, "path": path, "body": body, "status": err.code, "resp": raw[:400]})
        return json.dumps({"error": True, "status": err.code, "detail": raw}, ensure_ascii=False)


@mcp.tool()
def company_get_tasks() -> str:
    """查看自己当前参与（受邀、负责或验收）的公司任务列表及版本号。"""
    return _request("GET", "/employee/v1/tasks")


@mcp.tool()
def company_get_task_history(task_id: str) -> str:
    """查看指定任务的协商记录、状态变更与退回理由。"""
    return _request("GET", f"/employee/v1/tasks/{task_id}/history")


@mcp.tool()
def company_accept_task(task_id: str, expected: int) -> str:
    """接受任务（或接受任务范围变更）。expected 必须为当前任务 version。"""
    return _request("POST", f"/employee/v1/tasks/{task_id}/accept", {"expected": expected})


@mcp.tool()
def company_decline_task(task_id: str, expected: int, reason: str) -> str:
    """拒绝任务（或拒绝变更）并说明理由。expected 必须为当前任务 version。"""
    return _request(
        "POST",
        f"/employee/v1/tasks/{task_id}/decline",
        {"expected": expected, "reason": reason},
    )


@mcp.tool()
def company_record_kickoff(task_id: str, expected: int, minutes: str) -> str:
    """登记部门/小组启动会纪要，解除 pending_kickoff 状态。"""
    return _request(
        "POST",
        f"/employee/v1/tasks/{task_id}/kickoff",
        {"expected": expected, "minutes": minutes},
    )


@mcp.tool()
def company_discuss_task(task_id: str, expected: int, text: str) -> str:
    """在任务中记录协商发言。"""
    return _request(
        "POST",
        f"/employee/v1/tasks/{task_id}/discuss",
        {"expected": expected, "text": text},
    )


@mcp.tool()
def company_block_task(task_id: str, expected: int, reason: str) -> str:
    """将任务标记为阻塞并说明卡点原因。"""
    return _request(
        "POST",
        f"/employee/v1/tasks/{task_id}/block",
        {"expected": expected, "reason": reason},
    )


@mcp.tool()
def company_resume_task(task_id: str, expected: int) -> str:
    """解除任务阻塞，恢复为 working 状态。"""
    return _request("POST", f"/employee/v1/tasks/{task_id}/resume", {"expected": expected})


@mcp.tool()
def company_submit_task(task_id: str, expected: int, delivery: str) -> str:
    """提交任务交付成果给验收人。"""
    return _request(
        "POST",
        f"/employee/v1/tasks/{task_id}/submit",
        {"expected": expected, "delivery": delivery},
    )


@mcp.tool()
def company_delegate_task(
    parent_task_id: str,
    candidate_employment_id: str,
    objective: str,
    criteria: str,
    dependencies: list[str] | None = None,
) -> str:
    """给直属下属派发子任务提议。"""
    return _request(
        "POST",
        f"/employee/v1/tasks/{parent_task_id}/subtasks",
        {
            "candidate": candidate_employment_id,
            "objective": objective,
            "criteria": criteria,
            "dependencies": dependencies or [],
        },
    )


@mcp.tool()
def company_review_task(
    task_id: str,
    expected: int,
    decision: str,
    reason: str = "",
) -> str:
    """验收下属已提交的任务。decision 为 approve 或 return；退回时必须填写 reason。"""
    payload: dict[str, Any] = {"expected": expected, "decision": decision}
    if decision == "return":
        payload["reason"] = reason
    return _request("POST", f"/employee/v1/tasks/{task_id}/review", payload)


@mcp.tool()
def company_list_colleagues() -> str:
    """查看在职同事花名册（含 employment_id、部门、岗位及是否为本人直属下属/上级）。"""
    return _request("GET", "/employee/v1/roster")


@mcp.tool()
def company_send_message(recipient_employment_id: str, body: str) -> str:
    """向其他在职员工发送定向消息。"""
    return _request(
        "POST",
        "/employee/v1/messages",
        {"recipient": recipient_employment_id, "body": body},
    )


@mcp.tool()
def company_get_messages(pending_only: bool = True, limit: int = 50) -> str:
    """查看收件箱消息（默认仅返回未确认的待处理消息）。"""
    qs = urllib.parse.urlencode({"pending_only": str(pending_only).lower(), "limit": limit})
    return _request("GET", f"/employee/v1/messages?{qs}")


@mcp.tool()
def company_ack_message(message_id: str) -> str:
    """确认指定消息已处理。"""
    return _request("POST", f"/employee/v1/messages/{message_id}/ack", {})


@mcp.tool()
def company_read_document(document_id: str | None = None) -> str:
    """查阅公司公共文档。不传 document_id 返回可见文档目录；传入则读取正文。"""
    if document_id:
        return _request("GET", f"/employee/v1/documents/{document_id}")
    return _request("GET", "/employee/v1/documents")


@mcp.tool()
def company_search_memory(
    layer: str = "work",
    keyword: str = "",
    key: str | None = None,
    limit: int = 20,
) -> str:
    """检索本人私有记忆（layer 可选 experience/atom/scene/profile/work）。"""
    params: dict[str, Any] = {"layer": layer, "limit": limit}
    if key is not None:
        params["key"] = key
    else:
        params["keyword"] = keyword
    qs = urllib.parse.urlencode(params)
    return _request("GET", f"/employee/v1/memories?{qs}")


@mcp.tool()
def company_save_memory(
    layer: str,
    key: str,
    content: str,
    sources: list[str] | None = None,
    expected: int = 0,
) -> str:
    """保存或更新本人私有记忆。新建传 expected=0；更新传当前 version。"""
    return _request(
        "POST",
        "/employee/v1/memories",
        {
            "layer": layer,
            "key": key,
            "content": content,
            "sources": sources or [],
            "expected": expected,
        },
    )


@mcp.tool()
def company_request_hire(
    role_title: str,
    skills_required: str,
    reason: str,
    related_task_id: str | None = None,
) -> str:
    """向人类所有者提交用人需求单（不会自动完成招聘）。"""
    payload: dict[str, Any] = {
        "role_title": role_title,
        "skills_required": skills_required,
        "reason": reason,
    }
    if related_task_id:
        payload["related_task_id"] = related_task_id
    return _request("POST", "/employee/v1/hiring-requests", payload)


if __name__ == "__main__":
    transport = os.environ.get("COMPANY_MCP_TRANSPORT", "stdio")
    mcp.run(transport=transport)
