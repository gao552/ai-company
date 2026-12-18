"""Loopback-only experiment console. Only user gestures can schedule or approve work."""
import json, os, re, secrets, shutil, subprocess, sys, tempfile, threading, time, uuid, webbrowser
from datetime import datetime
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, build_opener, ProxyHandler

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path[:0] = [str(HERE), str(ROOT / "tests"), str(ROOT / "dsh-poc")]
from training import Onboarding
from e2e import build_server, free_port
from gateway_proxy import load_hhh_key

HTTP = build_opener(ProxyHandler({}))
MODEL = "deepseek-v4.1-flash"
GATEWAY = "http://10.216.40.117:18000/v1/chat/completions"
HIDDEN = getattr(subprocess, "CREATE_NO_WINDOW", 0)
LOCK = threading.Lock()
SESSION = secrets.token_urlsafe(32)

# No private transcript, workspace, raw prompt or model reasoning is exported.
SNAPSHOT = """
SELECT json_build_object(
 'jobs',(SELECT coalesce(json_agg(j ORDER BY j.queue_position),'[]') FROM
 (SELECT r.id,r.employment_id,r.task_id,r.purpose,
 CASE WHEN r.state='ready' AND r.purpose IN ('meeting','kickoff')
      AND NOT EXISTS (SELECT 1 FROM ready_runtime_jobs q WHERE q.id=r.id)
      THEN 'queued' ELSE r.state END AS state,r.steps,r.updated_at,r.queue_position,
 r.input_tokens,r.output_tokens, CASE WHEN r.purpose='meeting' THEN r.progress
 WHEN r.purpose IN ('execute','integrate') AND r.state='done' THEN ''
 ELSE left(r.progress,4000) END AS progress,
 CASE WHEN r.purpose='execute' AND r.state='done' AND r.progress IS JSON OBJECT
      THEN r.progress::jsonb->'self_review' END AS self_review,
 EXISTS(SELECT 1 FROM scoped_runtime_jobs s WHERE s.id=r.id) AS current
 FROM runtime_jobs r) j),
 'tasks',(SELECT coalesce(json_agg(json_build_object('id',id,'parent',parent_id,'actor',coalesce(assignee,candidate),
 'title',objective,'version',version,'state',state,'delivery',delivery)),'[]') FROM tasks),
 'events',(SELECT coalesce(json_agg(json_build_object('time',occurred_at,'action',action,'task',task_id,
 'actor',actor_employment,'note',left(note,4000)) ORDER BY occurred_at),'[]') FROM task_events),
 'requests',(SELECT coalesce(json_agg(json_build_object('id',id,'actor',requester_employment_id,
 'title',role_title,'reason',reason,'version',version,'skills',skills_required)),'[]') FROM hiring_requests WHERE status='pending'),
 'files',(SELECT coalesce(json_agg(json_build_object('task',s.task_id,'version',s.version,'keys',jsonb_object_keys_list.keys)),'[]')
 FROM task_submissions s CROSS JOIN LATERAL (SELECT json_agg(k) AS keys FROM jsonb_object_keys(s.outputs) k) jsonb_object_keys_list),
 'meetings',(SELECT coalesce(json_agg(json_build_object('topic',topic,'start',starts_at,'end',ends_at)),'[]') FROM current_kickoffs)
)
"""


def uid():
    return str(uuid.uuid4())


def detect_dsh_available():
    explicit = os.environ.get("RUNTIME_DSH_EXE", "").strip()
    if explicit and Path(explicit).is_file():
        return True
    appdata = os.environ.get("APPDATA", "")
    if appdata:
        node_cmd = Path(appdata) / "dsh-desktop" / "harness" / ".desktop-bin" / "node.cmd"
        if node_cmd.is_file():
            for line in node_cmd.read_text(encoding="utf-8", errors="ignore").splitlines():
                m = re.match(r'\s*"([^"]+)"', line)
                if m and Path(m.group(1)).is_file():
                    return True
    local = os.environ.get("LOCALAPPDATA", "")
    if local and (Path(local) / "Programs" / "DSH Desktop" / "DSH Desktop.exe").is_file():
        return True
    return False


class Lab:
    def __init__(self):
        self.phase = "idle"
        self.people, self.rounds = {}, []
        self.proc = self.tmp = self.folder = None
        self.started = False
        self.requirement = self.root = None
        self.source = uid()
        self.trace_offset = 0
        self.tools = []
        self.usage = {}
        self.onboarding = None
        self.dsh_available = detect_dsh_available()
        self.harness = os.environ.get("LAB_HARNESS", "dsh" if self.dsh_available else "files")

    def api(self, path, data=None, method="POST", version=None, key=None):
        headers = {"Authorization": "Bearer " + self.token, "Content-Type": "application/json",
                   "Idempotency-Key": key or uid()}
        if version is not None:
            headers["If-Match"] = f'"{version}"'
        req = Request(self.base + path, data=json.dumps(data).encode() if data is not None else None,
                      headers=headers, method=method)
        try:
            with HTTP.open(req, timeout=15) as response:
                return json.load(response)
        except HTTPError as e:
            raise ValueError(f"{path} ({e.code}) " + e.read().decode()[:350]) from None

    def pg(self, *args, sql=None):
        if args[0] == "initdb":
            result = subprocess.run(args, env=dict(self.pg_env, LC_MESSAGES="C"),
                                    creationflags=HIDDEN, timeout=45,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            if result.returncode:
                log = self.folder / "initdb.log"
                log.write_bytes(result.stdout)
                detail = result.stdout.decode("utf-8", errors="replace").strip()
                raise RuntimeError(f"PostgreSQL 初始化失败，详情见 {log}\n{detail[-310:]}")
            return
        return subprocess.run(args, input=sql, text=True, encoding="utf-8", env=self.pg_env,
                              creationflags=HIDDEN, check=True, timeout=45,
                              stdout=subprocess.PIPE if sql else subprocess.DEVNULL).stdout

    def query(self, sql):
        return json.loads(self.pg("psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", sql=sql))

    def check_dsh_gateway(self):
        if self.harness != "dsh" or os.environ.get("LAB_DSH_DESKTOP") != "1":
            return
        # An SSH listener may accept TCP while its remote destination is down.
        conn = HTTPConnection("127.0.0.1", 18000, timeout=5)
        try:
            conn.request("GET", "/v1/models")
            with conn.getresponse() as response:
                # An unauthenticated probe can be denied even on a healthy gateway.
                if response.status >= 500:
                    raise ValueError(f"DSH 模型网关返回 HTTP {response.status}，请检查远端模型服务。")
        except (OSError, HTTPException) as exc:
            raise ValueError(f"DSH 网关 127.0.0.1:18000 没有返回有效 HTTP 响应（{type(exc).__name__}）。请检查 SSH 隧道和远端模型服务后重试。") from exc
        finally:
            conn.close()

    def start(self, departments, harness=None):
        chosen = (harness or self.harness or "files").strip()
        if chosen not in ("dsh", "files", "off"):
            raise ValueError("不支持的 Harness 类型：" + chosen)
        if os.name == "nt":
            import ctypes
            if ctypes.windll.shell32.IsUserAnAdmin():
                raise RuntimeError("当前测试台以管理员身份运行。请关闭启动窗口，用普通用户双击启动测试台.cmd，再重新发起会议。")
        self.harness = chosen
        desktop = chosen == "dsh" and os.environ.get("LAB_DSH_DESKTOP") == "1"
        if desktop:
            credentials = Path.home() / ".dsh" / ".credentials.yaml"
            if not credentials.is_file():
                raise ValueError("请在 DeepSeek Harness 中配置 deepp 凭据")
            self.check_dsh_gateway()
        self.phase = "opening"
        self.folder = ROOT / "target" / "lab" / datetime.now().strftime("%Y%m%d-%H%M%S-%f")
        self.folder.mkdir(parents=True)
        self.tmp = tempfile.TemporaryDirectory(prefix="company-room-")
        data = Path(self.tmp.name)
        password = secrets.token_hex(24)
        pw = data / "pw"
        pw.write_text(password, encoding="ascii")
        pgport = str(free_port())
        self.pg_env = dict(os.environ, PGHOST="127.0.0.1", PGPORT=pgport, PGUSER="postgres",
                           PGPASSWORD=password, PGDATABASE="postgres", PGCLIENTENCODING="UTF8")
        self.pg("initdb", "-D", str(data / "db"), "-U", "postgres", "-A", "scram-sha-256",
                "--pwfile=" + str(pw), "--locale=C", "-E", "UTF8")
        self.pg("pg_ctl", "-D", str(data / "db"), "-w", "-l", str(self.folder / "postgres.log"),
                "-o", f"-h 127.0.0.1 -p {pgport}", "start")
        self.started = True
        dbpass = secrets.token_hex(24)
        self.pg("psql", "-Xqw", "-v", "ON_ERROR_STOP=1", sql=f"CREATE ROLE tester LOGIN PASSWORD '{dbpass}'")
        self.pg("createdb", "-w", "-O", "tester", "room")
        self.pg_env.update(PGDATABASE="room", PGUSER="tester", PGPASSWORD=dbpass)
        port = str(free_port())
        self.base = "http://127.0.0.1:" + port
        env = dict(os.environ, HOST="127.0.0.1", PORT=port, RUN_MIGRATIONS="true",
                   DATABASE_URL=f"postgres://tester:{dbpass}@127.0.0.1:{pgport}/room",
                   MIGRATIONS_DIR=str(ROOT / "migrations"), RUNTIME_MODEL=MODEL,
                   RUNTIME_MODEL_URL="http://127.0.0.1:18000/v1/chat/completions" if desktop else GATEWAY,
                   RUNTIME_MODEL_KEY="" if desktop else load_hhh_key(), RUNTIME_REASONING_EFFORT="high", RUNTIME_THINKING="true",
                   RUST_LOG="warn,company_lab=debug", NO_COLOR="1",
                   RUNTIME_HARNESS=self.harness, RUNTIME_DSH_WORKSPACE_ROOT=str(data / "dsh"),
                   RUNTIME_DSH_TIMEOUT_SECONDS="1800",
                   RUNTIME_TOOL_ROUNDS="0", RUNTIME_TIMEOUT_SECONDS="600", RUNTIME_CONCURRENCY="2")
        if desktop:
            env["RUNTIME_DSH_DEEPP_CREDENTIALS"] = str(credentials)
        exe = build_server()
        if os.name == "nt":
            # Windows locks a running executable. Keep Cargo's output replaceable.
            exe = shutil.copyfile(exe, data / "ai-company-server.exe")
        self.onboarding = Onboarding(self, LOCK, exe, env)
        log = (self.folder / "server.log").open("wb")
        with log:
            self.token = subprocess.check_output([exe, "init-owner", "主持人"], cwd=ROOT, env=env,
                                                 creationflags=HIDDEN, stderr=log, text=True).strip()
            self.proc = subprocess.Popen([exe], cwd=ROOT, env=env, creationflags=HIDDEN, stdout=log, stderr=log)
        for _ in range(100):
            if self.proc.poll() is not None:
                raise RuntimeError("服务启动失败，请检查 server.log")
            try:
                HTTP.open(self.base + "/health", timeout=1).close()
                break
            except OSError:
                time.sleep(.1)
        else:
            raise RuntimeError("本地服务启动超时")
        company = self.api("/v1/company", {"name": "自主协作实验室", "root_name": "总办"})
        root = company["root_department"]["id"]
        self.director = self.hire("项目负责人", root, None)
        for title in departments:
            dept = self.api("/v1/departments", {"name": title, "parent_id": root})
            head = self.hire(title + "负责人", dept["id"], self.director)
            self.api(f"/v1/departments/{dept['id']}/leader", {"leader_employment_id": head}, "PUT", dept["version"])
        self.phase = "meeting"

    def hire(self, title, dept, manager):
        key = uid()
        pos = self.api("/v1/positions", {"title": title, "responsibilities": [title]}, key="pos-" + key)
        return self.appoint(title, dept, manager, key, pos["id"], head=True)

    def appoint(self, title, dept, manager, key, position, head):
        agent = self.api("/v1/agents", {"name": title, "assignment": {"department_id": dept,
                         "position_id": position, "manager_employment_id": manager}}, key="hire-" + key)
        emp = agent["current"]["id"]
        self.people[emp] = {"name": title, "dept": dept, "head": head}
        return emp

    def snapshot(self):
        if self.phase == "idle":
            return {"phase": "idle", "people": {}, "rounds": [],
                    "harness": self.harness, "dsh_available": self.dsh_available}
        if self.proc.poll() is not None:
            raise RuntimeError("Rust 服务已退出，请查看 " + str(self.folder / "server.log"))
        state = self.query(SNAPSHOT)
        with (self.folder / "server.log").open("rb") as log:
            log.seek(self.trace_offset)
            for line in log:
                if not line.endswith(b"\n"):
                    break
                self.trace_offset += len(line)
                text = line.decode(errors="replace").rstrip()
                usage = re.search(r"^(\S+) .*model-usage ([0-9a-f-]+) (\d+) (\{.*\})$", text)
                if usage:
                    when, job, step, counters = usage.groups()
                    self.usage.setdefault(job, {})[int(step)] = dict(time=when, step=int(step), **json.loads(counters))
                    continue
                batch = re.search(r"tool-batch ([0-9a-f-]+) (\d+) (\d+) (true|false)", text)
                if batch:
                    job, step, ms, first = batch.groups()
                    call = self.usage.get(job, {}).get(int(step))
                    if call is not None:
                        call.update(tool_ms=int(ms), first_write=first == "true")
                    continue
                match = re.search(r"^(\S+) .*tool-call ([0-9a-f-]+) (\d+) (\w+)", text)
                if match:
                    when, job, step, tool = match.groups()
                    self.tools.append(dict(time=when, job=job, step=step, tool=tool))
        for job in state["jobs"]:
            calls = list(self.usage.get(job["id"], {}).values())
            job["calls"] = calls
            total = 0
            for call in calls:
                tokens = call["reasoning_tokens"]
                total = total + tokens if total is not None and tokens is not None else None
                if call.get("first_write"):
                    job["first_write_reasoning_tokens"] = total
            job["reasoning_tokens"] = total if calls else None
        state["tools"] = self.tools
        state["training"] = [dict(record) for record in self.onboarding.records.values()]
        if self.phase == "meeting":
            jobs = {j["id"]: j for j in state["jobs"]}
            state["can_target"] = self.has_full_round(jobs)
            summary = self.rounds[-1]["jobs"].get(self.director) if self.rounds else None
            state["can_release"] = state["can_target"] and jobs.get(summary, {}).get("state") == "done"
        state.update(phase=self.phase, people=self.people, rounds=self.rounds, folder=str(self.folder),
                     requirement=self.requirement, director=self.director,
                     harness=self.harness, dsh_available=self.dsh_available)
        (self.folder / "activity.json").write_text(json.dumps(state, ensure_ascii=False, indent=2), encoding="utf-8")
        return state

    def speak(self, body):
        text = body["text"].strip()
        if not text or self.phase not in ("idle", "meeting"):
            raise ValueError("请在启动会阶段输入发言")
        if self.phase == "idle":
            names = [s.strip() for s in body["departments"].replace("，", ",").split(",") if s.strip()]
            if not names or len(set(names)) != len(names):
                raise ValueError("请填写不重复的部门名称")
            self.requirement = text
            try:
                self.start(names, body.get("harness"))
            except Exception:
                self.close()
                raise
        else:
            self.check_dsh_gateway()
        state = self.snapshot()
        jobs = {j["id"]: j for j in state["jobs"]}
        if any(j["state"] == "ready" for j in jobs.values()):
            raise ValueError("请等待本轮发言结束")
        history = []
        for turn in self.rounds:
            history.append("主持人：" + turn["text"])
            for emp, jid in turn["jobs"].items():
                if jobs[jid]["state"] == "done":
                    history.append(self.people[emp]["name"] + "：" + jobs[jid]["progress"])
        members = [emp for emp in self.people if emp != self.director]
        target = body.get("speaker")
        if target and target not in self.people:
            raise ValueError("请选择参会人员")
        # A failed opening must be retried as a full round before directed questions.
        if target and not self.has_full_round(jobs):
            raise ValueError("请先让全体负责人完成一轮讨论和总结")
        speakers = [emp for emp in members if not target or emp == target]
        speakers.append(self.director)
        turn = {"text": text, "jobs": {}}
        self.rounds.append(turn)
        for emp in speakers:
            r = self.api("/owner/v1/meetings/turn", {
                "speaker": emp, "source": self.source, "topic": text, "discussion": "\n".join(history),
                "summarize": emp == self.director,
                "prior_jobs": list(turn["jobs"].values()),
            })
            turn["jobs"][emp] = r["job_id"]

    def has_full_round(self, jobs):
        return any(turn["jobs"].keys() == self.people.keys()
                   and all(jobs[jid]["state"] == "done" for jid in turn["jobs"].values())
                   for turn in self.rounds)

    def release(self, b):
        if self.phase != "meeting" or not self.rounds:
            raise ValueError("请先召开启动会")
        if not self.snapshot()["can_release"]:
            raise ValueError("请等全体发言和项目负责人总结完成。发言失败时请重新发送。")
        self.check_dsh_gateway()
        goal, requirements = b["goal"].strip(), b["requirement"].strip()
        outputs = [s.strip() for s in b["outputs"].replace("，", ",").split(",") if s.strip()]
        if not goal or not outputs or not requirements or not b["criteria"].strip():
            raise ValueError("请补全任务、交付项和验收条件")
        if len(set(outputs)) != len(outputs) or sum(map(len,outputs)) + len(goal) + len(b["criteria"]) > 2048:
            raise ValueError("交付项不可重复，任务名称、交付项和验收条件合计最多 2048 字。")
        fragments = [{"key": f"part{i}", "text": s.strip()} for i, s in enumerate(requirements.splitlines()) if s.strip()]
        source = {"id": self.source, "version": 1}
        self.api(f"/owner/v1/requirements/{source['id']}/versions/1",
                 {"content": requirements, "fragments": fragments}, "PUT")
        self.root = self.api("/owner/v1/tasks", {"candidate": self.director, "autonomous": True,
            "objective": goal, "criteria": b["criteria"], "brief": {"source": source, "outputs": outputs,
            "refs": [f["key"] for f in fragments]}})["id"]
        self.requirement = requirements
        self.phase = "running"

    def command(self, path, body):
        if path == "/sample":
            return {"text": (HERE / "sample.txt").read_text(encoding="utf-8").strip()}
        if path == "/files":
            task = str(uuid.UUID(body["task"]))
            version = int(body["version"])
            return self.query(f"SELECT outputs FROM task_submissions WHERE task_id='{task}' AND version={version}")
        if path == "/speak":
            self.speak(body)
        elif path == "/release":
            self.release(body)
        elif path == "/hire":
            req = next((r for r in self.snapshot()["requests"] if r["id"] == body["id"]), None)
            if not req:
                raise ValueError("申请已处理")
            action = body["action"]
            if action == "fulfill":
                self.onboarding.enroll(req)
            elif action == "dismiss" and req["id"] not in self.onboarding.records:
                self.api(f"/v1/hiring-requests/{req['id']}/dismiss", {}, version=req["version"])
            else:
                raise ValueError("无效操作")
        elif path == "/review" and self.root:
            self.api(f"/owner/v1/tasks/{self.root}/review", body)
        elif path == "/stop":
            self.close()
        elif path != "/state":
            raise ValueError("未知操作")
        return self.snapshot()

    def close(self):
        if self.onboarding:
            self.onboarding.stop.set()
        if self.proc:
            if self.phase in ("running","meeting") and self.started and self.proc.poll() is None:
                self.snapshot()
                outputs = self.query("SELECT coalesce(json_agg(s),'[]') FROM task_submissions s")
                (self.folder / "deliveries.json").write_text(json.dumps(outputs, ensure_ascii=False, indent=2), encoding="utf-8")
            self.proc.terminate()
            self.proc.wait(timeout=10)
        if self.started:
            self.pg("pg_ctl", "-D", str(Path(self.tmp.name) / "db"), "-w", "-m", "fast", "stop")
        if self.tmp:
            try:
                self.tmp.cleanup()
            except OSError:
                pass
        self.__init__()


lab = Lab()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, code, data, mime="application/json"):
        raw = (json.dumps(data, ensure_ascii=False) if mime=="application/json" else data).encode()
        self.send_response(code)
        self.send_header("Content-Type", mime + "; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Content-Security-Policy", "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' blob:; object-src 'none'; frame-ancestors 'none'; base-uri 'none'")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        if self.headers.get("Host") != self.server.address or self.path != "/":
            return self.reply(404, {})
        page = (HERE / "room.html").read_text(encoding="utf-8").replace("__SESSION__", SESSION)
        self.reply(200, page, "text/html")

    def do_POST(self):
        if (self.headers.get("Host") != self.server.address or self.headers.get("X-Room") != SESSION
                or self.headers.get("Origin") != "http://" + self.server.address):
            return self.reply(403, {})
        try:
            with LOCK:
                data = lab.command(self.path, json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        except Exception as e:
            return self.reply(400, {"error": str(e)[:450]})
        self.reply(200, data)


if __name__ == "__main__":
    port = int(os.environ.get("LAB_PORT", "8765"))
    url = f"http://127.0.0.1:{port}/"
    try:
        server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    except OSError:
        if "--quiet" not in sys.argv:
            webbrowser.open(url)
        raise SystemExit("Port already in use: " + url)
    server.address = f"127.0.0.1:{port}"
    print(url, flush=True)
    if "--quiet" not in sys.argv:
        webbrowser.open(url)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        lab.close()
        server.server_close()
