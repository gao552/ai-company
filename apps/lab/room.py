"""Loopback-only experiment console. The owner opens the project. Employees schedule their own discussions."""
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
 (SELECT r.id,r.employment_id,r.task_id,r.purpose,r.meeting_id,r.dialogue_round,r.owner_request,
 CASE WHEN r.state='ready' AND r.purpose IN ('meeting','kickoff')
      AND NOT EXISTS (SELECT 1 FROM ready_runtime_jobs q WHERE q.id=r.id)
      THEN 'queued' ELSE r.state END AS state,r.steps,r.updated_at,r.queue_position,
 r.input_tokens,r.output_tokens, CASE WHEN r.purpose='agenda' OR r.owner_request IS NOT NULL THEN ''
 WHEN r.purpose='meeting' THEN r.progress
 WHEN r.purpose='plan' AND r.progress IS JSON OBJECT THEN (r.progress::jsonb-'follow_up')::text
 WHEN r.purpose IN ('execute','integrate') AND (r.state='done' OR EXISTS (
     SELECT FROM audit_records a WHERE a.target_id=r.id AND a.action='assistance.answer'
       AND a.before->>'step'=r.steps::text)) THEN ''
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
 'plans',(SELECT coalesce(json_agg(json_build_object('actor',employment_id,'task',task_id,'created',created_at,
 'source',coalesce((SELECT CASE WHEN w.agent_id IS NULL THEN 'duty' ELSE 'initiative' END FROM work_patterns w WHERE w.id=employee_plans.pattern_id),'personal'),
 'due',due_at,'wake_on',wake_on,'ready',ready_at,'reason',reason,'closed',closed_at,'outcome',outcome)
 ORDER BY created_at),'[]') FROM employee_plans),
 'dialogues',(SELECT coalesce(json_agg(json_build_object('id',m.id,'host',m.host,'topic',m.topic,
 'start',m.starts_at,'closed',d.closed_at,'conclusion',d.conclusion)
 ORDER BY m.starts_at),'[]') FROM meetings m JOIN project_dialogues d ON d.id=m.id),
 'meetings',(SELECT coalesce(json_agg(json_build_object('topic',topic,'start',starts_at,'end',ends_at)),'[]')
 FROM (SELECT topic,starts_at,ends_at FROM current_kickoffs
 UNION ALL SELECT m.topic,m.starts_at,m.ends_at FROM meetings m JOIN project_dialogues d ON m.id=d.id
 WHERE d.closed_at IS NULL AND NOT m.cancelled) calendar)
)
"""


def uid():
    return str(uuid.uuid4())


def load_lab_settings(path=ROOT / ".env.lab.local.json"):
    """Local startup preferences only. A project cannot supply host permissions."""
    if not path.is_file():
        return
    settings = json.loads(path.read_text(encoding="utf-8-sig"))
    allowed = {"AI_COMPANY_PROJECTS_ROOT", "LAB_HARNESS", "LAB_DSH_DESKTOP",
               "RUNTIME_DSH_EXE", "RUNTIME_DSH_BIN_JS", "RUNTIME_DSH_PERMISSION_MODE",
               "LAB_CHROME_GOOGLE_LOGIN"}
    if not isinstance(settings, dict) or any(
            k not in allowed or not isinstance(v, str) or "\0" in v for k, v in settings.items()):
        raise ValueError(f"测试台配置项无效，请检查 {path}")
    root = Path(settings.get("AI_COMPANY_PROJECTS_ROOT", ""))
    if not root.is_absolute():
        raise ValueError("本机测试台配置需要绝对路径 AI_COMPANY_PROJECTS_ROOT")
    # Do not carry a host opt-in over to a different set of projects.
    if Path(os.environ.get("AI_COMPANY_PROJECTS_ROOT") or root).resolve() != root.resolve():
        return
    for key, value in settings.items():
        os.environ.setdefault(key, value)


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
    if local:
        for folder, exe_name in (("DSH Desktop", "DSH Desktop.exe"), ("DeepSeek Harness", "DeepSeek Harness.exe")):
            if (Path(local) / "Programs" / folder / exe_name).is_file():
                return True
    return False


class Lab:
    def __init__(self):
        self.phase = "idle"
        self.people, self.rounds = {}, []
        self.proc = self.tmp = self.folder = None
        self.project_id = self.project_dir = self.pgdata = self.server_exe = None
        self.active_projects_root = None
        self.started = False
        self.requirement = self.root = None
        self.source = uid()
        self.trace_offset = 0
        self.tools = []
        self.usage = {}
        self.onboarding = None
        self.dsh_available = detect_dsh_available()
        self.harness = os.environ.get("LAB_HARNESS", "dsh" if self.dsh_available else "files")
        self.permission_mode = os.environ.get("RUNTIME_DSH_PERMISSION_MODE", "").strip() or "workspace-write"
        if self.permission_mode not in ("read-only", "workspace-write", "danger-full-access"):
            raise ValueError("无效的 DSH 权限模式")

    def projects_root(self):
        configured = os.environ.get("AI_COMPANY_PROJECTS_ROOT", "").strip()
        return Path(configured) if configured else (ROOT / "target" / "projects")

    def _project_env(self):
        base = self.active_projects_root or self.projects_root()
        return dict(os.environ, AI_COMPANY_PROJECTS_ROOT=str(base))

    def list_persisted_projects(self):
        root = self.projects_root()
        if not root.is_dir():
            return []
        items = []
        for entry in sorted(root.iterdir(), key=lambda p: p.name):
            if not entry.is_dir():
                continue
            meta_file = entry / "project.json"
            pg_ver = entry / "state" / "pgdata" / "PG_VERSION"
            sess_file = entry / "state" / "lab_session.json"
            if not (meta_file.is_file() and pg_ver.is_file() and sess_file.is_file()):
                continue
            try:
                meta = json.loads(meta_file.read_text(encoding="utf-8"))
                sess = json.loads(sess_file.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                continue
            items.append({
                "id": meta.get("id", entry.name),
                "name": meta.get("name", entry.name),
                "phase": sess.get("phase", "meeting"),
                "harness": sess.get("harness", "dsh"),
                "updated_at": sess.get("updated_at") or meta.get("updated_at_epoch_s", 0),
                "root": str(entry),
                "requirement": (sess.get("requirement") or "")[:120],
            })
        items.sort(key=lambda x: str(x.get("updated_at", "")), reverse=True)
        return items

    def save_session_state(self):
        if not self.project_dir:
            return
        state_dir = self.project_dir / "state"
        state_dir.mkdir(parents=True, exist_ok=True)
        payload = {
            "project_id": self.project_id,
            "phase": self.phase,
            "harness": self.harness,
            "director": getattr(self, "director", None),
            "source": self.source,
            "root": self.root,
            "requirement": self.requirement,
            "rounds": self.rounds,
            "people": self.people,
            "updated_at": datetime.now().isoformat(timespec="seconds"),
        }
        target = state_dir / "lab_session.json"
        tmp = state_dir / f"lab_session.{secrets.token_hex(4)}.tmp"
        tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
        tmp.replace(target)

    def refresh_people_from_db(self):
        rows = self.query(
            """SELECT coalesce(json_agg(json_build_object(
                 'id', e.id, 'name', a.name, 'dept', e.department_id,
                 'head', (e.manager_employment_id IS NULL OR EXISTS(
                     SELECT 1 FROM departments d WHERE d.leader_employment_id = e.id AND d.status = 'active'))
               ) ORDER BY e.created_at), '[]')
               FROM employments e JOIN agents a ON a.id = e.agent_id
               WHERE e.status <> 'ended'"""
        )
        self.people = {
            r["id"]: {"name": r["name"], "dept": r["dept"], "head": bool(r["head"])}
            for r in rows
        }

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

    def _build_runtime_env(self, project_dir, port, pgport, dbpass, desktop):
        tmp = project_dir / "cache" / "tmp"
        env = dict(
            os.environ,
            HOST="127.0.0.1",
            PORT=port,
            RUN_MIGRATIONS="true",
            DATABASE_URL=f"postgres://tester:{dbpass}@127.0.0.1:{pgport}/room",
            MIGRATIONS_DIR=str(ROOT / "migrations"),
            RUNTIME_MODEL=MODEL,
            RUNTIME_MODEL_URL="http://127.0.0.1:18000/v1/chat/completions" if desktop else GATEWAY,
            RUNTIME_MODEL_KEY="" if desktop else load_hhh_key(),
            RUNTIME_REASONING_EFFORT="high",
            RUNTIME_THINKING="true",
            RUST_LOG="warn,company_lab=debug",
            NO_COLOR="1",
            AI_COMPANY_PROJECTS_ROOT=str(self.projects_root()),
            AI_COMPANY_REPO_ROOT=str(project_dir / "repo"),
            AI_COMPANY_ARTIFACTS_ROOT=str(project_dir / "artifacts"),
            RUNTIME_HARNESS=self.harness,
            RUNTIME_DSH_WORKSPACE_ROOT=str(project_dir / "worktrees"),
            RUNTIME_DSH_TEMP_ROOT=str(tmp),
            TEMP=str(tmp), TMP=str(tmp), TMPDIR=str(tmp),
            RUNTIME_DSH_PERMISSION_MODE=self.permission_mode,
            RUNTIME_DSH_TIMEOUT_SECONDS="1800",
            RUNTIME_TOOL_ROUNDS="0",
            RUNTIME_TIMEOUT_SECONDS="600",
            RUNTIME_CONCURRENCY="2",
        )
        if self.harness == "dsh" and self.permission_mode == "danger-full-access":
            tools = self.projects_root().resolve() / ".tools"
            (tools / "bin").mkdir(parents=True, exist_ok=True)
            env["AI_COMPANY_TOOLS_ROOT"] = str(tools)
        if desktop:
            env["RUNTIME_DSH_DEEPP_CREDENTIALS"] = str(Path.home() / ".dsh" / ".credentials.yaml")
        return env

    def _prepare_server_binary(self, project_dir):
        exe = build_server()
        if os.name == "nt":
            # Windows locks a running executable. Copy into rebuildable cache/bin.
            bin_dir = project_dir / "cache" / "bin"
            bin_dir.mkdir(parents=True, exist_ok=True)
            dst = bin_dir / f"ai-company-server-{secrets.token_hex(4)}.exe"
            exe = shutil.copyfile(exe, dst)
        self.server_exe = exe
        return exe

    def _init_project_layout(self, project_id):
        raw_exe = build_server()
        out = subprocess.check_output(
            [raw_exe, "project", "init", project_id],
            cwd=ROOT, env=self._project_env(), creationflags=HIDDEN, text=True, encoding="utf-8"
        )
        info = json.loads(out)
        return Path(info["layout"]["root"]), info

    def _launch_server(self, exe, env, rotate_token=False):
        self.onboarding = Onboarding(self, LOCK, exe, env)
        if self.harness == "dsh":
            preflight = subprocess.run(
                [exe, "preflight-sandbox"], cwd=ROOT, env=env,
                creationflags=HIDDEN, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=45
            )
            if preflight.returncode != 0:
                detail = (preflight.stderr or preflight.stdout or "").strip()
                raise RuntimeError("员工沙箱环境预检未通过：" + detail[-600:])
            (self.folder / "preflight.json").write_text(preflight.stdout, encoding="utf-8")
            env["RUNTIME_SANDBOX_PREFLIGHT"] = "false"
        log = (self.folder / "server.log").open("ab")
        with log:
            if rotate_token:
                self.token = subprocess.check_output(
                    [exe, "rotate-token"], cwd=ROOT, env=env,
                    creationflags=HIDDEN, stderr=log, text=True
                ).strip()
            else:
                self.token = subprocess.check_output(
                    [exe, "init-owner", "主持人"], cwd=ROOT, env=env,
                    creationflags=HIDDEN, stderr=log, text=True
                ).strip()
            self.proc = subprocess.Popen(
                [exe], cwd=ROOT, env=env, creationflags=HIDDEN, stdout=log, stderr=log
            )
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

    def start(self, departments, harness=None, project_id=None):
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
        pid = (project_id or "").strip() or ("proj_" + datetime.now().strftime("%Y%m%d_%H%M%S_%f"))
        self.active_projects_root = self.projects_root()
        project_dir, _ = self._init_project_layout(pid)
        pgdata = project_dir / "state" / "pgdata"
        if (pgdata / "PG_VERSION").is_file():
            raise ValueError(f"项目 `{pid}` 已存在持久化状态库，请使用“打开并恢复”重连，或更换新项目 ID。")
        self.phase = "opening"
        self.project_id = pid
        self.project_dir = project_dir
        self.pgdata = pgdata
        self.folder = project_dir / "logs"
        self.folder.mkdir(parents=True, exist_ok=True)
        password = secrets.token_hex(24)
        dbpass = secrets.token_hex(24)
        pw = project_dir / "cache" / "tmp" / f"pw_{secrets.token_hex(6)}"
        pw.write_text(password, encoding="ascii")
        pgport = str(free_port())
        self.pg_env = dict(os.environ, PGHOST="127.0.0.1", PGPORT=pgport, PGUSER="postgres",
                           PGPASSWORD=password, PGDATABASE="postgres", PGCLIENTENCODING="UTF8")
        self.pg("initdb", "-D", str(pgdata), "-U", "postgres", "-A", "scram-sha-256",
                "--pwfile=" + str(pw), "--locale=C", "-E", "UTF8")
        try:
            pw.unlink()
        except OSError:
            pass
        (project_dir / "state" / "pg_credentials.json").write_text(
            json.dumps({"pg_password": password, "db_password": dbpass}), encoding="utf-8"
        )
        self.pg("pg_ctl", "-D", str(pgdata), "-w", "-l", str(self.folder / "postgres.log"),
                "-o", f"-h 127.0.0.1 -p {pgport}", "start")
        self.started = True
        self.pg("psql", "-Xqw", "-v", "ON_ERROR_STOP=1", sql=f"CREATE ROLE tester LOGIN PASSWORD '{dbpass}'")
        self.pg("createdb", "-w", "-O", "tester", "room")
        self.pg_env.update(PGDATABASE="room", PGUSER="tester", PGPASSWORD=dbpass)
        port = str(free_port())
        self.base = "http://127.0.0.1:" + port
        env = self._build_runtime_env(project_dir, port, pgport, dbpass, desktop)
        exe = self._prepare_server_binary(project_dir)
        self._launch_server(exe, env, rotate_token=False)
        company = self.api("/v1/company", {"name": "自主协作实验室", "root_name": "总办"})
        root = company["root_department"]["id"]
        self.director = self.hire("项目负责人", root, None)
        for title in departments:
            dept = self.api("/v1/departments", {"name": title, "parent_id": root})
            head = self.hire(title + "负责人", dept["id"], self.director)
            self.api(f"/v1/departments/{dept['id']}/leader", {"leader_employment_id": head}, "PUT", dept["version"])
        self.phase = "meeting"
        self.save_session_state()

    def reopen(self, project_id, harness=None):
        if self.phase != "idle":
            raise ValueError("当前已有运行中的实验，请先结束当前实验后再打开其他项目。")
        pid = (project_id or "").strip()
        if not pid:
            raise ValueError("请指定要恢复的项目 ID")
        if os.name == "nt":
            import ctypes
            if ctypes.windll.shell32.IsUserAnAdmin():
                raise RuntimeError("当前测试台以管理员身份运行。请关闭启动窗口，用普通用户双击启动测试台.cmd，再重新打开项目。")
        self.active_projects_root = self.projects_root()
        project_dir, _ = self._init_project_layout(pid)
        pgdata = project_dir / "state" / "pgdata"
        creds_file = project_dir / "state" / "pg_credentials.json"
        sess_file = project_dir / "state" / "lab_session.json"
        if not (pgdata / "PG_VERSION").is_file() or not creds_file.is_file() or not sess_file.is_file():
            raise ValueError(f"项目 `{pid}` 缺少持久化数据库或会话状态，无法恢复。")
        saved = json.loads(sess_file.read_text(encoding="utf-8"))
        creds = json.loads(creds_file.read_text(encoding="utf-8"))
        chosen = (harness or saved.get("harness") or self.harness or "files").strip()
        if chosen not in ("dsh", "files", "off"):
            raise ValueError("不支持的 Harness 类型：" + chosen)
        self.harness = chosen
        desktop = chosen == "dsh" and os.environ.get("LAB_DSH_DESKTOP") == "1"
        if desktop:
            credentials = Path.home() / ".dsh" / ".credentials.yaml"
            if not credentials.is_file():
                raise ValueError("请在 DeepSeek Harness 中配置 deepp 凭据")
            self.check_dsh_gateway()
        self.phase = "opening"
        self.project_id = pid
        self.project_dir = project_dir
        self.pgdata = pgdata
        self.folder = project_dir / "logs"
        self.folder.mkdir(parents=True, exist_ok=True)
        pgport = str(free_port())
        self.pg_env = dict(
            os.environ,
            PGHOST="127.0.0.1",
            PGPORT=pgport,
            PGUSER="postgres",
            PGPASSWORD=creds["pg_password"],
            PGDATABASE="postgres",
            PGCLIENTENCODING="UTF8",
        )
        self.pg("pg_ctl", "-D", str(pgdata), "-w", "-l", str(self.folder / "postgres.log"),
                "-o", f"-h 127.0.0.1 -p {pgport}", "start")
        self.started = True
        self.pg_env.update(PGDATABASE="room", PGUSER="tester", PGPASSWORD=creds["db_password"])
        port = str(free_port())
        self.base = "http://127.0.0.1:" + port
        env = self._build_runtime_env(project_dir, port, pgport, creds["db_password"], desktop)
        exe = self._prepare_server_binary(project_dir)
        self._launch_server(exe, env, rotate_token=True)
        self.director = saved.get("director")
        self.source = saved.get("source") or uid()
        self.root = saved.get("root")
        self.requirement = saved.get("requirement")
        self.rounds = saved.get("rounds") or []
        self.phase = saved.get("phase") or ("running" if self.root else "meeting")
        self.refresh_people_from_db()
        self.save_session_state()

    def clean_cache(self, project_id=None):
        pid = (project_id or self.project_id or "").strip()
        if not pid:
            raise ValueError("请指定要清理缓存的项目 ID")
        raw_exe = build_server()
        cmd = [raw_exe, "project", "clean-cache", pid]
        out = subprocess.check_output(
            cmd, cwd=ROOT, env=self._project_env(), creationflags=HIDDEN, text=True, encoding="utf-8"
        )
        return json.loads(out)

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
                    "harness": self.harness, "dsh_available": self.dsh_available,
                    "projects_root": str(self.projects_root()), "permission_mode": self.permission_mode,
                    "projects": self.list_persisted_projects()}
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
                     project_id=self.project_id, project_root=str(self.project_dir) if self.project_dir else None,
                     requirement=self.requirement, director=self.director,
                     harness=self.harness, dsh_available=self.dsh_available, permission_mode=self.permission_mode)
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
                self.start(names, body.get("harness"), body.get("project_id"))
            except Exception:
                self.close()
                raise
        else:
            self.check_dsh_gateway()
        state = self.snapshot()
        jobs = {j["id"]: j for j in state["jobs"]}
        if any(j["state"] == "ready" and j["purpose"] == "meeting" and not j.get("meeting_id") for j in jobs.values()):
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
        self.save_session_state()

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
        if len(set(outputs)) != len(outputs):
            raise ValueError("交付项不可重复。")
        if len(goal) + len(b["criteria"]) > 2048:
            raise ValueError("任务名称与基础验收条件合计最多 2048 字，工程细则请拆入需求正文或交付项。")
        if len(outputs) > 256 or sum(map(len, outputs)) > 16384:
            raise ValueError("交付项数量最多 256 项且合计最多 16384 字，大型工程请改用目录清单交付。")
        fragments = [{"key": f"part{i}", "text": s.strip()} for i, s in enumerate(requirements.splitlines()) if s.strip()]
        source = {"id": self.source, "version": 1}
        self.api(f"/owner/v1/requirements/{source['id']}/versions/1",
                 {"content": requirements, "fragments": fragments}, "PUT")
        self.root = self.api("/owner/v1/tasks", {"candidate": self.director, "autonomous": True,
            "objective": goal, "criteria": b["criteria"], "brief": {"source": source, "outputs": outputs,
            "refs": [f["key"] for f in fragments]}})["id"]
        self.requirement = requirements
        self.phase = "running"
        self.save_session_state()

    def command(self, path, body):
        if path == "/assistance":
            if body:
                if self.phase != "running" or set(body) != {"id", "step", "completed"}:
                    raise ValueError("无效的协助答复")
                job = uuid.UUID(body["id"])
                return self.api(f"/owner/v1/jobs/{job}/assistance",
                                {"step": body["step"], "completed": body["completed"]})
            pending = self.api("/owner/v1/assistance", method="GET") if self.phase == "running" else []
            for item in pending:
                item["name"] = self.people.get(item["employee"], {}).get("name", "")
            return {"project": self.project_id, "phase": self.phase, "pending": pending}
        if path == "/work-profile":
            employee = str(uuid.UUID(body["employee"]))
            if self.phase == "idle" or employee not in self.people:
                raise ValueError("请选择当前团队的员工")
            target = f"/owner/v1/employments/{employee}/work-profile"
            if "profile" in body:
                return self.api(target, body["profile"], method="PUT")
            return self.api(target, method="GET")
        if path == "/sample":
            return {"text": (HERE / "sample.txt").read_text(encoding="utf-8").strip()}
        if path == "/files":
            task = str(uuid.UUID(body["task"]))
            version = int(body["version"])
            return self.query(f"SELECT outputs FROM task_submissions WHERE task_id='{task}' AND version={version}")
        if path == "/speak":
            self.speak(body)
        elif path == "/open":
            try:
                self.reopen(body.get("project_id"), body.get("harness"))
            except Exception:
                self.close()
                raise
        elif path == "/clean-cache":
            return self.clean_cache(body.get("project_id"))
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
        pid = self.project_id
        pgdata = self.pgdata
        if self.onboarding:
            self.onboarding.stop.set()
        if self.proc:
            if self.phase in ("running", "meeting") and self.started and self.proc.poll() is None:
                try:
                    self.snapshot()
                    outputs = self.query("SELECT coalesce(json_agg(s),'[]') FROM task_submissions s")
                    (self.folder / "deliveries.json").write_text(json.dumps(outputs, ensure_ascii=False, indent=2), encoding="utf-8")
                    self.save_session_state()
                except Exception:
                    pass
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.started and pgdata and pgdata.is_dir():
            try:
                self.pg("pg_ctl", "-D", str(pgdata), "-w", "-m", "fast", "stop")
            except Exception:
                pass
        # Preserve durable repo, worktrees, artifacts, releases, state/pgdata and logs.
        # Only prune rebuildable cache directories (cache/tmp, cache/dsh_home, cache/bin).
        if pid:
            try:
                self.clean_cache(pid)
            except Exception:
                pass
        if self.tmp:
            try:
                self.tmp.cleanup()
            except OSError:
                pass
        self.__init__()


if __name__ == "__main__":
    load_lab_settings()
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
        if mime == "text/html":
            self.send_header("X-Room", SESSION)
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
