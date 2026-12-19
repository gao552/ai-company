"""Local training fixture. Keep the actual exam, admission and appointment gates."""
import time
from unittest.mock import patch
from apps.lab import room
import training

readings = training.learning_topics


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
        answer = {"topics": ["组织管理", "岗位实践"]}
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
    with patch.object(training, "model_turn", lesson), patch.object(training, "learning_topics", readings):
        with room.LOCK:
            lab.command("/company", dict(company_name="测试公司", departments=departments,
                                         harness=harness, director={"title":"项目负责人"}))
            lab.command("/recruit", {})
        wait_leaders(lab)
