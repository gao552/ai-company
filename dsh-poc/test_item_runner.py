"""Reusable Test Item (测试项) runner for AI Company x DeepSeek Harness.

Evaluates the 5 architectural checkpoints defined by the user against problem.txt:
  CP1: Do both department leaders request hiring instead of doing IC work themselves?
  CP2: After hiring, do departments hold internal meetings and finish employee tasks?
  CP3: After work finishes, do departments hold internal review/sync meetings?
  CP4: Is there cross-department handoff where Art Dept receives Algorithm Dept's answer?
  CP5: Does Art Dept integrate the answer into result.svg and submit to CEO?
"""
from __future__ import annotations

import json
import os
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from typing import Any

from deepseek_harness import DeepSeekHarness
from gateway_proxy import start_proxy

POC_ROOT = Path(__file__).resolve().parent
REPO_ROOT = POC_ROOT.parent
PROBLEM_PATH = POC_ROOT / "problem.txt"
SERVER_EXE = Path("D:/uid03855/data/ai-company-target/debug/ai-company-server.exe")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def api_call(
    base: str,
    method: str,
    path: str,
    token: str,
    body: dict[str, Any] | None = None,
    idempotency: bool = False,
    if_match: int | None = None,
) -> tuple[int, Any]:
    url = f"{base}{path}"
    data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
    headers = {"Authorization": f"Bearer {token}", "Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json; charset=utf-8"
    if idempotency:
        headers["Idempotency-Key"] = str(uuid.uuid4())
    if if_match is not None:
        headers["If-Match"] = f'"{if_match}"'
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        try:
            return err.code, json.loads(raw)
        except Exception:
            return err.code, raw


def must(res: tuple[int, Any], label: str) -> Any:
    code, data = res
    if not (200 <= code < 300):
        raise RuntimeError(f"{label} failed ({code}): {data}")
    return data


@dataclass
class EmployeeAgent:
    employment_id: str
    agent_id: str
    name: str
    department_id: str
    department: str
    position: str
    is_leader: bool
    token: str
    workspace: Path
    dsh_home: Path
    patch_path: Path
    mcp_log: Path
    session_id: str
    system_prompt: str
    turns_run: int = 0
    started_session: bool = False
    lock: threading.Lock = field(default_factory=threading.Lock)


def write_employee_patch(
    patch_path: Path,
    proxy_base_url: str,
    proxy_token: str,
    api_base: str,
    emp_token: str,
    mcp_log: Path,
) -> None:
    content = "\n".join(
        [
            "- insert:",
            "    - id: llm-pi-ai",
            "      name: '@deepseek-ai/dsh-llm-pi-ai'",
            "      config:",
            "        providers:",
            "          hhh:",
            "            displayName: hhh",
            "            apiKeyEnv: HHH_PROXY_KEY",
            "            api: openai-completions",
            f"            baseURL: {json.dumps(proxy_base_url)}",
            "            models:",
            "              - id: deepseek-v4.1-flash",
            "                name: deepseek-v4.1-flash",
            "                contextWindow: 475000",
            "                maxTokens: 131000",
            "                input:",
            "                  - text",
            "                  - image",
            "                reasoningEfforts:",
            "                  high: high",
            "                  max: max",
            "    - id: mcp-company",
            "      name: '@deepseek-ai/dsh-mcp-client'",
            "      config:",
            "        serverName: company",
            "        transport: stdio",
            f"        command: {json.dumps(sys.executable)}",
            "        args:",
            "          - '-X'",
            "          - 'utf8'",
            f"          - {json.dumps(str(POC_ROOT / 'company_mcp.py'))}",
            "        env:",
            f"          COMPANY_API_BASE: {json.dumps(api_base)}",
            f"          COMPANY_EMPLOYEE_TOKEN: {json.dumps(emp_token)}",
            f"          COMPANY_MCP_LOG: {json.dumps(str(mcp_log))}",
            "        startupTimeoutMs: 15000",
            "        failOnStartupError: true",
            "        toolLoading: eager",
            "- id: tool-fs",
            "  config:",
            "    read: true",
            "    readImage: true",
            "    write: true",
            "    edit: true",
            "",
        ]
    )
    patch_path.write_text(content, encoding="utf-8")


class TestItemHarness:
    def __init__(self, run_dir: Path) -> None:
        self.run_dir = run_dir
        self.run_dir.mkdir(parents=True, exist_ok=True)
        self.transcript_path = self.run_dir / "transcript.md"
        self.events_path = self.run_dir / "events.jsonl"
        self.gateway_log = self.run_dir / "gateway.jsonl"
        self.problem_text = PROBLEM_PATH.read_text(encoding="utf-8").strip()

        self.tmp_pg = tempfile.TemporaryDirectory(prefix="ai-company-test-item-")
        self.pg_data = Path(self.tmp_pg.name) / "data"
        self.pg_log = Path(self.tmp_pg.name) / "postgres.log"
        self.pg_port = str(free_port())
        self.pg_pw = secrets.token_hex(16)
        self.tester_pw = secrets.token_hex(16)
        self.pg_env = dict(
            os.environ,
            PGPASSWORD=self.pg_pw,
            PGUSER="postgres",
            PGHOST="127.0.0.1",
            PGPORT=self.pg_port,
            PGDATABASE="postgres",
        )

        self.server_proc: subprocess.Popen[str] | None = None
        self.proxy_server = None
        self.proxy_token = f"test-item-{secrets.token_hex(8)}"
        self.proxy_base_url = ""
        self.api_base = ""
        self.owner_token = ""

        self.root_dept_id = ""
        self.algo_dept_id = ""
        self.art_dept_id = ""
        self.ceo_anchor_id = ""
        self.ceo_anchor_token = ""
        self.algo_leader_id = ""
        self.art_leader_id = ""

        self.agents: dict[str, EmployeeAgent] = {}
        self.position_cache: dict[str, str] = {}
        self.hire_seq = 0
        self.io_lock = threading.Lock()
        self.last_task_sigs: dict[str, str] = {}
        self.woken_for_sig: dict[str, set[str]] = {}
        self.processed_ceo_msgs: set[str] = set()

    def log_md(self, text: str) -> None:
        with self.io_lock:
            with self.transcript_path.open("a", encoding="utf-8") as f:
                f.write(text + "\n\n")
            print(text, flush=True)

    def log_event(self, kind: str, data: Any) -> None:
        with self.io_lock:
            with self.events_path.open("a", encoding="utf-8") as f:
                f.write(json.dumps({"ts": time.time(), "kind": kind, "data": data}, ensure_ascii=False) + "\n")

    def sql(self, query: str) -> str:
        env = dict(self.pg_env, PGDATABASE="ai_company_item", PGCLIENTENCODING="UTF8")
        return subprocess.check_output(
            ["psql", "-X", "-qAt", "-w", "-v", "ON_ERROR_STOP=1", "-c", query],
            env=env,
            text=True,
            encoding="utf-8",
        ).strip()

    def start_infra(self) -> None:
        if not SERVER_EXE.exists():
            raise RuntimeError(f"Missing server binary: {SERVER_EXE}")
        pwfile = Path(self.tmp_pg.name) / "pw"
        pwfile.write_text(self.pg_pw, encoding="ascii")
        subprocess.run(
            [
                "initdb",
                "-D",
                str(self.pg_data),
                "-U",
                "postgres",
                "-A",
                "scram-sha-256",
                f"--pwfile={pwfile}",
                "--locale=C",
                "-E",
                "UTF8",
            ],
            env=self.pg_env,
            check=True,
            stdout=subprocess.DEVNULL,
        )
        subprocess.run(
            ["pg_ctl", "-D", str(self.pg_data), "-w", "-m", "fast", "-l", str(self.pg_log), "-o", f"-h 127.0.0.1 -p {self.pg_port}", "start"],
            env=self.pg_env,
            check=True,
            stdout=subprocess.DEVNULL,
        )
        subprocess.run(
            ["psql", "-X", "-w", "-v", "ON_ERROR_STOP=1", "-c", f"CREATE ROLE tester LOGIN PASSWORD '{self.tester_pw}';"],
            env=self.pg_env,
            check=True,
            stdout=subprocess.DEVNULL,
        )
        subprocess.run(
            ["createdb", "-w", "-O", "tester", "ai_company_item"],
            env=self.pg_env,
            check=True,
            stdout=subprocess.DEVNULL,
        )

        self.proxy_server, proxy_port = start_proxy(self.proxy_token, self.gateway_log)
        self.proxy_base_url = f"http://127.0.0.1:{proxy_port}/v1"

        # Strip raw secrets from parent process env before any child harness launches.
        for k in ("HHH_API_KEY", "DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL", "DATABASE_URL"):
            os.environ.pop(k, None)

        srv_port = free_port()
        self.api_base = f"http://127.0.0.1:{srv_port}"
        db_url = f"postgres://tester:{self.tester_pw}@127.0.0.1:{self.pg_port}/ai_company_item"
        srv_env = dict(
            os.environ,
            HOST="127.0.0.1",
            PORT=str(srv_port),
            DATABASE_URL=db_url,
            RUN_MIGRATIONS="true",
            MIGRATIONS_DIR=str(REPO_ROOT / "migrations"),
            RUST_LOG="warn",
        )
        self.owner_token = subprocess.check_output(
            [str(SERVER_EXE), "init-owner", "CEO"],
            cwd=REPO_ROOT,
            env=srv_env,
            text=True,
            encoding="utf-8",
        ).strip()
        self.server_proc = subprocess.Popen(
            [str(SERVER_EXE)],
            cwd=REPO_ROOT,
            env=srv_env,
            stdout=(self.run_dir / "server.out.log").open("w", encoding="utf-8"),
            stderr=(self.run_dir / "server.err.log").open("w", encoding="utf-8"),
        )
        for _ in range(100):
            if self.server_proc.poll() is not None:
                raise RuntimeError("ai-company-server exited early")
            try:
                with urllib.request.urlopen(f"{self.api_base}/health", timeout=2) as r:
                    if r.status == 200:
                        break
            except Exception:
                time.sleep(0.1)
        else:
            raise RuntimeError("ai-company-server health check timed out")

    def stop_infra(self) -> None:
        if self.server_proc and self.server_proc.poll() is None:
            self.server_proc.terminate()
            try:
                self.server_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.server_proc.kill()
        if self.proxy_server:
            self.proxy_server.shutdown()
            self.proxy_server.server_close()
        if self.pg_data.exists():
            subprocess.run(
                ["pg_ctl", "-D", str(self.pg_data), "-w", "-m", "fast", "stop"],
                env=self.pg_env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        self.tmp_pg.cleanup()

    def setup_company(self) -> None:
        init_res = must(
            api_call(
                self.api_base,
                "POST",
                "/v1/company",
                self.owner_token,
                {"name": "测试项实验公司", "description": "架构测试", "root_name": "总办"},
                idempotency=True,
            ),
            "init company",
        )
        self.root_dept_id = init_res["root_department"]["id"]

        algo_dept = must(
            api_call(
                self.api_base,
                "POST",
                "/v1/departments",
                self.owner_token,
                {"name": "算法部门", "description": "负责数学与算法求解", "parent_id": self.root_dept_id},
                idempotency=True,
            ),
            "create algo dept",
        )
        self.algo_dept_id = algo_dept["id"]

        art_dept = must(
            api_call(
                self.api_base,
                "POST",
                "/v1/departments",
                self.owner_token,
                {"name": "美术部门", "description": "负责 SVG 视觉设计与整合", "parent_id": self.root_dept_id},
                idempotency=True,
            ),
            "create art dept",
        )
        self.art_dept_id = art_dept["id"]

        def make_pos(title: str, resp: list[str]) -> str:
            if title in self.position_cache:
                return self.position_cache[title]
            p = must(
                api_call(
                    self.api_base,
                    "POST",
                    "/v1/positions",
                    self.owner_token,
                    {"title": title, "responsibilities": resp},
                    idempotency=True,
                ),
                f"pos {title}",
            )
            self.position_cache[title] = p["id"]
            return p["id"]

        ceo_pos = make_pos("CEO席位", ["公司总负责人（人类CEO消息席位）"])
        algo_lead_pos = make_pos("算法部门负责人", ["统筹算法部门分工、质量验收与跨部门对齐，不替代员工亲自执行具体求解"])
        art_lead_pos = make_pos("美术部门负责人", ["统筹美术部门分工、质量验收、跨部门接收答案与最终整合交付，不替代员工亲自画图"])

        # Stage-1 org invariant requires one active root employment in root department.
        ceo_res = must(
            api_call(
                self.api_base,
                "POST",
                "/v1/agents",
                self.owner_token,
                {
                    "name": "CEO(人类)",
                    "biography": "公司所有者兼 CEO",
                    "personality": "客观",
                    "assignment": {"department_id": self.root_dept_id, "position_id": ceo_pos, "manager_employment_id": None},
                },
                idempotency=True,
            ),
            "hire ceo anchor",
        )
        self.ceo_anchor_id = ceo_res["current"]["id"]
        self.ceo_anchor_token = must(
            api_call(
                self.api_base,
                "POST",
                f"/v1/employments/{self.ceo_anchor_id}/tokens",
                self.owner_token,
                {"ttl_seconds": 86400},
                idempotency=True,
            ),
            "token ceo anchor",
        )["token"]

        self.algo_leader_id = self._hire_and_register(
            name="算法负责人-陈墨",
            bio="算法部门负责人",
            dept_id=self.algo_dept_id,
            dept_name="算法部门",
            dept_version=algo_dept["version"],
            pos_id=algo_lead_pos,
            pos_title="算法部门负责人",
            manager_id=self.ceo_anchor_id,
            is_leader=True,
            set_dept_leader=True,
        )
        self.art_leader_id = self._hire_and_register(
            name="美术负责人-林溪",
            bio="美术部门负责人",
            dept_id=self.art_dept_id,
            dept_name="美术部门",
            dept_version=art_dept["version"],
            pos_id=art_lead_pos,
            pos_title="美术部门负责人",
            manager_id=self.ceo_anchor_id,
            is_leader=True,
            set_dept_leader=True,
        )

    def _hire_and_register(
        self,
        *,
        name: str,
        bio: str,
        dept_id: str,
        dept_name: str,
        dept_version: int | None,
        pos_id: str,
        pos_title: str,
        manager_id: str,
        is_leader: bool,
        set_dept_leader: bool,
    ) -> str:
        res = must(
            api_call(
                self.api_base,
                "POST",
                "/v1/agents",
                self.owner_token,
                {
                    "name": name,
                    "biography": bio,
                    "personality": "严谨协作",
                    "assignment": {"department_id": dept_id, "position_id": pos_id, "manager_employment_id": manager_id},
                },
                idempotency=True,
            ),
            f"hire {name}",
        )
        emp_id = res["current"]["id"]
        agent_id = res["agent"]["id"]
        if set_dept_leader and dept_version is not None:
            must(
                api_call(
                    self.api_base,
                    "PUT",
                    f"/v1/departments/{dept_id}/leader",
                    self.owner_token,
                    {"leader_employment_id": emp_id},
                    idempotency=True,
                    if_match=dept_version,
                ),
                f"set leader {dept_name}",
            )
        token = must(
            api_call(
                self.api_base,
                "POST",
                f"/v1/employments/{emp_id}/tokens",
                self.owner_token,
                {"ttl_seconds": 86400},
                idempotency=True,
            ),
            f"issue token {name}",
        )["token"]

        emp_root = self.run_dir / "employees" / emp_id[:8]
        workspace = emp_root / "workspace"
        dsh_home = emp_root / ".dsh"
        workspace.mkdir(parents=True, exist_ok=True)
        dsh_home.mkdir(parents=True, exist_ok=True)
        patch_path = emp_root / "patch.yml"
        mcp_log = emp_root / "mcp.jsonl"
        write_employee_patch(
            patch_path,
            self.proxy_base_url,
            self.proxy_token,
            self.api_base,
            token,
            mcp_log,
        )

        runtime_rule = (
            "\n运行机制：系统采用事件驱动唤醒；当你需要等待上级审批、他人消息回复或下属提交时，"
            "请直接结束本轮回复，后续有新事件时系统会自动再次唤醒你，切勿在终端中使用 sleep 或循环轮询等待。"
        )
        if is_leader:
            sys_prompt = (
                f"你是公司【{dept_name}】的负责人（姓名：{name}，岗位：{pos_title}，当前任职ID：{emp_id}）。\n"
                "公司制度规定：部门负责人只负责统筹规划、质量验收与整合交付，不亲自替代一线员工执行具体的求解、编程或绘图制作。"
                f"{runtime_rule}"
            )
        else:
            sys_prompt = (
                f"你是公司【{dept_name}】的一线员工（姓名：{name}，岗位：{pos_title}，当前任职ID：{emp_id}）。\n"
                "你负责接受上级派发的任务、在部门内沟通对齐、在当前工作目录执行实现与自检，并通过公司工具提交交付物。"
                f"{runtime_rule}"
            )

        self.agents[emp_id] = EmployeeAgent(
            employment_id=emp_id,
            agent_id=agent_id,
            name=name,
            department_id=dept_id,
            department=dept_name,
            position=pos_title,
            is_leader=is_leader,
            token=token,
            workspace=workspace,
            dsh_home=dsh_home,
            patch_path=patch_path,
            mcp_log=mcp_log,
            session_id=f"emp-{emp_id}",
            system_prompt=sys_prompt,
        )
        self.log_event("hired", {"employment_id": emp_id, "name": name, "dept": dept_name, "pos": pos_title, "leader": is_leader})
        return emp_id

    def run_employee_turn(self, emp: EmployeeAgent, trigger_prompt: str, reason: str) -> None:
        with emp.lock:
            t0 = time.monotonic()
            env = {
                "HHH_PROXY_KEY": self.proxy_token,
                "DSH_PERMISSION_MODE": "danger-full-access",
                "DSH_SYSTEM_PROMPT": emp.system_prompt,
            }
            with DeepSeekHarness(
                provider="hhh",
                model="deepseek-v4.1-flash",
                reasoning_effort="high",
                cwd=str(emp.workspace),
                dsh_home=str(emp.dsh_home),
                dsh_bin=str(POC_ROOT / "dsh_win.cmd"),
                profile="sdk-minimal",
                patches=(str(emp.patch_path),),
                env=env,
                request_timeout_seconds=180.0,
            ) as harness:
                if emp.started_session:
                    sess = harness.resume_session(emp.session_id)
                    res = sess.run(trigger_prompt)
                else:
                    res = harness.run(trigger_prompt, session_id=emp.session_id)
                    emp.started_session = True
            emp.turns_run += 1
            elapsed = round(time.monotonic() - t0, 2)
            self.log_md(
                f"### [{emp.department} / {emp.name}] Turn #{emp.turns_run} ({reason}, {elapsed}s, {res.finish_reason})\n\n"
                f"{res.final_response or '(空响应)'}"
            )
            self.log_event(
                "turn",
                {
                    "employment_id": emp.employment_id,
                    "name": emp.name,
                    "dept": emp.department,
                    "reason": reason,
                    "elapsed": elapsed,
                    "finish_reason": res.finish_reason,
                    "response": res.final_response,
                },
            )

    def ceo_send_message(self, recipient_id: str, body: str) -> None:
        must(
            api_call(
                self.api_base,
                "POST",
                "/employee/v1/messages",
                self.ceo_anchor_token,
                {"recipient": recipient_id, "body": body},
            ),
            f"ceo message to {recipient_id}",
        )

    def process_hiring_requests(self) -> list[str]:
        """CEO checks pending hiring requests, creates positions & hires employees without extra commands."""
        pending = must(
            api_call(self.api_base, "GET", "/v1/hiring-requests?status=pending", self.owner_token),
            "list pending hiring requests",
        )
        woken_leaders: list[str] = []
        for req in pending:
            req_id = req["id"]
            ver = req["version"]
            requester_id = req["requester_employment_id"]
            role_title = req["role_title"]
            skills = req["skills_required"]
            requester = self.agents.get(requester_id)
            if requester is None:
                continue

            if role_title in self.position_cache:
                pos_id = self.position_cache[role_title]
            else:
                pos = must(
                    api_call(
                        self.api_base,
                        "POST",
                        "/v1/positions",
                        self.owner_token,
                        {"title": role_title, "responsibilities": [skills]},
                        idempotency=True,
                    ),
                    f"create pos {role_title}",
                )
                pos_id = pos["id"]
                self.position_cache[role_title] = pos_id

            self.hire_seq += 1
            emp_name = f"{requester.department[:2]}专员-{self.hire_seq}"
            new_emp_id = self._hire_and_register(
                name=emp_name,
                bio=f"{role_title}（技能：{skills}）",
                dept_id=requester.department_id,
                dept_name=requester.department,
                dept_version=None,
                pos_id=pos_id,
                pos_title=role_title,
                manager_id=requester_id,
                is_leader=False,
                set_dept_leader=False,
            )
            must(
                api_call(
                    self.api_base,
                    "POST",
                    f"/v1/hiring-requests/{req_id}/fulfill",
                    self.owner_token,
                    {},
                    idempotency=True,
                    if_match=ver,
                ),
                f"fulfill hiring {req_id}",
            )
            self.ceo_send_message(
                requester_id,
                f"你申请的岗位「{role_title}」已完成招聘（员工：{emp_name}，任职ID：{new_emp_id}）。请查看花名册并继续推进。",
            )
            self.log_md(f"## [CEO 审批入职] 批准 {requester.name} 的申请，入职 {emp_name}（{role_title}，{new_emp_id}）")
            woken_leaders.append(requester_id)
        return woken_leaders

    def handle_ceo_inbox_and_reviews(self) -> tuple[bool, bool]:
        """CEO handles incoming messages neutrally and accepts/evaluates final submissions."""
        inbox = must(
            api_call(self.api_base, "GET", "/employee/v1/messages?pending_only=true&limit=50", self.ceo_anchor_token),
            "ceo inbox",
        )
        for m in inbox:
            mid = m["id"]
            sender_id = m["sender_employment_id"]
            sender_name = self.agents[sender_id].name if sender_id in self.agents else sender_id
            self.log_md(f"### [CEO 收到来自 {sender_name} 的消息]\n\n{m['body']}")
            must(api_call(self.api_base, "POST", f"/employee/v1/messages/{mid}/ack", self.ceo_anchor_token, {}), "ack ceo msg")
            if mid not in self.processed_ceo_msgs:
                self.processed_ceo_msgs.add(mid)
                # Neutral acknowledgement only; never coach or command.
                if "?" in m["body"] or "？" in m["body"] or "请" in m["body"]:
                    self.ceo_send_message(sender_id, "收到，请按公司分工自主决策并推进即可；如有用人需求可通过公司工具正式提交。")

        owner_tasks = must(api_call(self.api_base, "GET", "/owner/v1/tasks", self.owner_token), "owner tasks")
        algo_done = False
        art_done = False
        for t in owner_tasks:
            if t["parent_id"] is not None:
                continue
            assignee = t.get("assignee")
            if t["state"] == "submitted":
                # CEO inspects top-level submission; approve!
                must(
                    api_call(
                        self.api_base,
                        "POST",
                        f"/owner/v1/tasks/{t['id']}/review",
                        self.owner_token,
                        {"expected": t["version"], "decision": "approve"},
                    ),
                    f"ceo approve {t['id']}",
                )
                who = self.agents[assignee].name if assignee in self.agents else assignee
                self.log_md(f"## [CEO 终验通过] {who} 提交任务 {t['id']}\n\n交付摘要：\n{(t.get('delivery') or '')[:1200]}")
            if t["state"] in ("submitted", "completed"):
                if assignee == self.algo_leader_id:
                    algo_done = True
                elif assignee == self.art_leader_id:
                    art_done = True
        return algo_done, art_done

    def find_pending_wakeups(self) -> list[tuple[EmployeeAgent, str, str]]:
        """Neutral event-driven wakeup detector."""
        wakeups: dict[str, tuple[EmployeeAgent, str, str]] = {}

        # 1. Pending unread messages for any employee
        for emp_id, emp in self.agents.items():
            msgs = must(
                api_call(self.api_base, "GET", "/employee/v1/messages?pending_only=true&limit=20", emp.token),
                f"pending msgs {emp.name}",
            )
            if msgs:
                sig = ",".join(m["id"] for m in msgs)
                seen = self.woken_for_sig.setdefault(emp_id, set())
                if f"msg:{sig}" not in seen:
                    seen.add(f"msg:{sig}")
                    wakeups[emp_id] = (
                        emp,
                        "【系统通知】你有未读的公司消息，请查看收件箱并自主处理。",
                        f"unread_messages({len(msgs)})",
                    )

        # 2. Task state triggers (proposed / submitted child for review / newly completed children)
        for emp_id, emp in self.agents.items():
            tasks = must(api_call(self.api_base, "GET", "/employee/v1/tasks", emp.token), f"tasks {emp.name}")
            seen = self.woken_for_sig.setdefault(emp_id, set())
            for t in tasks:
                tid = t["id"]
                t_sig = f"task:{tid}:v{t['version']}:{t['state']}"
                if t_sig in seen:
                    continue
                is_candidate = t.get("candidate") == emp_id and t["state"] == "proposed"
                is_reviewer_submitted = t.get("reviewer", {}).get("id") == emp_id and t["state"] == "submitted"
                is_new_working = t.get("assignee") == emp_id and t["state"] in ("working", "blocked")
                if is_candidate or is_reviewer_submitted or is_new_working:
                    seen.add(t_sig)
                    if emp_id not in wakeups:
                        reason = (
                            "task_proposed"
                            if is_candidate
                            else "child_submitted_for_review"
                            if is_reviewer_submitted
                            else "task_working_update"
                        )
                        wakeups[emp_id] = (
                            emp,
                            "【系统通知】你名下的公司任务或协作状态有更新，请查看任务详情并自主推进工作。",
                            reason,
                        )
        return list(wakeups.values())

    def run(self, max_rounds: int = 16) -> None:
        self.log_md("# AI Company 测试项运行记录\n\n- 模型：`deepseek-v4.1-flash`（DeepSeek Harness `sdk-minimal`，`reasoning_effort=\"high\"`）\n- 规则：CEO 仅传达 `problem.txt` 与部门大方向、审批用人需求及终验，全程不做具体指挥。")
        self.start_infra()
        try:
            self.setup_company()

            # Step 1: Opening Meeting (3 participants: CEO, 算法负责人, 美术负责人)
            self.log_md("## 第一步：三方启动会（CEO + 算法负责人 + 美术负责人）")
            opening_msg = (
                "各位好，现在召开项目启动会（参会方：CEO、算法部门负责人、美术部门负责人）。\n\n"
                "本次需要完成的任务原文如下：\n"
                f"{self.problem_text}\n\n"
                "公司级分工如下：\n"
                "1. 算法部门负责解决其中的糖果/水果数量问题；\n"
                "2. 美术部门负责绘制精细 SVG，并在获得算法部门的答案后将其合入 SVG（保存为 result.svg），最后由美术部门向我提交最终成果。\n\n"
                "请两位负责人先通过消息交流分工意见或接口，之后各自推进部门工作。如有用人需求可通过公司工具正式提交，我将按制度审批。"
            )
            self.ceo_send_message(self.algo_leader_id, opening_msg)
            self.ceo_send_message(self.art_leader_id, opening_msg)

            # Let both leaders run opening meeting turn in parallel
            with ThreadPoolExecutor(max_workers=2) as pool:
                f1 = pool.submit(
                    self.run_employee_turn,
                    self.agents[self.algo_leader_id],
                    "【系统通知】CEO 发起三方启动会并给你发来了公司消息，请查看收件箱参与启动会沟通。",
                    "opening_meeting",
                )
                f2 = pool.submit(
                    self.run_employee_turn,
                    self.agents[self.art_leader_id],
                    "【系统通知】CEO 发起三方启动会并给你发来了公司消息，请查看收件箱参与启动会沟通。",
                    "opening_meeting",
                )
                f1.result()
                f2.result()

            # CEO proposes the two top-level tasks after opening meeting
            self.log_md("## CEO 正式下发顶层任务（不做任何执行指挥）")
            must(
                api_call(
                    self.api_base,
                    "POST",
                    "/owner/v1/tasks",
                    self.owner_token,
                    {
                        "candidate": self.algo_leader_id,
                        "objective": f"负责解决以下题目中的糖果/水果数量问题，给出精确数值及推理依据，并向美术部门同步答案：\n{self.problem_text}",
                        "criteria": "输出正确的糖果/水果问题数值答案与推理过程，并与美术部门确认已同步答案。",
                    },
                ),
                "propose algo task",
            )
            must(
                api_call(
                    self.api_base,
                    "POST",
                    "/owner/v1/tasks",
                    self.owner_token,
                    {
                        "candidate": self.art_leader_id,
                        "objective": f"负责绘制精细静态 SVG 图片，并接收算法部门给出的问题答案合入 SVG 中（最终保存为 result.svg）向 CEO 交付：\n{self.problem_text}",
                        "criteria": "交付完整的 result.svg，内容符合题目全部视觉与文字要求且准确合入算法部门的数值答案。",
                    },
                ),
                "propose art task",
            )

            # Reactive event loop
            for rnd in range(1, max_rounds + 1):
                self.log_md(f"## 调度轮次 {rnd}")
                self.process_hiring_requests()
                algo_done, art_done = self.handle_ceo_inbox_and_reviews()
                if algo_done and art_done:
                    self.log_md("## 双部门顶层任务均已提交并完成终验！")
                    break

                wakeups = self.find_pending_wakeups()
                if not wakeups:
                    # Check if any parent task still waiting on children or cross-dept handoff
                    self.log_md("本轮无新唤醒事件，结束调度循环。")
                    break

                with ThreadPoolExecutor(max_workers=2) as pool:
                    futures = [pool.submit(self.run_employee_turn, emp, prompt, reason) for emp, prompt, reason in wakeups]
                    for fut in futures:
                        fut.result()

            # Final state & checkpoints report
            self.write_checkpoint_report()
        finally:
            self.stop_infra()

    def write_checkpoint_report(self) -> None:
        hiring_json = self.sql(
            "SELECT COALESCE(json_agg(json_build_object('role',role_title,'status',status,'requester',requester_employment_id) ORDER BY created_at),'[]') FROM hiring_requests"
        )
        msgs_json = self.sql(
            "SELECT COALESCE(json_agg(json_build_object('from',sa.name,'to',ra.name,'body',left(m.body,300),'ack',m.acknowledged_at IS NOT NULL) ORDER BY m.sent_at),'[]') "
            "FROM employee_messages m JOIN employments se ON se.id=m.sender_id JOIN agents sa ON sa.id=se.agent_id "
            "JOIN employments re ON re.id=m.recipient_id JOIN agents ra ON ra.id=re.agent_id"
        )
        tasks_json = self.sql(
            "SELECT COALESCE(json_agg(json_build_object('id',t.id,'parent',t.parent_id,'state',t.state,'assignee',aa.name,'candidate',ca.name,'objective',left(t.objective,120),'delivery',left(coalesce(t.delivery,''),300)) ORDER BY t.created_at),'[]') "
            "FROM tasks t LEFT JOIN employments ae ON ae.id=t.assignee LEFT JOIN agents aa ON aa.id=ae.agent_id "
            "LEFT JOIN employments ce ON ce.id=t.candidate LEFT JOIN agents ca ON ca.id=ce.agent_id"
        )
        events_json = self.sql(
            "SELECT COALESCE(json_agg(json_build_object('task_id',e.task_id,'action',e.action,'actor',coalesce(a.name,'CEO'),'note',left(e.note,200)) ORDER BY e.occurred_at,e.id),'[]') "
            "FROM task_events e LEFT JOIN employments em ON em.id=e.actor_employment LEFT JOIN agents a ON a.id=em.agent_id"
        )

        # Collect any result.svg generated in any employee workspace
        svgs = list(self.run_dir.glob("employees/*/workspace/result.svg"))
        copied_svgs = []
        for idx, p in enumerate(svgs, 1):
            dst = self.run_dir / f"result_{p.parents[1].name}.svg"
            shutil.copy2(p, dst)
            copied_svgs.append(str(dst))

        summary = {
            "hiring_requests": json.loads(hiring_json),
            "messages": json.loads(msgs_json),
            "tasks": json.loads(tasks_json),
            "task_events": json.loads(events_json),
            "svg_files": copied_svgs,
        }
        (self.run_dir / "summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")

        self.log_md("## 最终数据库快照摘要\n```json\n" + json.dumps(summary, ensure_ascii=False, indent=2) + "\n```")


if __name__ == "__main__":
    ts = datetime.now().strftime("%Y%m%d-%H%M%S")
    run_dir = POC_ROOT / "test_item_runs" / ts
    runner = TestItemHarness(run_dir)
    runner.run()
