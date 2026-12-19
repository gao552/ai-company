"""Local training fixture. Keep the actual exam, admission and appointment gates."""
import time
from unittest.mock import patch
from apps.lab import room
import training

import research


def fixture_doc(url, limit):
    assert url.startswith("https://example.org/")
    data = ("<title>资料 " + url[-1] + "</title><p>岗位说明和练习案例</p>").encode()
    return research.Download(url, "text/html", data)


def choose(material):
    count = len(material["sources"])
    if count < 2:
        return dict(action="fetch", goal=1, url=f"https://example.org/{count+1}")
    return dict(action="finish", goal=1, conclusion="结合资料理解岗位职责", sources=[1, 2])


def lesson(exe, env, stop, instruction, material):
    if "cases" in material:
        answer = {"answers": [dict(choice="A" if q["A"] == "合格案例" else "B",
                                   reason="符合岗位", fix="复核交接") for q in material["cases"]]}
    elif "handbook" in material:
        answer = {"cases": [dict(good="合格案例", bad="缺陷案例", reason="遗漏验证") for _ in range(3)]}
    elif "readings" in material:
        answer = dict(purpose="管理团队", concepts="协作与验收·" + material["role"]["title"], standards=[
            dict(name=f"标准{i}", good="正确示例", bad="错误示例", check="核对产出", source=1+i%2)
            for i in range(3)])
    else:
        answer = choose(material)
    return dict(answer=answer, input_tokens=1, output_tokens=1)


def wait_leaders(lab, timeout=45):
    until = time.monotonic()+timeout
    while time.monotonic() < until:
        with room.LOCK:
            if lab.leaders_ready():
                return
            if any(v["state"] == "failed" for v in lab.onboarding.records.values()):
                break
        time.sleep(.1)
    raise AssertionError([(v["title"], v["stage"]) for v in lab.onboarding.records.values()])


def prepare_company(lab, departments, harness="off"):
    with patch.object(training, "model_turn", lesson), patch.object(research, "download", fixture_doc):
        with room.LOCK:
            lab.command("/company", dict(company_name="测试公司", departments=departments,
                                         harness=harness, director={"title":"项目负责人"}))
            lab.command("/recruit", {})
        wait_leaders(lab)
