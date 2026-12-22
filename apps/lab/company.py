"""Company storage and project selection for the single-company lab process."""
import json
import os
import re
import secrets
import uuid
from datetime import datetime
from pathlib import Path


def identifier(value, prefix=None):
    value = (value or "").strip()
    if not value and prefix:
        value = prefix + "_" + datetime.now().strftime("%Y%m%d_%H%M%S_%f")
    if not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", value) or re.fullmatch(
            r"CON|AUX|NUL|PRN|COM[1-9]|LPT[1-9]", value, re.I):
        raise ValueError("ID 需为 1 到 64 位字母、数字、下划线或连字符")
    return value


def save_json(path, data):
    tmp = path.with_suffix("." + secrets.token_hex(6) + ".tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(path)


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def leadership_plan(body):
    departments = body.get("departments", [])
    if isinstance(departments, str):
        departments = [s.strip() for s in re.split("[,，\n]", departments) if s.strip()]
    if not isinstance(departments, list) or not departments:
        raise ValueError("请填写要组建的部门")
    seats, seen = [], set()
    for index, item in enumerate([body.get("director") or {}, *departments]):
        if isinstance(item, str):
            item = {"department": item}
        dept = "总办" if not index else item["department"].strip()
        if not dept or dept in seen:
            raise ValueError("请填写不重复的部门名称")
        seen.add(dept)
        title = (item.get("title") or (dept + "负责人" if index else "公司总负责人")).strip()
        name = (item.get("name") or title).strip()
        skills = (item.get("skills") or title).strip()
        if not title or not name or not skills:
            raise ValueError("请填写负责人岗位、姓名和职责")
        seats.append(dict(id=str(uuid.uuid4()), department=dept, title=title,
                          name=name, skills=skills, leader=True, ordinal=index))
    return seats


class CompanyLifecycle:
    def list_companies(self):
        root = self.projects_root() / ".companies"
        items = []
        for path in root.glob("*/state/company.json"):
            try:
                meta = read_json(path)
                if meta["company_id"] == path.parents[1].name:
                    item = {k: meta.get(k) for k in ("company_id", "company_name", "phase",
                                                    "project_id", "updated_at", "harness")}
                    item["isolated"] = path.with_name("execution_isolation.json").is_file()
                    items.append(item)
            except (OSError, ValueError, KeyError):
                continue
        return sorted(items, key=lambda i: i["updated_at"], reverse=True)

    def _configure(self, harness):
        chosen = (harness or self.harness).strip()
        if chosen not in ("dsh", "codex", "files", "off"):
            raise ValueError("不支持的执行环境")
        if os.name == "nt":
            import ctypes
            if ctypes.windll.shell32.IsUserAnAdmin():
                raise RuntimeError("请用普通用户启动测试台")
        if chosen == "codex" and not self.codex_exe:
            raise ValueError("未找到 Codex CLI，请安装或配置 RUNTIME_CODEX_EXE")
        self.harness = chosen

    def _select_company(self, key):
        if self.phase != "idle":
            raise ValueError("请先关闭当前公司")
        self.company_id = key
        self.company_dir = self.projects_root() / ".companies" / key
        self.active_projects_root = self.company_dir / "projects"

    def create_company(self, body):
        self._configure(body.get("harness"))
        self._select_company(identifier(body.get("company_id"), "company"))
        self.company_name = (body.get("company_name") or self.company_id).strip()
        if not self.company_name:
            raise ValueError("请填写公司名称")
        self.staffing = leadership_plan(body)
        try:
            self.company_dir.mkdir(parents=True, exist_ok=False)
        except FileExistsError:
            raise ValueError("公司 ID 已存在，请打开原公司或更换 ID") from None
        for path in ("state", "projects", "logs", "cache/tmp", "worktrees", "artifacts"):
            (self.company_dir / path).mkdir(parents=True, exist_ok=True)
        self._database(True)
        self._serve(True)
        self.phase = "company"
        self.save_session_state()
        self._prepare_seats()

    def _prepare_seats(self):
        # Stable request IDs allow interrupted creation to finish on reopen.
        company = self.api("/v1/company", {"name": self.company_name, "root_name": "总办"},
                           key="company-" + self.staffing[0]["id"])
        root = company["root_department"]
        for seat in self.staffing:
            dept = root if not seat["ordinal"] else self.api(
                "/v1/departments", {"name": seat["department"], "parent_id": root["id"]},
                key="dept-" + seat["id"])
            pos = self.api("/v1/positions", {"title": seat["title"], "responsibilities": [seat["skills"]]},
                           key="pos-" + seat["id"])
            seat.update(dept=dept["id"], dept_version=dept["version"], position=pos["id"])
        self.api("/owner/v1/leadership", {"seats": [
            {key: seat[key] for key in ("id", "dept", "position", "name")} for seat in self.staffing
        ]})
        self.save_session_state()

    def save_session_state(self):
        if not self.company_dir or self.phase == "idle":
            return
        now = datetime.now().isoformat(timespec="seconds")
        if self.project_dir:
            save_json(self.project_dir / "state" / "lab_session.json",
                      dict(project_id=self.project_id, phase=self.phase, harness=self.harness,
                           director=self.director, project_lead=self.project_lead, source=self.source, root=self.root,
                           requirement=self.requirement, rounds=self.rounds,
                           materials=self.materials, updated_at=now))
        if self.company_id:
            save_json(self.company_dir / "state" / "company.json",
                      dict(company_id=self.company_id, company_name=self.company_name,
                           phase=self.phase, project_id=self.project_id, staffing=self.staffing,
                           history=self.history, harness=self.harness,
                           drafts=[] if self.project_id else self.materials, updated_at=now))

    def open_company(self, key, harness=None):
        self._select_company(identifier(key))
        saved = read_json(self.company_dir / "state" / "company.json")
        if self.company_id != saved["company_id"]:
            raise ValueError("公司存档不匹配")
        self.company_name, self.staffing = saved["company_name"], saved["staffing"]
        self.history = saved["history"]
        self.materials = saved.get("drafts", [])
        self._configure(harness or saved.get("harness"))
        if saved["project_id"]:
            self._read_project(self.active_projects_root / identifier(saved["project_id"]))
        else:
            self.phase = "company"
        self._database(False)
        self._serve()
        if not self.staffing[-1].get("position"):
            self._prepare_seats()
        self.onboarding.restore()
        self.sync_leaders()
        self.save_session_state()

    def _read_project(self, project):
        saved = read_json(project / "state" / "lab_session.json")
        if saved["project_id"] != project.name:
            raise ValueError("项目存档不匹配")
        self.project_dir, self.project_id = project, project.name
        self.director = saved["director"]
        self.project_lead = saved.get("project_lead")
        self.source, self.root = saved["source"], saved.get("root")
        self.materials = saved.get("materials", [])
        self.requirement, self.rounds = saved.get("requirement"), saved.get("rounds", [])
        self.phase = saved["phase"]

    def reopen(self, project_id, harness=None):
        """Old labs keep their original PostgreSQL cluster and project paths."""
        if self.phase != "idle":
            raise ValueError("请先关闭当前公司")
        self.active_projects_root = self.projects_root()
        project = self.active_projects_root / identifier(project_id)
        self._read_project(project)
        self._configure(harness or read_json(project / "state" / "lab_session.json").get("harness"))
        self.company_dir = project
        self._database(False)
        self._serve()
        self.onboarding.restore()
        self.refresh_people_from_db()

    def _switch_workspace(self, pid, directory):
        # DSH binds its repository, artifact store and worktrees at process start.
        # Recruitment belongs to the company, even while the project worker rebinds.
        old = self.project_id, self.project_dir
        self._stop_service(keep_training=True)
        self.project_id, self.project_dir = pid, directory
        try:
            self._serve()
        except Exception:
            self._stop_service(keep_training=True)
            self.project_id, self.project_dir = old
            self._serve()
            raise

    def team_path(self):
        if not self.project_lead or not self.project_id:
            raise ValueError("请先建立项目团队")
        return f"/owner/v1/projects/{uuid.UUID(self.source)}"

    def team(self):
        if not self.project_lead:
            return None
        team = self.api(self.team_path(), method="GET")
        root = self.project_dir / "repo"
        if root.is_symlink() or root.resolve().parent != self.project_dir.resolve():
            raise ValueError("项目共享目录不能重定向到其他位置")
        for folder in team["workspaces"]:
            directory = root
            for key in ("department_dir", "group_dir"):
                segment = folder.get(key)
                if segment is None:
                    continue
                child = directory / segment
                if (Path(segment).name != segment or segment in ("", ".", "..") or
                        child.is_symlink() or child.resolve().parent != directory.resolve()):
                    raise ValueError("共享工作区目录无效")
                child.mkdir(exist_ok=True)
                directory = child
            folder["path"] = str(directory)
        return team

    def begin_project(self, project_id, lead=None, members=None):
        if self.phase != "company" or not self.leaders_ready():
            raise ValueError("公司负责人尚未全部到岗或已有当前项目")
        lead = lead or self.director
        if members is None:
            members = []
        if (lead not in self.people or not isinstance(members, list)
                or not all(isinstance(emp, str) and emp in self.people for emp in members)
                or len(set(members)) != len(members)):
            raise ValueError("请选择当前在职员工组建项目团队")
        if any(self.people[emp]["dept"] != self.people[lead]["dept"] for emp in members):
            raise ValueError("初始成员必须与项目负责人同部门。跨部门协作可以征询、开会或请求协助。")
        pid = identifier(project_id, "proj")
        if (self.active_projects_root / pid).exists():
            raise ValueError("项目 ID 已使用，请更换 ID")
        directory, _ = self._init_project_layout(pid)
        self.source, self.rounds, self.root = str(uuid.uuid4()), [], None
        self._switch_workspace(pid, directory)
        try:
            self.api("/owner/v1/projects", dict(id=self.source, name=pid, lead=lead,
                                               members=[emp for emp in members if emp != lead]))
        except Exception:
            self._switch_workspace(None, None)
            raise
        self.project_lead = lead
        self.phase = "meeting"
        self.save_session_state()
        self.team()

    def save_deliveries(self):
        outputs = self.query(self.scoped(
            "SELECT coalesce(jsonb_agg(to_jsonb(s)||jsonb_build_object('checks',"
            "submission_checks(s.task_id,s.version))),'[]') FROM scoped_submissions s"))
        save_json(self.folder / "deliveries.json", outputs)

    def archive(self):
        if not self.company_id or not self.project_id or self.phase not in ("running", "meeting"):
            raise ValueError("当前没有可归档的项目")
        state = self.snapshot()
        if self.phase == "running":
            if not any(t["id"] == self.root and t["state"] == "completed" for t in state["tasks"]):
                raise ValueError("项目尚未通过最终验收")
        elif any(j["current"] and j["state"] == "ready" and j["purpose"] == "meeting" for j in state["jobs"]):
            raise ValueError("请先等当前发言结束")
        self.save_deliveries()
        self.save_session_state()
        entry = dict(id=self.project_id, root=self.root, source=self.source,
                     status="completed" if self.root else "withdrawn",
                     path=str(self.project_dir), updated_at=datetime.now().isoformat(timespec="seconds"))
        self.api(f"/owner/v1/consultations/{self.source}", method="DELETE")
        if self.project_lead and not self.team()["archived"]:
            self.api(self.team_path(), {"action": "archive"})
        self._switch_workspace(None, None)
        self.history.append(entry)
        self.project_id = self.project_dir = self.requirement = self.root = None
        self.materials, self.project_lead = [], None
        self.phase, self.rounds, self.source = "company", [], str(uuid.uuid4())
        self.save_session_state()

    def scoped(self, sql, *, stage_query=None):
        root = f"'{uuid.UUID(self.root)}'::uuid" if self.root else "NULL::uuid"
        source = uuid.UUID(self.source)
        # Read the selected stage and its tasks from the same database snapshot.
        stage = ""
        if stage_query:
            stage = f"current_stage AS ({stage_query}),"
            root = f"coalesce((SELECT id FROM current_stage), {root})"
        return f"""
        WITH {stage} selected AS (SELECT task_id FROM project_tasks WHERE root_id={root}),
        scoped_submissions AS (SELECT s.* FROM task_submissions s JOIN tasks t ON t.id=s.task_id
            WHERE t.project_id='{source}' OR (t.project_id IS NULL AND t.id IN (SELECT * FROM selected))),
        other_consultations AS (SELECT job_id FROM employee_plans
            WHERE consultation<>'{source}' AND job_id IS NOT NULL),
        discussions AS (SELECT * FROM project_dialogues WHERE scope_task IN (SELECT * FROM selected)
                         OR (scope_task IS NULL AND origin NOT IN (SELECT * FROM other_consultations))),
        selected_jobs AS (SELECT r.* FROM runtime_jobs r WHERE task_id IN (SELECT * FROM selected)
            OR (task_id IS NULL AND purpose='agenda' AND r.id NOT IN (SELECT * FROM other_consultations))
            OR meeting_id IN (SELECT id FROM discussions)
            OR (purpose='meeting' AND CASE WHEN prompt IS JSON OBJECT THEN prompt::jsonb->>'opening' END='{source}'))
        """ + sql

    def sync_leaders(self):
        self.refresh_people_from_db()
        slots = self.query("SELECT coalesce(json_object_agg(id,employment_id),'{}') FROM founding_roster WHERE ready")
        for seat in self.staffing:
            seat["employment"] = slots.get(seat["id"])
        self.director = self.staffing[0]["employment"]

    def leaders(self):
        if not self.company_id:
            return [emp for emp, person in self.people.items() if person["head"]]
        return [s["employment"] for s in self.staffing if s.get("employment")]

    def leaders_ready(self):
        if not self.company_id:
            return bool(self.director)
        return bool(self.staffing) and all(s.get("employment") in self.people for s in self.staffing)

    def recruit(self, retry=None, *, extra=0, revisit=False):
        if self.phase != "company":
            raise ValueError("请在公司筹建阶段招聘负责人")
        self.sync_leaders()
        if self.leaders_ready():
            raise ValueError("负责人已经全部到岗")
        if self.harness != "codex" and not self.onboarding.env.get("RUNTIME_MODEL_URL"):
            raise ValueError("公司已保存。请配置模型网关凭据并重新打开公司后再培训。")
        vacancies = self.staffing[1:] if self.director else self.staffing[:1]
        self.check_dsh_gateway("hire:" + s["id"] for s in vacancies
                               if not s.get("employment") and (not retry or s["id"] == retry))
        queued = False
        for seat in vacancies:
            if seat.get("employment") or (retry and seat["id"] != retry):
                continue
            old = self.onboarding.records.get(seat["id"])
            if old and old["state"] != "failed" and not (retry and old["state"] == "paused"):
                continue
            self.onboarding.enroll(dict(seat, actor=self.director, version=1), extra=extra, revisit=revisit)
            queued = True
        if not queued:
            raise ValueError("没有可以启动的招聘任务")

    def leader_joined(self, req):
        self.sync_leaders()
        self.save_session_state()
        if req["ordinal"] == 0 and not self.leaders_ready():
            self.recruit()
