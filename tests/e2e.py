"""Run a real local server and disposable PostgreSQL 16+ cluster. No external DB."""
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request
import uuid


ROOT = Path(__file__).resolve().parents[1]
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def build_server():
    output = subprocess.check_output(
        ["cargo", "build", "--locked", "-p", "ai-company-server", "--message-format=json"],
        cwd=ROOT,
    )
    for line in output.splitlines():
        item = json.loads(line)
        if item.get("executable") and item["target"]["name"] == "ai-company-server":
            return item["executable"]
    raise RuntimeError("server executable missing")


class OrganizationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.exe = build_server()
        tmp = tempfile.TemporaryDirectory(prefix="ai-company-tests-")
        cls.addClassCleanup(tmp.cleanup)
        cls.data = Path(tmp.name) / "data"
        cls.log = Path(tmp.name) / "postgres.log"
        cls.port = str(free_port())
        password = secrets.token_hex(24)
        pwfile = Path(tmp.name) / "pw"
        pwfile.write_text(password, encoding="ascii")
        cls.pg_env = dict(os.environ, PGPASSWORD=password, PGUSER="postgres",
                          PGHOST="127.0.0.1", PGPORT=cls.port, PGDATABASE="postgres")
        cls.pg("initdb", "-D", cls.data, "-U", "postgres", "-A", "scram-sha-256",
               "--pwfile=" + str(pwfile), "--locale=C", "-E", "UTF8")
        cls.control("start")
        cls.addClassCleanup(cls.control, "stop")
        cls.password = secrets.token_hex(24)
        cls.pg("psql", "-X", "-w", "-v", "ON_ERROR_STOP=1",
               sql=f"CREATE ROLE tester LOGIN PASSWORD '{cls.password}';")

    @classmethod
    def pg(cls, *args, sql=None):
        subprocess.run(args, env=cls.pg_env, check=True, input=sql, text=True,
                       stdout=subprocess.DEVNULL)

    @classmethod
    def control(cls, action):
        cls.pg("pg_ctl", "-D", cls.data, "-w", "-m", "fast", "-l", cls.log,
               "-o", f"-h 127.0.0.1 -p {cls.port}", action)

    def setUp(self):
        db = self._testMethodName
        self.db = db
        self.pg("createdb", "-w", "-O", "tester", db)
        port = str(free_port())
        self.base = f"http://127.0.0.1:{port}"
        self.env = dict(os.environ, HOST="127.0.0.1", PORT=port, RUN_MIGRATIONS="true",
                        MIGRATIONS_DIR=str(ROOT / "migrations"), RUST_LOG="warn", RUNTIME_EMBEDDING_URL="off",
                        DATABASE_URL=f"postgres://tester:{self.password}@127.0.0.1:{self.port}/{db}")
        self.process = None
        self.addCleanup(self.stop)

    def cli(self, *args):
        return subprocess.check_output([self.exe, *args], cwd=ROOT, env=self.env).decode().strip()

    def start(self, *, stderr=None):
        self.process = subprocess.Popen([self.exe], cwd=ROOT, env=self.env, stderr=stderr)
        for _ in range(100):
            self.assertIsNone(self.process.poll())
            try:
                with HTTP.open(self.base + "/health", timeout=2) as res:
                    self.assertEqual(json.load(res)["database"], "up")
                    return
            except urllib.error.URLError:
                time.sleep(0.1)
        self.fail("server did not become ready")

    def stop(self):
        if self.process is not None:
            self.process.terminate()
            self.process.wait(timeout=10)
            self.process = None

    def api(self, path, body=None, *, method=None, version=None, key=None, expected=200):
        headers = {"Authorization": "Bearer " + self.token, "Content-Type": "application/json"}
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Idempotency-Key"] = key or str(uuid.uuid4())
        if version is not None:
            headers["If-Match"] = f'"{version}"'
        req = urllib.request.Request(self.base + "/v1/" + path, data, headers, method=method)
        try:
            res = HTTP.open(req, timeout=10)
        except urllib.error.HTTPError as error:
            res = error
        with res:
            value = json.load(res)
            self.assertEqual(res.status, expected, (path, value))
            return value

    def initialize(self):
        self.token = self.cli("init-owner", "owner")
        self.start()
        company = self.api("company", {"name": "星屿游戏工作室", "root_name": "管理层"})
        return company["root_department"]["id"]

    def hire(self, name, dept, title, manager=None):
        role = self.api("positions", {"title": title, "responsibilities": [title]})
        job = {"department_id": dept, "position_id": role["id"], "manager_employment_id": manager}
        return self.api("agents", {"name": name, "assignment": job})

    def test_seed_guard(self):
        result = subprocess.run([self.exe, "seed-demo"], cwd=ROOT, env=self.env, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"_demo", result.stderr)
        self.assertEqual(result.stdout, b"")

    def test_seed_rollback_demo(self):
        self.start()
        self.stop()
        self.pg("psql", "-X", "-w", "-v", "ON_ERROR_STOP=1", "-d", self.db,
                sql="ALTER TABLE approval_policies ADD CONSTRAINT stop_seed CHECK (false)")
        result = subprocess.run([self.exe, "seed-demo"], cwd=ROOT, env=self.env, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")
        self.pg("psql", "-X", "-w", "-v", "ON_ERROR_STOP=1", "-d", self.db,
                sql="ALTER TABLE approval_policies DROP CONSTRAINT stop_seed")
        self.demo()
        self.assertEqual(self.api("company/overview")["employee_count"], 11)

    def test_company(self):
        root = self.initialize()
        boss = self.hire("林远", root, "CEO")["current"]["id"]
        for dept, lead, roles in [
            ("研发部", "沈川", ["地图开发工程师", "战斗开发工程师"]),
            ("策划部", "许衡", ["数值策划"]),
            ("美术部", "苏宁", ["动画设计师"]),
            ("质量部", "顾遥", ["测试工程师"]),
        ]:
            child = self.api("departments", {"name": dept, "parent_id": root})["id"]
            head = self.hire(lead, child, dept + "负责人", boss)["current"]["id"]
            self.api(f"departments/{child}/leader", {"leader_employment_id": head},
                     method="PUT", version=1)
            for role in roles:
                self.hire(role + "员工", child, role, head)
        chart = self.api("org-chart")
        self.assertEqual(chart["root_leader_id"], boss)
        self.assertEqual(len(chart["agents"]), 10)
        self.assertEqual(len(chart["direct_reports"][boss]), 4)
        children = chart["department_tree"]["children"]
        self.assertEqual(sorted(n["active_count"] for n in children), [2, 2, 2, 3])
        for node in children:
            self.assertIn(node["department"]["leader_employment_id"], node["member_employment_ids"])
        self.assertEqual(self.api("company/overview")["employee_count"], 10)

    def test_lifecycle(self):
        root = self.initialize()
        boss = self.hire("林远", root, "CEO")["current"]["id"]
        person = self.hire("小陈", root, "工程师", boss)
        agent, original = person["agent"]["id"], person["current"]["id"]
        path = "employments/" + original
        profile = self.api("agents/" + agent, {"name": "陈晨", "personality": "严谨"},
                           method="PATCH", version=1)
        self.assertEqual(profile["id"], agent)
        team = self.api("departments", {"name": "研发", "parent_id": root})["id"]
        moved = self.api(path, {"department_id": team}, method="PATCH", version=1)
        role = self.api("positions", {"title": "技术经理"})["id"]
        promoted = self.api(path, {"position_id": role}, method="PATCH", version=2)
        self.assertEqual(moved["id"], original)
        self.assertEqual(promoted["id"], original)
        self.assertEqual(promoted["department_id"], team)
        self.api(path + "/suspend", {}, version=3)
        summary = self.api("company/overview")
        self.assertEqual((summary["employee_count"], summary["active_employees"],
                          summary["suspended_employees"]), (2, 1, 1))
        self.assertEqual(self.api("org-chart")["department_tree"]["children"][0]["active_count"], 0)
        self.api(path + "/resume", {}, version=4)
        self.api(path + "/end", {}, version=5)
        self.assertIsNone(self.api("agents/" + agent)["current"])
        self.assertNotIn(agent, [a["id"] for a in self.api("org-chart")["agents"]])
        again = self.api("employments", {"agent_id": agent, "assignment": {
            "department_id": team, "position_id": role, "manager_employment_id": boss}})
        self.assertEqual(again["agent_id"], agent)
        self.assertNotEqual(again["id"], original)
        history = self.api("employments?agent_id=" + agent)
        self.assertEqual([e["status"] for e in history], ["active", "ended"])
        self.assertEqual(self.api("agents/" + agent)["agent"], profile)
        actions = [e["action"] for e in self.api("audit-records") if e["target_id"] == original]
        self.assertEqual(actions.count("employment.reassigned"), 2)
        self.assertIn("employment.ended", actions)

    def demo(self):
        self.token = self.cli("seed-demo")
        self.assertEqual(len(self.token), 64)
        self.assertEqual(self.cli("seed-demo"), "")
        self.start()
        chart = self.api("org-chart")
        names = {a["id"]: a["name"] for a in chart["agents"]}
        people = {names[e["agent_id"]]: e for e in chart["employments"]}
        self.assertEqual(len(people), 11)
        self.assertEqual(len(chart["positions"]), 11)
        self.assertEqual(len(self.api("approval-policies")), 2)
        return people

    def test_succession_demo(self):
        people = self.demo()
        boss, lead, engineer = people["林远"], people["沈川"], people["李华"]
        handover = "employments/" + boss["id"] + "/handover"
        plan = {"successor_id": lead["id"], "successor_version": lead["version"],
                "successor_position_id": boss["position_id"], "departure": "end",
                "department_version": 2}
        before = self.api("org-chart")
        self.api(handover, plan, version=1, expected=409)
        self.assertEqual(self.api("org-chart"), before)
        self.api("departments/" + lead["department_id"] + "/leader",
                 {"leader_employment_id": engineer["id"]}, method="PUT", version=2)
        self.api("employments/" + engineer["id"], {"position_id": lead["position_id"]},
                 method="PATCH", version=1)
        self.api(handover, plan, version=1)
        self.api("employments/reassign-reports", [
            {"employment_id": people[name]["id"], "version": people[name]["version"],
             "manager_employment_id": engineer["id"]} for name in ("王强", "陈晨")])
        chart = self.api("org-chart")
        self.assertEqual(chart["root_leader_id"], lead["id"])
        self.assertEqual(chart["department_tree"]["department"]["leader_employment_id"], lead["id"])
        self.assertEqual(len(chart["direct_reports"][lead["id"]]), 4)
        chain = self.api("employments/" + people["王强"]["id"] + "/reporting-chain")
        self.assertEqual([item["id"] for item in chain], [engineer["id"], lead["id"]])
        self.assertEqual(self.api("company/overview")["root_leader"], "沈川")
        self.assertEqual(len(chart["employments"]), 10)

    def test_approval_demo(self):
        people = self.demo()
        staff = people["李华"]
        job = {k: staff[k] for k in ("position_id", "department_id", "manager_employment_id")}
        payload = {"name": "新员工", "assignment": job}
        conflict = self.api("agents", payload, expected=409)
        self.assertEqual(conflict["error"]["code"], "APPROVAL_REQUIRED")
        form = {"action": "agent.hired", "title": "招聘开发", "reason": "扩充团队", "payload": payload}
        request = self.api("approvals", form)
        self.assertEqual(self.api("company/overview")["pending_approvals"], 1)
        path = "approvals/" + request["id"]
        self.api(path + "/approve", {"comment": "同意"}, version=1)
        self.assertEqual(self.api("company/overview")["employee_count"], 11)
        done = self.api(path + "/execute", {}, version=2, key="run")
        self.assertEqual(done["status"], "executed")
        self.assertEqual(done, self.api(path + "/execute", {}, version=2, key="run"))
        self.api(path + "/execute", {}, version=4, expected=409)
        self.assertEqual(self.api("company/overview")["employee_count"], 12)
        self.assertEqual(self.api("company/overview")["pending_approvals"], 0)
        agent = done["result"]["agent_id"]
        self.assertIn(agent, [a["id"] for a in self.api("org-chart")["agents"]])
        self.assertEqual(len([e for e in self.api("audit-records?limit=200")
                              if e["target_id"] == agent and e["action"] == "agent.hired"]), 1)

        temp = self.api("departments", {"parent_id": people["林远"]["department_id"], "name": "临时"})
        job["department_id"] = temp["id"]
        pending = self.api("approvals", form)
        path = "approvals/" + pending["id"]
        self.api("departments/" + temp["id"] + "/archive", {}, version=1)
        self.api(path + "/approve", {}, version=1)
        failed = self.api(path + "/execute", {}, version=2)
        self.assertEqual(failed["status"], "failed")
        self.assertTrue(failed["result"]["error"])
        self.assertEqual(len(self.api("agents")), 12)

    def test_restart_demo(self):
        people = self.demo()
        profile = {"name": "林远", "personality": "稳健"}
        path = "agents/" + people["林远"]["agent_id"]
        updated = self.api(path, profile, method="PATCH", version=1, key="update")
        form = {"action": "agent.hired", "title": "测试申请", "reason": "新增岗位",
                "payload": {"name": "新人", "assignment": {
                    "department_id": people["张悦"]["department_id"],
                    "position_id": people["张悦"]["position_id"],
                    "manager_employment_id": people["许衡"]["id"]}}}
        req = self.api("approvals", form)
        review = "approvals/" + req["id"]
        self.api(review + "/approve", {}, version=1)
        self.api(review + "/execute", {}, version=2)
        paths = ["company", "company/overview", "org-chart", "agents", "employments",
                 "approval-policies", "approvals", review, "audit-records?limit=200"]
        before = {p: self.api(p) for p in paths}
        self.stop()
        self.control("restart")
        self.start()
        self.assertEqual(self.api(path, profile, method="PATCH", version=1, key="update"), updated)
        for p in paths:
            with self.subTest(path=p):
                self.assertEqual(self.api(p), before[p])


if __name__ == "__main__":
    unittest.main(verbosity=2)
