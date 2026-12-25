"""Local company console. A team can operate before, between and after projects."""
import json, os, re, secrets, shutil, subprocess, sys, tempfile, threading, time, uuid, webbrowser
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import unquote
from urllib.request import Request, build_opener, ProxyHandler

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path[:0] = [str(HERE), str(ROOT / "tests"), str(ROOT / "dsh-poc")]
import materials
import deliveries
from isolation import company_codex_home, configure_isolation, recovery_policy, verify_isolation
from training import Onboarding, training_env
from company import CompanyLifecycle, read_json, save_json
from e2e import build_server, free_port
from gateway_proxy import load_hhh_key

HTTP = build_opener(ProxyHandler({}))
MODEL = "deepseek-v4.1-flash"
GATEWAY = "http://10.216.40.117:18000/v1/chat/completions"
HIDDEN = getattr(subprocess, "CREATE_NO_WINDOW", 0)
LOCK = threading.Lock()
SESSION = secrets.token_urlsafe(32)

# Lightweight command checks and the dashboard share queue and visibility rules.
JOB_STATE = """CASE WHEN r.state='ready' AND r.purpose IN ('meeting','kickoff')
      AND NOT EXISTS (SELECT 1 FROM ready_runtime_jobs q WHERE q.id=r.id)
      THEN 'queued' ELSE r.state END"""
JOB_PROGRESS = """CASE WHEN r.purpose='agenda' OR r.owner_request IS NOT NULL OR EXISTS(
     SELECT FROM employee_plans help WHERE help.support_origin=r.id AND help.support_step=r.steps) THEN ''
 WHEN r.purpose='meeting' THEN r.progress
 WHEN r.purpose='plan' AND r.progress IS JSON OBJECT THEN (r.progress::jsonb-'follow_up')::text
 WHEN r.purpose IN ('execute','integrate') AND (r.state='done' OR EXISTS (
     SELECT FROM audit_records a WHERE a.target_id=r.id AND
       ((a.action='assistance.answer' AND a.before->>'step'=r.steps::text)
        OR (a.action='access.request' AND a.after->>'step'=r.steps::text)))) THEN ''
 ELSE left(r.progress,4000) END"""
PENDING_REQUESTS = """SELECT coalesce(json_agg(json_build_object('id',id,'actor',requester_employment_id,
 'title',role_title,'reason',reason,'version',version,'skills',skills_required,
 'responsibilities',responsibilities,'origin',origin,'dept',requesting_department_id,
 'department',(SELECT name FROM departments WHERE id=requesting_department_id))),'[]') FROM hiring_requests
 WHERE status='pending' AND requester_employment_id IS NOT NULL AND (related_task_id IS NULL OR related_task_id IN (SELECT * FROM selected))"""

# No private transcript, workspace, raw prompt or model reasoning is exported.
SNAPSHOT = f"""
SELECT json_build_object(
 'jobs',(SELECT coalesce(json_agg(j ORDER BY j.queue_position),'[]') FROM
 (SELECT r.id,r.employment_id,r.task_id,r.task_version,r.purpose,r.meeting_id,r.dialogue_round,r.owner_request,r.access_kind,
 {JOB_STATE} AS state,r.steps,r.updated_at,r.queue_position,
 r.input_tokens,r.output_tokens, {JOB_PROGRESS} AS progress,
 CASE WHEN r.purpose='execute' AND r.state='done' AND r.progress IS JSON OBJECT
      THEN r.progress::jsonb->'self_review' END AS self_review,
 CASE WHEN r.purpose='execute' AND r.state='done' AND r.progress IS JSON OBJECT
      THEN r.progress::jsonb->'task_review' END AS task_review,
 EXISTS(SELECT 1 FROM scoped_runtime_jobs s WHERE s.id=r.id) AS current
 FROM selected_jobs r) j),
 'attempts',(SELECT coalesce(json_agg(x ORDER BY coalesce(x.started_at,x.finished_at),x.id),'[]') FROM
 (SELECT a.id,a.job_id,r.employment_id,e.agent_id,r.task_id,r.task_version,a.step,a.scope,
         a.started_at,a.finished_at,a.action,a.outcome,a.job_state,a.input_tokens,a.output_tokens,
         (SELECT coalesce(json_agg(json_build_object('id',c.id,'tool',c.tool,'started_at',c.started_at,
             'finished_at',c.finished_at,'outcome',c.outcome,'exit_code',c.exit_code)
             ORDER BY c.started_at,c.id),'[]') FROM work_tool_calls c WHERE c.attempt_id=a.id) AS tools
  FROM selected_jobs r JOIN work_attempts a ON a.job_id=r.id JOIN employments e ON e.id=r.employment_id) x),
 'tasks',(SELECT coalesce(json_agg(json_build_object('id',id,'parent',parent_id,'actor',coalesce(assignee,candidate),
 'title',objective,'version',version,'state',state,'delivery',delivery,
 'dependencies',ARRAY(SELECT prerequisite FROM task_dependencies WHERE task_id=t.id ORDER BY prerequisite),
 'bindings',ARRAY(SELECT json_build_object('input',input_name,'source',source,'output',output_name,'kind',kind,'phase',required_at)
    FROM task_bindings WHERE target=t.id ORDER BY input_name),
 'criteria',criteria,'outputs',brief->'outputs','spec_refs',brief->'spec_refs','source',brief->'source')),'[]') FROM tasks t WHERE id IN (SELECT * FROM selected)),
 'events',(SELECT coalesce(json_agg(json_build_object('time',occurred_at,'action',action,'task',task_id,'version',version,
 'actor',actor_employment,'note',left(note,4000)) ORDER BY occurred_at),'[]') FROM task_events WHERE task_id IN (SELECT * FROM selected)),
 'requests',({PENDING_REQUESTS}),
 'files',(SELECT coalesce(json_agg(json_build_object('task',s.task_id,'version',s.version,'keys',jsonb_object_keys_list.keys,
 'title',t.objective,'submitted',e.occurred_at,'root',t.parent_id IS NULL,'employee',e.actor_employment,
 'revision',t.brief->'source'->'version') ORDER BY e.occurred_at DESC),'[]')
 FROM scoped_submissions s JOIN tasks t ON t.id=s.task_id JOIN task_events e ON e.task_id=s.task_id AND e.version=s.version
 CROSS JOIN LATERAL (SELECT json_agg(k) AS keys FROM jsonb_object_keys(s.outputs) k) jsonb_object_keys_list),
 'support',(SELECT coalesce(json_agg(json_build_object('actor',r.employment_id,'helper',h.employment_id,
    'task',r.task_id,'until',h.support_until,'status',coalesce(h.outcome,
        CASE WHEN h.support_tools THEN 'checking' ELSE 'pending' END)) ORDER BY h.created_at DESC),'[]')
    FROM employee_plans h JOIN selected_jobs r ON r.id=h.support_origin),
 'plans',(SELECT coalesce(json_agg(json_build_object('actor',employment_id,'task',task_id,'created',created_at,
 'source',coalesce((SELECT CASE WHEN w.agent_id IS NULL THEN 'duty' ELSE 'initiative' END FROM work_patterns w WHERE w.id=employee_plans.pattern_id),'personal'),
 'due',due_at,'wake_on',wake_on,'ready',ready_at,'reason',reason,'closed',closed_at,'outcome',outcome)
 ORDER BY created_at),'[]') FROM employee_plans WHERE consultation IS NULL AND (task_id IS NULL OR task_id IN (SELECT * FROM selected))),
 'dialogues',(SELECT coalesce(json_agg(json_build_object('id',m.id,'host',m.host,'topic',m.topic,
 'start',m.starts_at,'closed',d.closed_at,'conclusion',d.conclusion)
 ORDER BY m.starts_at),'[]') FROM meetings m JOIN discussions d ON d.id=m.id),
 'meetings',(SELECT coalesce(json_agg(json_build_object('topic',topic,'start',starts_at,'end',ends_at)),'[]')
 FROM (SELECT topic,starts_at,ends_at FROM current_kickoffs WHERE task_id IN (SELECT * FROM selected)
 UNION ALL SELECT m.topic,m.starts_at,m.ends_at FROM meetings m JOIN discussions d ON m.id=d.id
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
               "RUNTIME_CODEX_EXE", "RUNTIME_CODEX_HOME", "RUNTIME_CODEX_MODEL", "RUNTIME_CODEX_REASONING_EFFORT",
               "RUNTIME_DSH_EXE", "RUNTIME_DSH_BIN_JS", "RUNTIME_DSH_PERMISSION_MODE",
               "LAB_CHROME_GOOGLE_LOGIN", "LAB_FFMPEG", "RUNTIME_SANDBOX_IMAGE",
               "LAB_LEARNING_TURNS", "LAB_STUDY_SEARCH", "LAB_EMPLOYEE_STUDY_WEB"}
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


def codex_executable():
    configured = os.environ.get("RUNTIME_CODEX_EXE", "").strip()
    if configured:
        path = Path(configured)
        return str(path.resolve()) if path.is_file() else None
    exe = shutil.which("codex.exe" if os.name == "nt" else "codex")
    if exe or os.name != "nt":
        return exe
    # Explorer launches need not inherit the desktop app's private PATH.
    try:
        lookup = subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                                 "(Get-AppxPackage -Name OpenAI.Codex).InstallLocation"],
                                capture_output=True, timeout=6, creationflags=HIDDEN, text=True)
        for folder in lookup.stdout.splitlines():
            path = Path(folder.strip()) / "app" / "resources" / "codex.exe"
            if path.is_absolute() and path.is_file():
                return str(path)
    except (OSError, subprocess.TimeoutExpired, UnicodeError):
        pass
    return None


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


class Lab(CompanyLifecycle):
    def __init__(self):
        self.phase = "idle"
        self.people, self.rounds = {}, []
        self.materials = []
        self.project_lead = None
        self.proc = self.folder = None
        self.project_id = self.project_dir = self.pgdata = self.server_exe = None
        self.company_dir = self.company_id = self.company_name = self.director = None
        self.staffing, self.history = [], []
        self.active_projects_root = None
        self.started = False
        self.requirement = self.root = None
        self.source = uid()
        self.trace_offset = 0
        self.tools = []
        self.usage = {}
        self.execution_policy = None
        self._preflight_env = {}
        self._verified_backends = set()
        self.onboarding = None
        self.dsh_available = detect_dsh_available()
        self.codex_exe = codex_executable()
        self.bindings = {}
        self.dsh_configured = False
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

    def refresh_people_from_db(self):
        rows = self.query(
            """SELECT coalesce(json_agg(json_build_object(
                 'id', e.id, 'name', a.name, 'dept', e.department_id,
                 'head', (e.manager_employment_id IS NULL OR EXISTS(
                     SELECT 1 FROM departments d WHERE d.leader_employment_id = e.id AND d.status = 'active'))
               ) ORDER BY e.created_at), '[]')
               FROM employments e JOIN agents a ON a.id = e.agent_id
               WHERE e.status = 'active'"""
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

    def _dashboard_query(self, sql):
        # The nested job views otherwise take seconds to plan. Each query
        # runs in a fresh psql session, separate from the workers' connections.
        settings = "SET join_collapse_limit=1; SET from_collapse_limit=1;\n"
        if self.phase != "running" or not self.project_lead:
            return self.query(settings + self.scoped(sql))
        # The persisted stage is authoritative even if the lab was interrupted
        # before it could save its session. Avoid a second psql process per poll.
        query = f"SELECT json_build_array((SELECT row_to_json(s) FROM current_stage s), ({sql}))"
        current, data = self.query(settings + self.scoped(query, stage_query=self._stage_query()))
        if current:
            self.root, self.requirement = current["id"], current["content"]
        return data

    def check_dsh_gateway(self, participants):
        if os.environ.get("LAB_DSH_DESKTOP") != "1":
            return
        if not any(self.bindings.get(key, self.harness) == "dsh" for key in participants):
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
        endpoint = "http://127.0.0.1:18000/v1/chat/completions" if desktop else GATEWAY
        try:
            if self.harness == "codex" and not self.dsh_available:
                endpoint, key = "", ""
            else:
                key = "" if desktop else load_hhh_key()
        except (OSError, KeyError, RuntimeError):
            if self.project_id and self.harness != "codex":
                raise ValueError("请先配置模型网关凭据") from None
            endpoint, key = "", ""
        env = dict(
            os.environ,
            HOST="127.0.0.1",
            PORT=port,
            RUN_MIGRATIONS="true",
            DATABASE_URL=f"postgres://tester:{dbpass}@127.0.0.1:{pgport}/room",
            MIGRATIONS_DIR=str(ROOT / "migrations"),
            AI_COMPANY_RESEARCH_PYTHON=sys.executable,
            AI_COMPANY_EMBEDDING_PYTHON=sys.executable,
            AI_COMPANY_RESEARCH_READER=str(HERE / "premeeting_reader.py"),
            RUNTIME_MODEL=MODEL,
            RUNTIME_MODEL_URL=endpoint,
            RUNTIME_MODEL_KEY=key,
            RUNTIME_REASONING_EFFORT="high",
            RUNTIME_THINKING="true",
            RUST_LOG="warn,company_lab=debug",
            NO_COLOR="1",
            AI_COMPANY_TRAINING_ROOT=str(self.company_dir / "training"),
            AI_COMPANY_PROJECTS_ROOT=str(self.active_projects_root or self.projects_root()),
            AI_COMPANY_REPO_ROOT=str(project_dir / "repo"),
            AI_COMPANY_TEAM_WORKSPACE=str(project_dir / "repo") if self.project_id else "",
            AI_COMPANY_PROJECT_SOURCE=self.source if self.project_id else "",
            AI_COMPANY_ARTIFACTS_ROOT=str(project_dir / "artifacts"),
            AI_COMPANY_USAGE_PYTHON=str(Path(sys.executable).resolve()),
            RUNTIME_HARNESS=self.harness,
            RUNTIME_WORKSPACE_ROOT=str(project_dir / "worktrees"),
            RUNTIME_DSH_WORKSPACE_ROOT=str(project_dir / "worktrees"),
            RUNTIME_DSH_TEMP_ROOT=str(tmp),
            TEMP=str(tmp), TMP=str(tmp), TMPDIR=str(tmp),
            RUNTIME_DSH_PERMISSION_MODE=self.permission_mode,
            RUNTIME_DSH_TIMEOUT_SECONDS="1800",
            RUNTIME_TOOL_ROUNDS="0",
            RUNTIME_TIMEOUT_SECONDS="600",
            RUNTIME_CONCURRENCY="2",
        )
        decoder_bin = ROOT / "target" / "lab-tools" / "media" / "bin"
        if (decoder_bin / "ffmpeg.exe").is_file():
            env["PATH"] = str(decoder_bin) + os.pathsep + env.get("PATH", "")
            env["AI_COMPANY_VIDEO_DECODER"] = str(decoder_bin / "ffmpeg.exe")
        self.dsh_configured = self.dsh_available and bool(endpoint)
        if self.codex_exe:
            env["RUNTIME_CODEX_EXE"] = self.codex_exe
        env.pop("RUNTIME_HARNESS_BINDINGS", None)
        if self.company_dir and self.harness in ("dsh", "codex"):
            path = self.company_dir / "state" / "employee_harnesses.json"
            if not path.exists():
                save_json(path, {})
            self.bindings = read_json(path)
            if not isinstance(self.bindings, dict) or any(v not in ("dsh", "codex") for v in self.bindings.values()):
                raise ValueError("员工运行环境存档无效")
            env["RUNTIME_HARNESS_BINDINGS"] = str(path)
        if (self.harness == "dsh" or (self.harness == "codex" and self.dsh_configured)) and self.permission_mode == "danger-full-access":
            tools = self.projects_root().resolve() / ".tools"
            (tools / "bin").mkdir(parents=True, exist_ok=True)
            env["AI_COMPANY_TOOLS_ROOT"] = str(tools)
        if desktop:
            env["RUNTIME_DSH_DEEPP_CREDENTIALS"] = str(Path.home() / ".dsh" / ".credentials.yaml")
        configure_isolation(getattr(self, "execution_policy", None), project_dir, env, self.harness, self.bindings)
        return env

    def _prepare_server_binary(self, project_dir):
        if self.server_exe:
            return self.server_exe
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
        raw_exe = self.server_exe or build_server()
        out = subprocess.check_output(
            [raw_exe, "project", "init", project_id],
            cwd=ROOT, env=self._project_env(), creationflags=HIDDEN, text=True, encoding="utf-8"
        )
        info = json.loads(out)
        return Path(info["layout"]["root"]), info

    def _preflight(self, exe, env, backend):
        if self.execution_policy and backend == "codex" and (not self.codex_exe or not company_codex_home(env)):
            raise RuntimeError("请配置公司独立的 RUNTIME_CODEX_HOME、config.toml 和 Codex CLI")
        if backend in self._verified_backends:
            return
        preflight = subprocess.run(
            [exe, "preflight-sandbox"], cwd=ROOT, env=dict(env, RUNTIME_HARNESS=backend),
            creationflags=HIDDEN, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=45
        )
        if preflight.returncode != 0:
            detail = (preflight.stderr or preflight.stdout or "").strip()
            raise RuntimeError(f"{backend} 员工沙箱环境预检未通过：" + detail[-600:])
        if self.execution_policy:
            verify_isolation(self.execution_policy, backend, json.loads(preflight.stdout))
        elif os.name == "nt" and self.project_id and backend == "codex":
            report = json.loads(preflight.stdout)
            if report.get("backend") != "codex" or report.get("workspace_preflight") != "passed":
                raise RuntimeError("缺少 Windows Codex 工作区预检结果，请检查服务版本和 MXC 配置")
        name = "preflight.json" if backend == self.harness else f"preflight-{backend}.json"
        (self.folder / name).write_text(preflight.stdout, encoding="utf-8")
        if self.execution_policy or self.project_id:
            self._verified_backends.add(backend)

    def _launch_server(self, exe, env, rotate_token=False):
        # A successful check belongs only to the current server and workspace.
        self._verified_backends.clear()
        if self.execution_policy:
            self._preflight_env = training_env(env)
            for backend in dict.fromkeys([self.harness, *self.bindings.values()]):
                self._preflight(exe, self._preflight_env, backend)
        elif self.harness == "codex" or (self.harness == "dsh" and self.project_id):
            self._preflight(exe, env, self.harness)
            if os.name == "nt" and self.project_id and self.harness == "dsh":
                self._preflight_env = training_env(env)
                self._preflight_env["AI_COMPANY_PROJECT_SOURCE"] = env["AI_COMPANY_PROJECT_SOURCE"]
                if "codex" in self.bindings.values():
                    self._preflight(exe, self._preflight_env, "codex")
            env["RUNTIME_SANDBOX_PREFLIGHT"] = "false"
        if self.onboarding is None:
            self.onboarding = Onboarding(self, LOCK, exe, env)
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

    def _database(self, fresh):
        project_dir = self.company_dir
        self.execution_policy = recovery_policy(project_dir)
        if self.execution_policy:
            if self.harness not in ("dsh", "codex"):
                raise RuntimeError("容器隔离模式只支持 DSH 和 Codex")
            self.permission_mode = "workspace-write"
        pgdata = self.pgdata = project_dir / "state" / "pgdata"
        self.folder = project_dir / "logs"
        self.folder.mkdir(parents=True, exist_ok=True)
        if not fresh:
            creds = json.loads((project_dir / "state" / "pg_credentials.json").read_text(encoding="utf-8"))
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
            return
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

    def _serve(self, fresh=False):
        workspace = self.project_dir or self.company_dir
        self.folder = workspace / "logs"
        self.trace_offset, self.tools, self.usage = 0, [], {}
        port = str(free_port())
        self.base = "http://127.0.0.1:" + port
        desktop = self.harness in ("dsh", "codex") and os.environ.get("LAB_DSH_DESKTOP") == "1"
        env = self._build_runtime_env(workspace, port, self.pg_env["PGPORT"], self.pg_env["PGPASSWORD"], desktop)
        exe = self._prepare_server_binary(self.company_dir)
        self._launch_server(exe, env, rotate_token=not fresh)

    def _stop_service(self, *, keep_training=False):
        if self.onboarding and not keep_training:
            self.onboarding.stop.set()
            self.onboarding = None
        if self.proc:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=10)
        self.proc = None

    def clean_cache(self, project_id=None):
        pid = (project_id or self.project_id or "").strip()
        if not pid:
            raise ValueError("请指定要清理缓存的项目 ID")
        raw_exe = self.server_exe if self.company_id and self.server_exe else build_server()
        cmd = [raw_exe, "project", "clean-cache", pid]
        out = subprocess.check_output(
            cmd, cwd=ROOT, env=self._project_env(), creationflags=HIDDEN, text=True, encoding="utf-8"
        )
        return json.loads(out)

    def appoint(self, title, dept, manager, key, position, head):
        agent = self.api("/v1/agents", {"name": title, "assignment": {"department_id": dept,
                         "position_id": position, "manager_employment_id": manager}}, key="hire-" + key)
        emp = agent["current"]["id"]
        self.people[emp] = {"name": title, "dept": dept, "head": head}
        return emp

    def _check_service(self):
        if self.proc.poll() is not None:
            raise RuntimeError("Rust 服务已退出，请查看 " + str(self.folder / "server.log"))

    def _questions(self):
        return self.api(f"/owner/v1/consultations/{self.source}", method="GET") if self.project_id else []

    def _can_release(self, jobs=None):
        last = self.rounds[-1]["jobs"] if self.rounds else {}
        if (self.project_lead or self.director) not in last:
            return False
        if jobs is None:
            self._check_service()
            done = set(self.query(self.scoped(
                "SELECT coalesce(json_agg(id),'[]') FROM selected_jobs WHERE state='done'")))
        else:
            done = {j["id"] for j in jobs if j["state"] == "done"}
        return all(jid in done for jid in last.values())

    def _pending_request(self, key, *, include_staffing=False):
        self._check_service()
        if include_staffing:
            for seat in self.staffing:
                if seat["id"] == key and not seat.get("employment"):
                    return seat
        return next((r for r in self._dashboard_query(PENDING_REQUESTS) if r["id"] == key), None)

    def snapshot(self, *, operations=None):
        if self.phase == "idle":
            return {"phase": "idle", "people": {}, "rounds": [],
                    "harness": self.harness, "dsh_available": self.dsh_available, "codex_available": bool(self.codex_exe),
                    "isolated_codex_available": bool(self.codex_exe and company_codex_home(os.environ)),
                    "projects_root": str(self.projects_root()), "permission_mode": self.permission_mode,
                    "companies": self.list_companies(), "projects": self.list_persisted_projects()}
        self._check_service()
        state = self._dashboard_query(SNAPSHOT)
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
                    # Step numbers can repeat across tool continuations and retries.
                    # The original byte position is stable when a log is replayed.
                    record = dict(time=when, step=int(step), log_offset=self.trace_offset - len(line), **json.loads(counters))
                    self.usage.setdefault(job, {})[record["log_offset"]] = record
                    continue
                batch = re.search(r"tool-batch ([0-9a-f-]+) (\d+) (\d+) (true|false)", text)
                if batch:
                    job, step, ms, first = batch.groups()
                    call = next((c for c in reversed(self.usage.get(job, {}).values())
                                 if c["step"] == int(step) and c.get("usage_kind") != "summary"), None)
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
        job_ids = {j["id"] for j in state["jobs"]}
        state["tools"] = [t for t in self.tools if t["job"] in job_ids]
        state["training"] = [{k: v for k, v in record.items() if k != "handbook_draft"}
                             for record in self.onboarding.records.values()]
        state["team"] = self.team()
        state["operations"] = self.operations() if operations is None else operations
        state["shared_workspace"] = str(self.project_dir / "repo") if self.project_dir else None
        lead = self.project_lead or self.director
        questions = self._questions()
        state["consultations"] = [q for q in questions if not q.get("research")]
        state["research"] = [q for q in questions if q.get("research")]
        if self.phase == "meeting":
            state["can_target"] = True
            state["can_release"] = self._can_release(state["jobs"])
        state.update(phase=self.phase, people=self.people, rounds=self.rounds, materials=self.materials,
                     folder=str(self.folder),
                     company_id=self.company_id, company_name=self.company_name, company_root=str(self.company_dir),
                     staffing=self.staffing, ready=self.leaders_ready(), history=self.history,
                     project_id=self.project_id, project_root=str(self.project_dir) if self.project_dir else None,
                     requirement=self.requirement, director=lead, company_director=self.director,
                     harness=self.harness, dsh_available=self.dsh_configured, permission_mode=self.permission_mode,
                     codex_available=bool(self.codex_exe and (not self.execution_policy
                                          or company_codex_home(self._preflight_env))),
                     isolated=bool(self.execution_policy), harness_bindings=dict(self.bindings))
        (self.folder / "activity.json").write_text(json.dumps(state, ensure_ascii=False, indent=2), encoding="utf-8")
        return state

    def upload(self, prepared):
        if self.phase not in ("company", "meeting", "running"):
            raise ValueError("请先打开公司")
        item = self.api("/owner/v1/materials", prepared)
        self.materials.append(item)
        self.save_session_state()
        return item

    def material_path(self, key):
        if (not any(m["id"] == key for m in self.materials)
                and not any(m["id"] == key for m in (self.team() or {}).get("library", []))):
            raise ValueError("附件不属于本次项目")
        return f"/owner/v1/materials/{uuid.UUID(key)}"

    def download(self, key):
        req = Request(self.base + self.material_path(key),
                      headers={"Authorization": "Bearer " + self.token})
        with HTTP.open(req, timeout=30) as response:
            return response.read()

    def speak(self, body, *, consult=False, research=False):
        text = body["text"].strip()
        if research and (self.rounds or self.phase not in ("company", "meeting")):
            raise ValueError("会前调研只在首次讨论前发起")
        if not text or "\0" in text or self.phase not in ("company", "meeting"):
            raise ValueError("请先打开公司并填写议题或征询内容")
        if not self.leaders_ready():
            raise ValueError("请等待全部负责人完成培训并正式到岗")
        ids = body.get("materials", [])
        selected = materials.select_materials(ids, self.materials)
        target = body.get("speaker")
        members = body.get("recipients", [target] if target else [] if consult else self.leaders())
        if (not isinstance(members, list) or not members
                or not all(isinstance(emp, str) and emp in self.people for emp in members)
                or len(members) != len(set(members))):
            raise ValueError("请明确选择本次参与人员")
        lead = self.project_lead or body.get("project_lead") or self.director
        self.check_dsh_gateway(members if consult else members + [lead])
        if self.phase == "company":
            # Opening and consultation recipients never acquire membership.
            initial = body.get("team_members", [])
            self.begin_project(body.get("project_id"), body.get("project_lead"), initial)
        if research:
            self.api("/owner/v1/opening-research", dict(source=self.source, topic=text,
                     recipients=members, materials=ids, web=body.get("web") is True))
            return
        if consult:
            self.api("/owner/v1/consultations", dict(source=self.source, topic=text,
                     recipients=members, materials=ids, allow_sharing=body.get("allow_sharing") is True))
            return
        self._check_service()
        rows = self._dashboard_query(f"""SELECT coalesce(json_agg(j),'[]') FROM (
            SELECT r.id,r.purpose,r.meeting_id,{JOB_STATE} AS state,{JOB_PROGRESS} AS progress
            FROM selected_jobs r WHERE r.purpose='meeting') j""")
        jobs = {j["id"]: j for j in rows}
        if any(j["state"] == "ready" and j["purpose"] == "meeting" and not j.get("meeting_id") for j in jobs.values()):
            raise ValueError("请等待本轮发言结束")
        lead = self.project_lead or self.director
        speakers = [emp for emp in members if emp != lead] + [lead]
        turn = {"text": text, "jobs": {}, "materials": selected, "source": self.source}
        selected_topic = body.get("preparation")
        consultations = [] if selected_topic == "none" else [q for q in self._questions() if not q.get("research")]
        if selected_topic == "none":
            turn["preparation"] = {emp: [] for emp in speakers}
        elif selected_topic:
            # The selected ID identifies a topic, never a response to copy to others.
            topic = next((c["topic"] for c in consultations
                          if c["id"] == selected_topic and c.get("source", self.source) == self.source), None)
            if topic is None:
                raise ValueError("所选征询不属于当前项目，请重新选择")
            turn["preparation"] = {
                emp: [c["id"] for c in consultations
                      if c["actor"] == emp and c["topic"] == topic and c["response"]
                      and c.get("source", self.source) == self.source]
                for emp in speakers
            }
        previous = list(self.rounds)
        for emp in speakers:
            r = self.api("/owner/v1/meetings/turn", {
                "speaker": emp, "source": self.source, "topic": text,
                "discussion": self._opening_history(turn, emp, previous, jobs, consultations),
                "summarize": emp == lead,
                "prior_jobs": list(turn["jobs"].values()), "materials": ids,
            })
            if not turn["jobs"]:
                if not self.rounds:
                    self.requirement = text
                self.rounds.append(turn)
            turn["jobs"][emp] = r["job_id"]
            self.save_session_state()

    def _opening_history(self, turn, emp, previous, jobs, consultations):
        """Use the project-scoped snapshot for both initial turns and retries."""
        if turn.get("source", self.source) != self.source:
            raise ValueError("本轮会议不属于当前项目")
        history = []
        for earlier in previous:
            if earlier.get("source", self.source) != self.source or earlier["jobs"].get(emp) not in jobs:
                continue
            history.append("主持人：" + earlier["text"])
            for speaker, jid in earlier["jobs"].items():
                job = jobs.get(jid, {})
                if job.get("state") == "done" and job.get("purpose") == "meeting":
                    history.append(self.people.get(speaker, {}).get("name", "原参会人") + "：" + job["progress"])

        # Keep only IDs in the saved round. Re-read the speaker's own responses
        # from /consultations/{source} so a retry cannot pick up later replies.
        own = {item["id"]: item for item in consultations
               if item["actor"] == emp and item.get("source", self.source) == self.source}
        preparation = turn.setdefault("preparation", {})
        if emp not in preparation:
            matches = [item for item in own.values() if item["topic"] == turn["text"]]
            materials = {m["id"] for m in turn["materials"]}
            if not matches and materials:
                # A consultation and a discussion can have different titles.
                # Reused attachments alone cannot disambiguate several topics.
                same = [item for item in own.values() if set(item["materials"]) == materials]
                if len({item["topic"] for item in same}) == 1:
                    matches = same
            preparation[emp] = [item["id"] for item in matches if item["response"]]
        for key in preparation[emp]:
            item = own.get(key)
            if item and item["response"]:
                history.append("本人此前的回复：" + item["response"])
        return "\n".join(history)

    def _stage_query(self):
        pid = uuid.UUID(self.source)
        return f"""SELECT t.id,v.document->>'content' AS content
            FROM projects p JOIN tasks t ON t.project_id=p.id AND t.parent_id IS NULL
            JOIN requirement_versions v ON v.id=p.id AND v.version=(t.brief->'source'->>'version')::int
            WHERE p.id='{pid}' AND (t.state NOT IN ('completed','declined') OR t.id=p.selected_stage)
            ORDER BY (t.state='completed') LIMIT 1"""

    def sync_stage(self):
        current = self.query(f"SELECT (SELECT row_to_json(s) FROM ({self._stage_query()}) s)")
        if current:
            self.root, self.requirement = current["id"], current["content"]

    def release(self, b, revision=False):
        if revision:
            if self.phase != "running" or not self.project_lead or b.get("root") != self.root:
                raise ValueError("阶段已经改变，请刷新后重试。")
        elif self.phase != "meeting" or not self.rounds:
            raise ValueError("请先召开启动会")
        elif not self.leaders_ready() or not self._can_release():
            raise ValueError("请等待本轮受邀人员发言和项目负责人总结完成。发言失败时请重新发送。")
        self.check_dsh_gateway([self.project_lead or self.director])
        goal, requirements = b["goal"].strip(), b["requirement"].strip()
        outputs = [s.strip() for s in b["outputs"].replace("，", ",").split(",") if s.strip()]
        criteria = b.get("criteria", "")
        if not goal or not outputs or not requirements:
            raise ValueError("请补全任务、需求和交付项")
        if len(set(outputs)) != len(outputs):
            raise ValueError("交付项不可重复。")
        if len(outputs) > 256 or len(goal) + len(criteria) + sum(map(len, outputs)) > 18432:
            raise ValueError("交付项最多 256 项，连同任务名称和验收约定合计最多 18432 字。可按目录交接。")
        fragments = [{"key": f"part{i}", "text": s.strip()} for i, s in enumerate(requirements.splitlines()) if s.strip()]
        library = (self.team() or {}).get("library", [])
        bound = materials.select_materials(b.get("materials", []), library)
        lead = self.project_lead or self.director
        if any(m["restricted"] and lead != m["publisher"] and lead not in m["readers"] for m in bound):
            raise ValueError("项目负责人无权查阅选中的资料")
        specs = [{"kind": "project_material", "id": m["id"], "sha256": m["sha256"],
                  "label": m["title"][:180] + " v" + str(m["revision"])} for m in bound]
        if revision:
            result = self.api(self.team_path() + "/iterations", dict(action="revision", root=self.root,
                expected=b["expected"], objective=goal, criteria=criteria, reason=b["reason"],
                requirement=dict(content=requirements, fragments=fragments),
                brief=dict(outputs=outputs, spec_refs=specs, refs=[f["key"] for f in fragments])))
            self.root, self.requirement = result["id"], requirements
            self.save_session_state()
            return
        source = {"id": self.source, "version": 1}
        self.api(f"/owner/v1/requirements/{source['id']}/versions/1",
                 {"content": requirements, "fragments": fragments}, "PUT")
        self.root = self.api("/owner/v1/tasks", {"candidate": lead, "autonomous": True,
            "objective": goal, "criteria": criteria, "brief": {"source": source, "outputs": outputs, "spec_refs": specs,
            "refs": [f["key"] for f in fragments]}})["id"]
        self.requirement = requirements
        self.phase = "running"
        self.save_session_state()

    def operations(self):
        if self.project_lead and self.project_id:
            return self.api(self.team_path() + "/operations", method="GET")
        return None

    def monitoring(self):
        # Polling the monitor must not build a full transcript or alter the company.
        if self.phase == "idle":
            return {"project": None, "phase": self.phase, "pending": []}
        ops = self.operations() or {}
        pending = self.command("/assistance", {})["pending"]
        if ops:
            project_jobs = {j["id"] for j in ops["jobs"]}
            pending = [v for v in pending if v["id"] in project_jobs]
        hiring = self.query(self.scoped("""SELECT coalesce(json_agg(json_build_object(
            'id',id,'title',role_title,'task',related_task_id,'origin',origin,'department',requesting_department_id,
            'reason',reason,'responsibilities',responsibilities,'skills',skills_required) ORDER BY id),'[]')
            FROM hiring_requests WHERE status='pending' AND
            (related_task_id IS NULL OR related_task_id IN (SELECT * FROM selected))"""))
        active = self.query(self.scoped("""SELECT coalesce(json_agg(x ORDER BY x.id),'[]') FROM
            (SELECT a.id,a.job_id,r.employment_id,r.task_id,r.task_version,a.step,a.scope,a.started_at,
             (SELECT coalesce(json_agg(json_build_object('tool',c.tool,'started_at',c.started_at)
                  ORDER BY c.started_at,c.id),'[]') FROM work_tool_calls c
              WHERE c.attempt_id=a.id AND c.finished_at IS NULL) AS tools
             FROM selected_jobs r JOIN work_attempts a ON a.job_id=r.id
             JOIN scoped_runtime_jobs s ON s.id=r.id
             WHERE a.finished_at IS NULL AND r.state='ready' AND a.step=r.steps+1) x"""))
        for a in active:
            a["name"] = self.people.get(a["employment_id"], {}).get("name", "")
        records = self.onboarding.records.copy()
        approvals = [r for r in hiring if r["id"] not in records]
        failed_training = [v["id"] for v in records.values() if v.get("state") == "failed"]
        alerts = []
        for j in ops.get("jobs", []):
            kind = ("recovery" if j.get("recovery") else "failed" if j["state"] == "failed" and not j.get("retry_at") else "stalled" if j["stalled"]
                    else "waiting" if j["state"] == "waiting" and not j["assistance"] else None)
            if kind:
                alerts.append(dict(kind=kind, id=j["id"], task=j["task_id"], step=j["steps"], recovery=j.get("recovery"),
                                   purpose=j["purpose"], failures=j["failures"],
                                   name=self.people.get(j["employment_id"], {}).get("name", "")))
        waits = ops.get("waits", [])
        for w in waits:
            for key in ("employee", "awaiting"):
                w[key + "_name"] = self.people.get(w[key], {}).get("name") if w[key] else None
        return dict(project=self.project_id, phase=self.phase, pending=pending, approval=approvals,
                    training_failed=failed_training, alerts=alerts, waits=waits, active_steps=active,
                    training_paused=[v["id"] for v in records.values() if v.get("state") == "paused"],
                    repeats=ops.get("repeats", []), stalled_tasks=ops.get("stalled_tasks", []),
                    no_progress=ops.get("no_progress", False),
                    paused=ops.get("paused", False),
                    budget_reached=bool(ops.get("token_limit") and ops["tokens"] >= ops["token_limit"]))

    def set_harness(self, key, choice, *, remove=None):
        if self.harness not in ("dsh", "codex") or choice not in ("", "dsh", "codex"):
            raise ValueError("请选择 DSH、Codex 或跟随公司")
        if choice == "dsh" and not self.dsh_configured:
            raise ValueError("请检查本地 DSH 安装与网关配置")
        if choice == "codex" and not self.codex_exe:
            raise ValueError("未找到 Codex CLI，请安装或配置 RUNTIME_CODEX_EXE")
        backend = choice or self.harness
        if self.execution_policy or (os.name == "nt" and self.project_id and backend == "codex"):
            self._preflight(self.server_exe, self._preflight_env, backend)
        updated = dict(self.bindings)
        if remove:
            updated.pop(remove, None)
        if choice:
            updated[key] = choice
        else:
            updated.pop(key, None)
        save_json(self.company_dir / "state" / "employee_harnesses.json", updated)
        self.bindings = updated

    def command(self, path, body):
        if path == "/employee-harness":
            if self.phase == "idle":
                raise ValueError("请先打开公司")
            if "candidate" in body:
                key = str(uuid.UUID(body["candidate"]))
                record = self.onboarding.records.get(key)
                if record and record["state"] not in ("failed", "paused"):
                    raise ValueError("培训期间不能调整，请先暂停培训")
                if not self._pending_request(key, include_staffing=True):
                    raise ValueError("请选择待招聘岗位")
                key = "hire:" + key
            else:
                key = str(uuid.UUID(body["employee"]))
                self.refresh_people_from_db()
                if key not in self.people:
                    raise ValueError("请选择在职员工")
            self.set_harness(key, body["harness"])
            return self.snapshot()

        if path == "/monitor":
            return self.monitoring()
        if path == "/operations":
            if body.get("project") != self.source:
                raise ValueError("项目已切换，请刷新")
            operations = self.api(self.team_path() + "/operations", {k: v for k, v in body.items() if k != "project"})
            return self.snapshot(operations=operations)
        if path == "/verification":
            if self.phase != "running":
                raise ValueError("没有当前项目交付")
            return self.api(self.team_path() + "/iterations", dict(action="verify",
                            task_id=body["task"], version=int(body["version"]), report=body["report"]))
        if path == "/delivery":
            delivery = deliveries.selection(self, body)
            previous = deliveries.selection(self, body["compare"]) if body.get("compare") else None
            return delivery.index(previous)

        if path == "/material-preview":
            return self.api(self.material_path(body["id"]) + "/preview", method="GET")
        if path == "/assistance":
            if body:
                if self.phase not in ("running", "meeting") or set(body) != {"id", "step", "completed"}:
                    raise ValueError("无效的协助答复")
                job = uuid.UUID(body["id"])
                return self.api(f"/owner/v1/jobs/{job}/assistance",
                                {"step": body["step"], "completed": body["completed"]})
            pending = self.api("/owner/v1/assistance", method="GET") if self.phase in ("running", "meeting") else []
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
            return self.query(self.scoped(f"SELECT outputs FROM scoped_submissions WHERE task_id='{task}' AND version={version}"))
        if path in ("/company", "/open-company"):
            if self.phase != "idle":
                raise ValueError("请先关闭当前公司")
            try:
                if path == "/company":
                    self.create_company(body)
                else:
                    self.open_company(body["company_id"], body.get("harness"))
            except Exception:
                self.close()
                raise
        elif path == "/recruit":
            self.recruit()
        elif path == "/new-project":
            self.begin_project(body.get("project_id"), body.get("project_lead"), body.get("team_members"))
        elif path == "/project-member":
            if body.get("action") not in ("invite", "assign", "remove", "access"):
                raise ValueError("无效的项目成员操作")
            if body["action"] in ("invite", "assign"):
                supervisor = body.get("reports_to") or self.project_lead
                person = self.people.get(body.get("employee"))
                if not person or person["dept"] != self.people.get(supervisor, {}).get("dept"):
                    raise ValueError("只能在同部门内组队。跨部门请发起协助、会议或征询。")
            try:
                self.api(self.team_path(), body)
            except ValueError as exc:
                if "(409)" in str(exc):
                    raise ValueError("成员或资料权限已变化，或仍有关联任务、下属或会议。请刷新并确认交接情况。") from None
                raise
        elif path == "/publish-material":
            self.api(self.team_path() + "/library", body)
        elif path == "/archive":
            self.archive()
        elif path == "/research-control":
            if not self.project_id or body.get("action") not in ("pause", "resume"):
                raise ValueError("请检查当前项目和调研状态")
            self.api("/owner/v1/opening-research/control", dict(
                source=self.source, id=body["id"], step=body["step"], action=body["action"]))
        elif path in ("/speak", "/consult", "/research"):
            self.speak(body, consult=path == "/consult", research=path == "/research")
        elif path == "/open":
            if self.phase != "idle":
                raise ValueError("请先关闭当前公司")
            try:
                self.reopen(body.get("project_id"), body.get("harness"))
            except Exception:
                self.close()
                raise
        elif path == "/clean-cache":
            if self.phase != "idle":
                raise ValueError("运行中不能清理缓存")
            return self.clean_cache(body.get("project_id"))
        elif path in ("/release", "/revision"):
            self.release(body, revision=path == "/revision")
        elif path == "/iteration":
            if self.phase != "running" or body.get("action") not in (
                    "restore", "report", "resolve", "dependency", "replace_input", "decide_access"):
                raise ValueError("无效的阶段操作")
            self.api(self.team_path() + "/iterations", body)
            if body["action"] == "restore":
                self.sync_stage()
                self.save_session_state()
        elif path == "/hire" and body.get("action") == "pause":
            self.onboarding.pause(body["id"])
        elif path == "/hire" and any(s["id"] == body["id"] for s in self.staffing):
            if body.get("action") != "fulfill":
                raise ValueError("无效操作")
            self.recruit(body["id"], extra=body.get("extra", 0), revisit=body.get("revisit", False))
        elif path == "/hire":
            req = self._pending_request(body["id"])
            if not req:
                raise ValueError("申请已处理")
            action = body["action"]
            if action == "fulfill":
                self.onboarding.enroll(req, extra=body.get("extra", 0), revisit=body.get("revisit", False))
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
            if self.phase in ("company", "running", "meeting") and self.started and self.proc.poll() is None:
                try:
                    self.snapshot()
                    if self.project_dir:
                        self.save_deliveries()
                    self.save_session_state()
                except Exception:
                    pass
            self._stop_service()
        if self.started and pgdata and pgdata.is_dir():
            try:
                self.pg("pg_ctl", "-D", str(pgdata), "-w", "-m", "fast", "stop")
            except Exception:
                pass
        # Preserve durable repo, worktrees, artifacts, releases, state/pgdata and logs.
        # Only prune rebuildable cache directories (cache/tmp, cache/dsh_home, cache/bin).
        if pid and self.started:
            try:
                self.clean_cache(pid)
            except Exception:
                pass
        if self.server_exe and self.company_id and os.name == "nt":
            # Windows may briefly hold the executable after the last child exits.
            for attempt in range(12):
                try:
                    Path(self.server_exe).unlink(missing_ok=True)
                    break
                except OSError as exc:
                    if getattr(exc, "winerror", None) not in (5, 32) or attempt == 11:
                        break
                    time.sleep(.1)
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
        self.send_header("Content-Security-Policy", "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' blob:; media-src blob:; object-src 'none'; frame-ancestors 'none'; base-uri 'none'")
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
            length = int(self.headers["Content-Length"])
            if length < 0 or length > (materials.MAX_ORIGINAL if self.path == "/material" else 2 * 1024 * 1024):
                return self.reply(413, {"error": "文件或请求过大，单个附件最大 64 MiB"})
            if self.path == "/material":
                with LOCK:
                    if lab.phase not in ("company", "meeting", "running"):
                        raise ValueError("请先打开公司")
                    scope = (lab.company_dir, lab.source)
                    root = lab.projects_root()
                raw = self.rfile.read(length)
                if len(raw) != length:
                    raise ValueError("文件上传不完整")
                prepared = materials.prepare(unquote(self.headers["X-Material-Name"]), raw, root,
                                             unquote(self.headers.get("X-Sample-Times", "")))
                with LOCK:
                    if scope != (lab.company_dir, lab.source):
                        raise ValueError("公司或项目已切换，请重新上传")
                    data = lab.upload(prepared)
            elif self.path in ("/delivery-file", "/delivery-zip", "/checkout"):
                body = json.loads(self.rfile.read(length))
                with LOCK:
                    delivery = deliveries.selection(lab, body)
                # A large copy must not hold up assistance, scheduling or other readers.
                if self.path == "/checkout":
                    return self.reply(200, delivery.checkout())
                single = self.path == "/delivery-file"
                if single and not isinstance(body.get("path"), str):
                    raise ValueError("请选择交付文件")
                with delivery.download(body["path"] if single else None) as stream:
                    size = stream.seek(0, 2)
                    stream.seek(0)
                    self.send_response(200)
                    self.send_header("Content-Type", "application/octet-stream" if single else "application/zip")
                    self.send_header("Content-Disposition", "attachment")
                    self.send_header("X-Content-Type-Options", "nosniff")
                    self.send_header("Cache-Control", "no-store")
                    self.send_header("Content-Length", str(size))
                    self.end_headers()
                    try:
                        shutil.copyfileobj(stream, self.wfile, length=1024 * 1024)
                    except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                        pass
                return
            elif self.path == "/material-file":
                key = json.loads(self.rfile.read(length))["id"]
                with LOCK:
                    raw = lab.download(key)
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Disposition", "attachment")
                self.send_header("X-Content-Type-Options", "nosniff")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)
                return
            else:
                body = json.loads(self.rfile.read(length))
                with LOCK:
                    data = lab.command(self.path, body)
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
