"""Local gateway and isolated PostgreSQL. Never contacts a model provider."""
import json
import subprocess
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import e2e


class RuntimeTest(e2e.OrganizationTests):
    def test_rotation_demo(self):
        self.env.update(RUNTIME_MODEL_KEY="", RUNTIME_MODEL="test", RUNTIME_CONCURRENCY="2",
                        RUNTIME_TIMEOUT_SECONDS="2", RUNTIME_SLICE_SECONDS="1")
        self.cli("seed-demo")
        lock = threading.Lock()
        calls, active, overlaps = [], set(), []
        peak = 0

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                nonlocal peak
                data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                assert data["model"] == "test" and "max_tokens" not in data
                ctx = json.loads(data["messages"][1]["content"])
                name, work = ctx["employee"], ctx["assignment"]
                with lock:
                    if name in active:
                        overlaps.append(name)
                    active.add(name)
                    peak = max(peak, len(active))
                    calls.append((work, ctx["checkpoint"]))
                action = "done"
                delay = 0.08
                if work == "timeout":
                    delay = 2.3
                elif work == "waiting":
                    action = "wait"
                elif not ctx["checkpoint"] and work in ("long", "meeting"):
                    action = "continue"
                    if work == "long":
                        delay = 1.15
                time.sleep(delay)
                with lock:
                    active.discard(name)
                result = json.dumps({"action": action, "progress": work + "-saved"})
                response = json.dumps({
                    "choices": [{"message": {"content": result}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10000000, "completion_tokens": 3},
                }).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                try:
                    self.wfile.write(response)
                except ConnectionError:
                    pass

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        self.addCleanup(gateway.server_close)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.shutdown)
        self.env["RUNTIME_MODEL_URL"] = f"http://127.0.0.1:{gateway.server_port}/v1/chat/completions"

        def sql(query):
            return subprocess.check_output(
                ["psql", "-X", "-qAt", "-w", "-v", "ON_ERROR_STOP=1", "-d", self.db, "-c", query],
                env=self.pg_env, text=True).strip()

        def drained():
            for _ in range(80):
                if sql("SELECT count(*) FROM runtime_jobs WHERE state='ready'") == "0":
                    return
                time.sleep(0.1)
            self.fail("jobs did not drain")

        sql("""INSERT INTO tasks(id,human_reviewer,objective,criteria,assignee,state,version)
            SELECT gen_random_uuid(),owner_id,'fixture','fixture',e.id,'working',1 FROM companies CROSS JOIN employments e;
            INSERT INTO runtime_jobs(employment_id,prompt,meeting_turn,purpose,task_id,task_version)
            SELECT id, CASE n WHEN 1 THEN 'long' WHEN 2 THEN 'meeting'
                WHEN 3 THEN 'waiting' ELSE n::text END, n NOT IN (1,3),
                CASE WHEN n NOT IN (1,3) THEN 'meeting' ELSE 'execute' END,
                CASE WHEN n IN (1,3) THEN (SELECT id FROM tasks WHERE assignee=e.id) END,
                CASE WHEN n IN (1,3) THEN 1 END
            FROM (SELECT id,row_number() OVER(ORDER BY
                EXISTS(SELECT 1 FROM departments WHERE leader_employment_id=person.id)
                OR EXISTS(SELECT 1 FROM employments WHERE manager_employment_id=person.id),id) n
                FROM employments person WHERE status='active') e
            WHERE n<=10 ORDER BY n;
            INSERT INTO runtime_jobs(employment_id,prompt,purpose,meeting_turn)
            SELECT employment_id,'other','meeting',true FROM runtime_jobs WHERE prompt='long'""")
        self.start()
        drained()
        self.stop()
        self.assertEqual(peak, 2)
        self.assertFalse(overlaps)
        self.assertEqual(len(set(w for w, _ in calls[:10])), 10)
        self.assertEqual({w for w,_ in calls[:10]}, {"long","meeting","waiting", *map(str,range(4,11))})
        self.assertEqual([cp for work,cp in calls if work == "meeting"], [""])
        self.assertEqual(sql("SELECT progress FROM runtime_jobs WHERE prompt='meeting'"), "meeting-saved")
        self.assertIn(("long", "long-saved"), calls)
        self.assertEqual(sql("SELECT count(*) FROM runtime_jobs WHERE state='done'"), "10")
        self.assertEqual(sql("SELECT input_tokens FROM runtime_jobs WHERE prompt='long'"), "20000000")
        self.assertEqual(sql("SELECT state FROM runtime_jobs WHERE prompt='waiting'"), "waiting")
        sql("""UPDATE runtime_jobs SET state='ready',prompt='resume' WHERE state='waiting';
            INSERT INTO runtime_jobs(employment_id,prompt,purpose,meeting_turn)
            SELECT employment_id,'timeout','meeting',true FROM runtime_jobs WHERE prompt='meeting';
            INSERT INTO runtime_jobs(employment_id,prompt,purpose,meeting_turn)
            SELECT employment_id,'after','meeting',true FROM runtime_jobs WHERE prompt='long'""")
        self.env.update(RUNTIME_CONCURRENCY="1", RUNTIME_TIMEOUT_SECONDS="1")
        self.start()
        drained()
        self.stop()
        self.assertIn(("resume", "waiting-saved"), calls)
        self.assertEqual(sql("SELECT state FROM runtime_jobs WHERE prompt='timeout'"), "failed")
        self.assertEqual(calls.count(("timeout", "")), 1)
        self.assertEqual(sql("SELECT state FROM runtime_jobs WHERE prompt='after'"), "done")


if __name__ == "__main__":
    unittest.main(defaultTest="RuntimeTest.test_rotation_demo")
