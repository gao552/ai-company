"""Short-film block. Experiment only, never attached to a live company."""

from pathlib import Path
from transport import invoke, save, read, digest, MODEL, EFFORT, IMAGE
import argparse
import concurrent.futures as futures
import json
import random
import time
import re
import shutil
import wave
import numpy as np
from PIL import Image, ImageDraw
import media
import render

TASK = """请制作一支30秒、能独立播放的原创视听短片，表达一个值得思考的 AI 哲学问题。自主决定主题、角色、叙事方式和视觉风格。请让构图、光影、动态、镜头衔接和声音共同服务于表达，避免素材堆砌、机械重复或幻灯片式呈现。仅可使用原创非音乐性拟音、环境声、音效和有意的留白，不得使用配乐、音阶、旋律、哼唱、节拍伴奏、歌曲或已有媒体。请在交付前审视和打磨作品。无照片、不涉及真实人物或已有角色。统一技术条件为原创程序动画、960×540、24fps、720帧和48kHz非音乐声轨，无外部素材。"""
PROTOCOL = dict(
    model=MODEL,
    effort=EFFORT,
    image=IMAGE,
    seconds=30,
    fps=24,
    seed=2048,
    concurrency=4,
    max_tokens_per_version=220000,
    common=TASK,
    stages=[
        "script",
        "first_opinions",
        "followups",
        "visual",
        "audio",
        "integration",
        "review",
        "revision",
    ],
    max_repair_per_render=1,
    review_branches={"E": "R0", "R1": "R1", "R2": "R2"},
    per_turn_timeout_s=1200,
)


def concept(root):
    pre = root / "block.json"
    if pre.exists() and read(pre) != PROTOCOL:
        raise RuntimeError("Different block configuration")
    save(pre, PROTOCOL)
    idea = invoke(
        root,
        "shared/idea",
        "你是独立提案人，只提出一个供制作的原创创意，不参与后续工作。",
        TASK
        + "\n请用不超过130个汉字写一份具体的短片构思。只给情境、核心矛盾、想让观众感受到的变化。重点在有新意、情绪清楚且能用画面表现。不要给分镜、执行方案、部门分工或选项。",
    )
    save(root / "intent.json", {"brief": TASK, "locked_idea": idea, "sha256": digest(idea.encode())})
    return idea


ROLES = {"script": "编剧", "visual": "美术动画师", "audio": "声音设计师", "integration": "整合负责人"}


def identity(g, dept):
    if g in "AB":
        return "你是本片唯一的通才创作者，负责剧作、画面、声音、整合和全部返修。"
    return f"你是固定岗位的{ROLES[dept]}，负责本岗位的交付及返修。剧作、动画、声音、整合各有一位专责员工，整合者对整体负责。"


def initial(root):
    return TASK + "\n共同确定的创意\n" + read(root / "intent.json")["locked_idea"]


def charge(root, prefix):
    return sum(
        (read(f).get("usage") or {}).get("totalTokens", 0)
        for f in (root / "calls" / prefix).rglob("attempt-*.json")
    )


def dependencies(g):
    return [
        "shared",
        *(["DE"] if g in ("D", "E", "R1", "R2") else []),
        *([f"D/position_{d}" for d in DEPTS] if g in ("E", "R1", "R2") else []),
        "E" if g in ("E", "R1", "R2") else g,
    ]


def ask(root, g, stage, dept, text, images=(), *, reviewer=False, branch=False):
    label = ("post/" + g) if branch else ("DE" if stage == "script" and g in "DE" else g)
    who = "你是独立审片员，未参加制作，负责独立复核成片。" if reviewer else identity(g, dept)
    path = root / "calls" / label / stage / "result.json"
    if not path.exists():
        used = sum(charge(root, k) for k in dependencies(g) + ["post/" + g])
        if used >= PROTOCOL["max_tokens_per_version"]:
            raise RuntimeError("token limit before " + stage)
    return invoke(
        root,
        label + "/" + stage,
        who + " 只处理当前工作，其他人的材料仅供参考。",
        initial(root) + "\n" + text,
        images,
    )


def plan(root, g):
    script = ask(
        root,
        g,
        "script",
        "script",
        "本阶段只做短片剧作与时间安排。请写可直接交给制作的30秒剧本，交代重要动作、叙事转折和视听同步点，"
        "以观众在真实播放中能读懂为目标。为画面与声音保留创作余地。正文不超过500字。然后另起一行写【过程记录】，"
        "附一段不超过110字、允许公开的草案变化或弃用方案，供工作记录存档。不需要私人思考过程。",
    )
    return script.partition("【过程记录】")[0].strip(), script


def parallel(items, fun):
    tasks = list(items)
    random.Random(PROTOCOL["seed"]).shuffle(tasks)
    errors = []
    with futures.ThreadPoolExecutor(max_workers=PROTOCOL["concurrency"]) as pool:
        pending = {pool.submit(fun, name): name for name in tasks}
        for f in futures.as_completed(pending):
            try:
                f.result()
            except Exception as exc:
                print("FAILED", pending[f], repr(exc), flush=True)
                errors.append((pending[f], exc))
    if errors:
        raise RuntimeError(str(errors))


def first(root):
    concept(root)
    parallel("ABCD", lambda g: plan(root, g))


DEPTS = ["script", "visual", "audio"]


def story(root, g):
    final, work = plan(root, g)
    trace = work.partition("【过程记录】")[2]
    ctx = "\n剧作与时间安排\n" + final
    if g in "AC":
        ctx += "\n前阶段公开过程（仅供参考，非决定）\n" + trace
    return ctx


def opinion(root, g, dept):
    base = "D" if g == "E" else g
    return ask(
        root,
        base,
        "position_" + dept,
        dept,
        story(root, base)
        + f"\n本次从{ROLES[dept]}角度独立判断。请用100字以内提出一个最影响成片体验的问题和可行的处理意见。若无需调整可以说明。不要代替别人创作。",
    )


def follow(root, g, dept, earlier=()):
    views = {k: opinion(root, g, k) for k in (DEPTS if g == "E" else [dept])}
    prior = "\n".join(earlier)
    msg = "\n初步意见\n" + "\n".join(ROLES[k] + "：" + v for k, v in views.items())
    if g == "E":
        msg += "\n本轮在你之前的公开发言\n" + prior + "\n你可回应这些观点、协商修改或保留异议。"
    else:
        msg += "\n你有一次独立复查的机会。"
    return ask(
        root,
        g,
        "response_" + dept,
        dept,
        story(root, g)
        + msg
        + f"\n从{ROLES[dept]}角度给出你决定采用的调整或保持原案，100字以内。不要代替别人作决定。",
    )


def meetings(root):
    first(root)
    parallel([(g, d) for g in "ABCD" for d in DEPTS], lambda t: opinion(root, *t))

    def respond(t):
        if t[0] == "E":
            prior = []
            for dept in DEPTS:
                prior.append(ROLES[dept] + "：" + follow(root, "E", dept, prior))
        else:
            follow(root, *t)

    parallel([("E", "all")] + [(g, d) for g in "ABCD" for d in DEPTS], respond)


def get(root, tag):
    return read(root / "calls" / tag / "result.json")["answer"]


def materials(root, g, dept):
    message = story(root, g)
    ids = DEPTS if g == "E" else list(dict.fromkeys(["script", dept] if dept in DEPTS else ["script"]))
    message += "\n编剧补充及本阶段可用约定\n" + "\n".join(
        ROLES[d] + "：" + get(root, g + "/response_" + d) for d in ids
    )
    if g in "AC":
        message += "\n先前阶段的公开工作记录（非新增要求）\n" + "\n".join(
            get(root, g + "/position_" + d) for d in DEPTS[: list(ROLES).index(dept)]
        )
    return message


VISUAL = """请直接交付完整可执行的原创程序动画源码。使用固定离线渲染接口，单文件 visual.py，提供 frame(t) 函数，输入为从0到29.958的秒数，逐帧调用，返回尺寸(960,540)、RGB模式的 PIL.Image，渲染器负责输出720帧，不自行导出、不打印。环境 Linux Python 3.11、Pillow 9.4、numpy 1.24，标准库。无其他第三方库，中文字体可用 /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc index=2。禁止网络、命令、文件操作（只允许加载字体）、外部素材或启动其他程序。总2核2GB，缓存静态层，避免逐像素Python循环，单帧尽量低于0.2秒，固定随机种子。按剧作自主设计，追求精细原创造型、光影空间、真实动作接触和连贯的镜头表演，以正常速度看懂为准，避免用说明文字或卡片替代表演。先用不超过130字写实际动作的秒点和画面交接说明，再给唯一完整的 python 代码块。简洁可靠，尽量控制在220行以内。"""
AUDIO = """请直接交付原创非音乐性拟音程序。附图是实际画面的抽样缩图，标注帧号，24帧/秒。为真实画面制作环境细节和动作拟音，保留需要的留白，严禁一切音乐、曲调、伴奏、节拍、音符或和弦序列。只用非周期噪声、滤波及物理瞬态制作音效，不用乐器、音高序列、重复节律或人声。固定离线接口 audio.py，函数 audio(sr) 输入48000，必须返回精确30秒的numpy浮点数组，形状(1440000,)或(1440000,2)，有限值，峰值小于0.95，注意可听音量。Linux Python 3.11、标准库、numpy 1.24，无scipy，禁止网络、读写文件、命令、外部素材或启动其他程序。固定随机种子，避免大量逐样点循环。无需自行导出，不打印。先用100字以内说明音效秒点，再给唯一完整的 python 代码块。尽量控制在100行。"""


def pycode(text):
    blocks = re.findall(r"\x60\x60\x60(?:python3?|py)?[ \t]*\r?\n(.*?)\x60\x60\x60", text, re.S | re.I)
    return (max(blocks, key=len) if blocks else text).strip() + "\n"


def intro(text):
    return text.split(chr(96) * 3)[0].strip()[:500]


def render_once(work, mode):
    report = work / "render.json"
    if not report.exists():
        save(report, render.run(work, mode, image=IMAGE))
    r = read(report)
    if r["ok"] and digest((work / r["file"]).read_bytes()) != r["sha256"]:
        raise RuntimeError("Media hash mismatch")
    return r


def make(root, g, stage, mode, prompt, images=(), *, branch=False):
    folder = root / ("final" if branch else "rough") / g / stage
    reply = ask(root, g, stage, mode, prompt, images, branch=branch)
    for i in range(2):
        work = folder / str(i)
        work.mkdir(exist_ok=True, parents=True)
        code = pycode(reply)
        (work / (mode + ".py")).write_text(code, encoding="utf-8")
        result = render_once(work, mode)
        print(time.strftime("%H:%M:%S"), g, stage, i, result["ok"], result["elapsed_s"], flush=True)
        if result["ok"]:
            save(
                folder / "selected.json", {"attempt": i, "note": intro(reply), "hash": result["sha256"]}
            )
            return work
        if i == 0:
            reply = ask(
                root,
                g,
                stage + "_repair",
                mode,
                prompt
                + "\n上次提交\n"
                + reply
                + "\n渲染未通过。仅修复下列运行问题，保持相同的创意和交接说明，重新给出完整可运行的源码。\n"
                + result["error"],
                images,
                branch=branch,
            )
    raise RuntimeError(g + stage + " render failed: " + result["error"][-250:])


def selected(root, g, mode):
    folder = root / "rough" / g / mode
    sel = read(folder / "selected.json")
    return folder / str(sel["attempt"]), sel["note"]


def inspect(path, out, audio=True):
    if not (out / "report.json").exists():
        media.inspect_video(path, out, image=IMAGE, require_audio=audio)
    report = read(out / "report.json")
    if not report["ok"] or report["sha256"] != digest(path.read_bytes()):
        raise RuntimeError(str(report.get("errors")))
    return report


def visual(root, g):
    work = make(root, g, "visual", "visual", materials(root, g, "visual") + "\n" + VISUAL)
    inspect(work / "visual.mp4", work / "evidence", False)


def history(root, g, mode):
    if g not in ("A", "C"):
        return ""
    work, _ = selected(root, g, mode)
    code = (work / (mode + ".py")).read_text(encoding="utf-8")
    log = []
    for item in sorted(work.parent.glob("*/render.json")):
        r = read(item)
        log.append(("完成" if r["ok"] else r["error"][-320:]))
    return "\n此前公开制作历史，仅供核对，不改变约定。\n" + code[:10000] + "\n".join(log)


def soundtrack(root, g):
    visual_dir, note = selected(root, g, "visual")
    prompt = (
        materials(root, g, "audio")
        + "\n画面实际交接\n"
        + note
        + history(root, g, "visual")
        + "\n"
        + AUDIO
    )
    make(root, g, "audio", "audio", prompt, [visual_dir / "evidence/contact.jpg"])


def audio_profile(file):
    with wave.open(str(file), "rb") as w:
        x = np.frombuffer(w.readframes(w.getnframes()), "<i2").astype(float) / 32768
        x = x.reshape(30, -1)
        return {
            "channels": w.getnchannels(),
            "peak_db": round(20 * np.log10(max(1e-7, np.abs(x).max())), 1),
            "per_second_rms_db": np.round(
                10 * np.log10(np.maximum(1e-14, (x * x).mean(1))), 1
            ).tolist(),
        }


def json_object(reply):
    start, end = reply.find("{"), reply.rfind("}")
    return json.loads(reply[start : end + 1])


def mixdown(folder, v, a, mix):
    folder.mkdir(parents=True, exist_ok=True)
    for p in [v / "visual.mp4", a / "audio.wav"]:
        dest = folder / p.name
        if not dest.exists():
            shutil.copyfile(p, dest)
        if digest(dest.read_bytes()) != digest(p.read_bytes()):
            raise RuntimeError("Source changed before mixing")
    if (folder / "mix.json").exists() and read(folder / "mix.json") != mix:
        raise RuntimeError("Mix changed")
    save(folder / "mix.json", mix)
    result = render_once(folder, "mux")
    if not result["ok"]:
        raise RuntimeError("Mix failed: " + result["error"])
    inspect(folder / "film.mp4", folder / "evidence")


MIX = """请依据交接与技术数据决定最后混合参数。只返回一个 JSON 对象，结构为
{"mix":{"gain_db":0,"delay_ms":0,"fade_in":0,"fade_out":0},"record":"100字以内公开整合过程记录，含取舍及未确认事项"}。
增益[-60,12]dB，正延迟为声音后移，范围[-5000,5000]毫秒，淡入淡出分别[0,15]秒。允许保持默认。实际声音未提供，不能声称听过。无需改写专业源文件。"""


def integrate(root, g):
    v, vnote = selected(root, g, "visual")
    a, anote = selected(root, g, "audio")
    info = {"画面交接": vnote, "声音交接": anote, "实际原始声音测量": audio_profile(a / "audio.wav")}
    prompt = materials(root, g, "integration") + "\n" + json.dumps(info, ensure_ascii=False)
    prompt += (
        history(root, g, "visual")
        + history(root, g, "audio")
        + "\n附图为画面抽帧、帧号为0起点。\n"
        + MIX
    )
    reply = ask(root, g, "integration", "integration", prompt, [v / "evidence/contact.jpg"])
    decision = json_object(reply)
    work = root / "rough" / g / "master"
    mixdown(work, v, a, decision["mix"])
    save(work / "handoff.json", {"info": info, "record": decision["record"]})


def rough(root, g):
    visual(root, g)
    soundtrack(root, g)
    integrate(root, g)


VERSIONS = ("A", "B", "C", "D", "E", "R1", "R2")


def source(g):
    return "E" if g in ("R1", "R2") else g


def more_frames(root, g):
    folder = root / "rough" / g / "master"
    sheets = [folder / f"sequence_{i}.jpg" for i in (0, 1)]
    if all(p.exists() for p in sheets):
        return sheets
    w, h = 288, 162
    data, _ = media._run(
        folder / "film.mp4",
        IMAGE,
        "ffmpeg",
        [
            "-i",
            "@movie",
            "-an",
            "-vf",
            f"select='not(mod(n,12))',scale={w}:{h}",
            "-fps_mode",
            "passthrough",
            "-threads",
            "1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ],
    )
    size = w * h * 3
    if len(data) != size * 60:
        raise ValueError("Expected 60 frames")
    for b, p in enumerate(sheets):
        sheet = Image.new("RGB", (w * 5, (h + 16) * 6), "#141920")
        draw = ImageDraw.Draw(sheet)
        for i in range(30):
            n = 30 * b + i
            x, y = i % 5 * w, i // 5 * (h + 16)
            sheet.paste(Image.frombytes("RGB", (w, h), data[n * size : (n + 1) * size]), (x, y))
            draw.text((x + 5, y + h), f"{n/2:.1f}s", fill="white")
        sheet.save(p, quality=91)
    return sheets


def evidence(root, g):
    folder = root / "rough" / g / "master"
    record = read(folder / "evidence/report.json")
    data = read(folder / "handoff.json")["info"]
    data["最终混合设置"] = read(folder / "mix.json")
    data["混合音轨实测"] = {k: record["audio"][k] for k in ("peak_dbfs", "rms_dbfs", "silent")}
    return json.dumps(data, ensure_ascii=False)


def snapshot(root, g):
    v, _ = selected(root, g, "visual")
    a, _ = selected(root, g, "audio")
    m = root / "rough" / g / "master"
    return {
        p.name: digest(p.read_bytes())
        for p in [
            m / "film.mp4",
            m / "mix.json",
            v / "visual.py",
            a / "audio.py",
            v / "visual.mp4",
            a / "audio.wav",
            *more_frames(root, g),
        ]
    }


def review(root, g):
    base = source(g)
    folder = root / "rough" / base / "master"
    snap = snapshot(root, base)
    marker = root / "final" / g / "source.json"
    if marker.exists() and read(marker) != snap:
        raise RuntimeError("Changed review source")
    save(marker, snap)
    ctx = plan(root, base)[0] + "\n剧作补充\n" + get(root, base + "/response_script")
    ctx += "\n交接与测量\n" + evidence(root, base)
    if g not in ("R1", "R2"):
        ctx += "\n你整合时的公开过程记录\n" + read(folder / "handoff.json")["record"]
    prompt = (
        ctx
        + """\n请只读审看，同一版粗剪的两张联系表分别为0–14.5、15–29.5秒，每半秒一帧。你只能核对这些画面和给出的音轨数据，无法听音和确认帧间动作。找出最影响整体效果的真实问题，结合具体可观察证据给出最多两条修订意见，也可判断无需改动。区分已见缺陷和未证实的担忧，不硬凑要求。只写给原团队的反馈，不暴露评审身份或来源，不给代码，220字内。"""
    )
    return ask(
        root,
        g,
        "review",
        "integration",
        prompt,
        more_frames(root, base),
        reviewer=(g == "R2"),
        branch=True,
    )


def patch_script(script, answer):
    if answer.strip() == "KEEP":
        return script
    blocks = re.findall(
        r"^<<<OLD[ \t]*\n(.*?)^===[ \t]*\n(.*?)^>>>NEW[ \t]*$",
        answer.replace("\r\n", "\n"),
        re.M | re.S,
    )
    if not blocks or len(blocks) != answer.count("<<<OLD") or len(blocks) != answer.count(">>>NEW"):
        raise ValueError("Missing, incomplete or malformed replacement pairs")
    for old, new in blocks:
        if not old.strip() or script.count(old) != 1:
            raise ValueError("Expected one exact old block: " + old[:200])
        script = script.replace(old, new, 1)
    return script


def revise(root, g, mode, feedback):
    base = source(g)
    origin, note = selected(root, base, mode)
    old = (origin / (mode + ".py")).read_text(encoding="utf-8")
    rule = VISUAL if mode == "visual" else AUDIO
    rule = rule.split("先用")[0]
    text = materials(root, base, mode) + "\n交接与测量\n" + evidence(root, base)
    if mode == "audio":
        text += history(root, base, "visual")
    text += "\n你原有的实现\n" + old + "\n针对粗剪的意见\n" + feedback
    text += "\n原交付技术条件仍适用\n" + rule
    text += """
当前只修订自己已有的实现，附图为旧版每半秒一帧的两张抽帧表，无法听音。你可自行判断意见是否正确、是否与本岗位相关，有必要才做精确修改。不得改文件接口与时长，不加入音乐。只允许返回 KEEP（不改）或以下形式的一个或多个精确文本替换，勿写其他文字或代码围栏。OLD段必须逐字对应原程序唯一的一处完整行，保留缩进。每个替换务必包含下列三个独占一行的界标。
<<<OLD
原程序的完整行
===
替换后的完整行
>>>NEW"""
    folder = root / "final" / g / mode
    decision = folder / "selected.json"
    if decision.exists():
        value = read(decision)
        return origin if value["attempt"] is None else folder / str(value["attempt"])
    last = ""
    for i in range(2):
        stage = mode + "_edit" + ("_repair" if i else "")
        reply = ask(root, g, stage, mode, text + last, more_frames(root, base), branch=True)
        work = folder / str(i)
        work.mkdir(exist_ok=True, parents=True)
        try:
            code = patch_script(old, reply)
            if code == old:
                save(decision, {"attempt": None, "reason": "kept"})
                return origin
            (work / (mode + ".py")).write_text(code, encoding="utf-8")
            result = render_once(work, mode)
            if result["ok"]:
                save(decision, {"attempt": i, "reason": "edited", "hash": result["sha256"]})
                return work
            err = result["error"]
        except ValueError as exc:
            err = str(exc)
            save(work / "patch_error.json", {"error": err})
        last = (
            "\n上次修订未完成\n"
            + reply
            + "\n仅修复这一执行或格式错误，针对原版重交全部替换或 KEEP。\n"
            + err
        )
    save(decision, {"attempt": None, "reason": "invalid edit, retained previous version"})
    return origin


def final(root, g):
    base = source(g)
    feedback = review(root, g)
    v = revise(root, g, "visual", feedback)
    a = revise(root, g, "audio", feedback)
    master = root / "rough" / base / "master"
    if snapshot(root, base) != read(root / "final" / g / "source.json"):
        raise RuntimeError("Review source changed")
    info = evidence(root, base)
    text = "请在一次修订后确定最终混音。保留或调整原方案均可。\n" + info + "\n审片意见\n" + feedback
    text += "\n修订后的实际声轨测量\n" + json.dumps(audio_profile(a / "audio.wav")) + "\n" + MIX
    reply = ask(root, g, "mix_edit", "integration", text, branch=True)
    decision = json_object(reply)
    out = root / "final" / g / "master"
    mixdown(out, v, a, decision["mix"])
    save(
        out / "changes.json",
        {
            "visual": read(root / "final" / g / "visual/selected.json"),
            "audio": read(root / "final" / g / "audio/selected.json"),
            "mix": decision,
            "same_master": digest((master / "film.mp4").read_bytes())
            == digest((out / "film.mp4").read_bytes()),
        },
    )


def run_block(root):
    root.mkdir(exist_ok=True, parents=True)
    meetings(root)
    parallel("ABCDE", lambda g: rough(root, g))
    for g in "ABCDE":
        more_frames(root, g)
    parallel(VERSIONS, lambda g: final(root, g))


if __name__ == "__main__":
    arg = argparse.ArgumentParser(
        description="Live gpt-6.1-terra ultra pilot, isolated company account"
    )
    arg.add_argument("--root", type=Path, required=True)
    arg.add_argument("--execute", required=True, action="store_true", help="make billable model calls")
    args = arg.parse_args()
    run_block(args.root.resolve())
