"""Exercise the lab's recovery and live binding decisions without a model or Docker."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room
import training


class LabIsolationTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.company = self.root / ".companies" / "demo"
        self.state = self.company / "state"
        self.state.mkdir(parents=True)
        self.policy = dict(version=1, epoch="recovery-2", image="sha256:" + "1" * 64)
        room.save_json(self.state / "execution_isolation.json", self.policy)
        room.save_json(self.state / "company.json", dict(company_id="demo", harness="dsh"))
        self.home = self.root / "company-codex"
        personal = self.root / "owner" / ".codex"
        for home in (self.home, personal):
            home.mkdir(parents=True)
            (home / "config.toml").write_text("# test only", encoding="utf-8")
        for context in (
            patch.dict(os.environ, dict(AI_COMPANY_PROJECTS_ROOT=str(self.root), LAB_HARNESS="dsh",
                       RUNTIME_CODEX_HOME=str(self.home), CODEX_HOME=str(personal),
                       RUNTIME_SANDBOX_PREFLIGHT="false"), clear=True),
            patch.object(Path, "home", return_value=personal.parent),
            patch.object(room, "codex_executable", return_value=str(self.root / "codex")),
            patch.object(room, "detect_dsh_available", return_value=True),
            patch.object(room.shutil, "which", return_value=sys.executable),
        ):
            context.start()
            self.addCleanup(context.stop)
        self.lab = room.Lab()
        self.lab.company_dir = self.company
        self.lab.folder = self.company / "logs"
        self.lab.folder.mkdir()
        self.lab.server_exe = self.root / "stub"
        self.lab.execution_policy = room.recovery_policy(self.company)
        self.bindings = self.state / "employee_harnesses.json"
        self.calls = []

    def build(self):
        return self.lab._build_runtime_env(self.company, "1", "2", "dummy", True)

    def preflight(self, args, *, env, **kwargs):
        backend = env["RUNTIME_HARNESS"]
        self.calls.append(backend)
        self.assertEqual(args[1], "preflight-sandbox")
        self.assertNotIn("DATABASE_URL", env)
        self.assertEqual(env["AI_COMPANY_EXECUTION_EPOCH"], self.policy["epoch"])
        proof = dict(backend=backend, execution="disposable-container", network="none",
                     native_tools=False, image=self.policy["image"], isolation_enforced=True,
                     cross_employee_read_denied=True, cross_employee_write_denied=True,
                     input_read_only=True, control_plane_canary_hidden=True, child_checked=True,
                     host_environment_filtered=True, review_read_only=True, workspace_write_ok=True)
        if backend == "codex":
            proof["isolated_dynamic_tools"] = True
        return subprocess.CompletedProcess(args, 0, json.dumps(proof))

    def launch(self):
        env = self.build()
        with patch.object(room.subprocess, "run", side_effect=self.preflight), \
                patch.object(room.subprocess, "check_output", return_value="dummy"), \
                patch.object(room.subprocess, "Popen") as process, patch.object(room.HTTP, "open"):
            process.return_value.poll.return_value = None
            self.lab.base = "http://localhost"
            self.lab._launch_server(self.lab.server_exe, env)
        return env

    def test_reopen_isolated_company_with_both_backends(self):
        self.assertTrue(self.lab.snapshot()["companies"][0]["isolated"])
        bindings = {str(uuid4()): "dsh", "hire:" + str(uuid4()): "codex"}
        room.save_json(self.bindings, bindings)
        self.lab.harness = "codex"
        env = self.launch()
        self.assertEqual(self.calls, ["codex", "dsh"])
        self.assertEqual(self.lab.bindings, bindings)
        self.assertEqual(Path(env["RUNTIME_HARNESS_BINDINGS"]), self.bindings)
        self.assertEqual(env["RUNTIME_CODEX_EXE"], self.lab.codex_exe)
        self.assertEqual(Path(env["RUNTIME_CODEX_HOME"]), self.home)
        self.assertNotIn("CODEX_HOME", env)
        self.assertNotIn("RUNTIME_SANDBOX_PREFLIGHT", env)
        for key in ("RUNTIME_WORKSPACE_ROOT", "RUNTIME_DSH_WORKSPACE_ROOT"):
            self.assertEqual(Path(env[key]), self.company / "isolated" / self.policy["epoch"])
        self.assertEqual(env["RUNTIME_DSH_PERMISSION_MODE"], "workspace-write")
        self.assertEqual(env["RUNTIME_SANDBOX_IMAGE"], self.policy["image"])
        train = training.training_env(self.lab.onboarding.env)
        for key in ("AI_COMPANY_EXECUTION_EPOCH", "AI_COMPANY_REQUIRE_ISOLATION",
                    "AI_COMPANY_EXEC_IMAGE", "AI_COMPANY_DOCKER_CLI", "RUNTIME_CODEX_HOME"):
            self.assertEqual(train[key], env[key])
        for key in ("DATABASE_URL", "AI_COMPANY_PROJECTS_ROOT", "RUNTIME_HARNESS_BINDINGS"):
            self.assertNotIn(key, train)

    @unittest.skipUnless(os.name == "nt", "Windows native workspace")
    def test_native_codex_override_requires_workspace_check_before_switch_and_reopen(self):
        self.lab.execution_policy = None
        self.lab.harness = "codex"
        status = "deferred_no_project"

        def native(args, *, env, **kwargs):
            backend = env["RUNTIME_HARNESS"]
            self.calls.append(backend)
            if backend == "codex" and self.lab.project_id:
                self.assertEqual(env["AI_COMPANY_PROJECT_SOURCE"], self.lab.source)
                self.assertNotIn("DATABASE_URL", env)
            proof = dict(backend=backend, workspace_preflight=status)
            return subprocess.CompletedProcess(args, 0, json.dumps(proof))

        self.preflight = native
        self.launch()
        self.assertNotIn("codex", self.lab._verified_backends)
        self.lab.harness, self.lab.project_id = "dsh", "example"
        self.launch()
        self.assertEqual(self.calls, ["codex", "dsh"])
        employee = str(uuid4())
        with patch.object(room.subprocess, "run", side_effect=native):
            with self.assertRaisesRegex(RuntimeError, "工作区预检"):
                self.lab.set_harness(employee, "codex")
            self.assertEqual(room.read_json(self.bindings), {})
            status = "passed"
            self.lab.set_harness(employee, "codex")
            self.lab.set_harness(str(uuid4()), "codex")
        self.assertEqual(self.calls, ["codex", "dsh", "codex", "codex"])
        self.launch()
        self.assertEqual(self.calls[-2:], ["dsh", "codex"])

    def test_switch_checks_before_persisting_and_rechecks_on_restart(self):
        self.launch()
        self.lab.phase = "company"
        employee, candidate = str(uuid4()), str(uuid4())
        self.lab.people = {employee: {}}
        self.lab.staffing = [{"id": candidate}]
        self.lab.refresh_people_from_db = Mock()
        self.lab.snapshot = Mock(return_value={"requests": []})
        original = self.bindings.read_bytes()
        with patch.object(room.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, "{}")):
            with self.assertRaisesRegex(RuntimeError, "隔离证明"):
                self.lab.command("/employee-harness", dict(employee=employee, harness="codex"))
        self.assertEqual(self.bindings.read_bytes(), original)
        self.assertNotIn("codex", self.lab._verified_backends)
        with patch.object(room.subprocess, "run", side_effect=self.preflight):
            self.lab.command("/employee-harness", dict(employee=employee, harness="codex"))
            self.lab.command("/employee-harness", dict(candidate=candidate, harness="codex"))
            self.assertEqual(room.read_json(self.bindings), {employee: "codex", "hire:" + candidate: "codex"})
            self.lab.command("/employee-harness", dict(employee=employee, harness=""))
        self.assertEqual(self.calls, ["dsh", "codex"])
        self.launch()
        self.assertEqual(self.calls, ["dsh", "codex", "dsh", "codex"])
        self.assertEqual(self.lab.bindings, {"hire:" + candidate: "codex"})

    def test_codex_must_not_fall_back_to_personal_profile(self):
        for choice in ("", os.environ["CODEX_HOME"], "relative", str(self.root / "missing")):
            with self.subTest(home=choice), patch.dict(os.environ, RUNTIME_CODEX_HOME=choice):
                self.lab.harness = "dsh"
                env = self.build()
                self.assertNotIn("CODEX_HOME", env)
                self.assertNotIn("RUNTIME_CODEX_HOME", env)
                self.lab.harness = "codex"
                with self.assertRaisesRegex(RuntimeError, "RUNTIME_CODEX_HOME"):
                    self.build()
        self.lab.harness = "files"
        with self.assertRaisesRegex(RuntimeError, "隔离模式"):
            self.build()

    def test_wrong_backend_or_reduced_proof_cannot_authorize_codex(self):
        response = self.preflight(["stub", "preflight-sandbox"], env=training.training_env(
            dict(self.build(), RUNTIME_HARNESS="codex")))
        proof = json.loads(response.stdout)
        for field, value in (("backend", "dsh"), ("network", "host"), ("native_tools", True),
                             ("image", "latest"), ("execution", "local"), ("review_read_only", False),
                             ("cross_employee_read_denied", False), ("isolated_dynamic_tools", None)):
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                room.verify_isolation(self.policy, "codex", dict(proof, **{field: value}))
