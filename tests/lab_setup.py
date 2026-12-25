"""Local training fixture. Keep handbook validation and the appointment flow."""
import time
from unittest.mock import patch
from apps.lab import room
import training

import research


APPROACH = dict(capabilities="可读取文本", method="对照原文归纳", feedback="仅研究资料，拟回读核对",
                limits="尚未实测")
FIRST_READING = dict(quote="小王周四交接", memo="交接记录要写清人和日期")
CASE_QUOTE = "小李周五复核"
CASE = dict(source=2, name="责任能否落实", good="案例写明小李周五复核，接手人知道谁何时处理",
            bad="推演只写尽快复核，容易遗漏", check="从记录里找出责任人和期限")


def fixture_doc(url, limit):
    assert url.startswith("https://example.org/")
    example = FIRST_READING["quote"] if url.endswith("/1") else CASE_QUOTE
    data = f"<title>资料 {url[-1]}</title><p>岗位说明和练习案例：{example}。</p>".encode()
    return research.Download(url, "text/html", data)


def choose(material):
    count = len(material["sources"])
    if count < 2:
        return dict(action="fetch", goal=1, url=f"https://example.org/{count+1}", **(FIRST_READING if count else {}))
    return dict(action="finish", goal=1, conclusion="结合资料理解岗位职责", sources=[1, 2],
                approach=APPROACH, quote=CASE_QUOTE, case=CASE)


def lesson(exe, env, stop, instruction, material):
    if "readings" in material:
        assert set(material) == {"role", "readings"}
        answer = dict(purpose="管理团队", concepts="协作与验收·" + material["role"]["title"], standards=[
            dict(name=f"标准{i}", good="正确示例", bad="错误示例", check="核对产出",
                 source=material["readings"]["sources"][i]["id"])
            for i in range(2)])
    else:
        assert "goals" in material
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
