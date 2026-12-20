"""Offline verification and single-version blind review for the short-film pilot.

The original files are only read. Share the blind/ directory, never its parent.
"""

from __future__ import annotations

import hashlib
import json
import math
from pathlib import Path
import re
import secrets
import shutil
import subprocess
from tempfile import TemporaryDirectory

from PIL import Image, ImageDraw

IMAGE = "sha256:c3d0fa9a63ec72b4313097c07b27f0ebf3341696564325fe9c5d0eedccaa0179"
WIDTH, HEIGHT = 384, 216


def _hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def _json(path, data):
    path.write_text(
        json.dumps(data, ensure_ascii=False, indent=2, allow_nan=False) + "\n", encoding="utf-8"
    )


def _run(source, image, program, args, output=None):
    """Expose one file and, for remuxing only, an empty temporary directory."""
    cmd = []
    if not image and not (shutil.which("ffprobe") and shutil.which("ffmpeg")):
        image = IMAGE
    if image:
        cmd = [
            "docker",
            "run",
            "--pull=never",
            "--rm",
            "--network=none",
            "--read-only",
            "--security-opt=no-new-privileges",
            "--cap-drop=ALL",
            "--pids-limit=96",
            "--cpus=2",
            "--memory=1g",
            "-v",
            f"{source}:/input.movie:ro",
        ]
        if output:
            cmd += ["-v", f"{output.parent}:/out:rw"]
        cmd += [image]
    cmd.append(program)
    if program == "ffmpeg":
        cmd += ["-nostdin", "-nostats", "-hide_banner", "-xerror", "-filter_threads", "2"]
    cmd += ["-protocol_whitelist", "file,pipe", "-threads", "2"]
    cmd.extend(("/input.movie" if image else str(source)) if a == "@movie" else a for a in args)
    if output:
        cmd.append("/out/movie.mp4" if image else str(output))
    p = subprocess.run(cmd, capture_output=True, timeout=240, check=False)
    log = p.stderr.decode("utf-8", "replace")
    if p.returncode or (program == "ffprobe" and log.strip()):
        raise ValueError(log.strip()[-1000:] or f"{program} exited with {p.returncode}")
    return p.stdout, log


def _probe(source, image, *, count=False):
    args = [
        "-v",
        "error",
        "-of",
        "json",
        "-show_entries",
        "stream=index,codec_type,codec_name,width,height,pix_fmt,duration,avg_frame_rate,"
        "sample_rate,channels,nb_read_frames:stream_disposition=attached_pic:format=duration",
    ]
    if count:
        args += ["-count_frames"]
    raw, _ = _run(source, image, "ffprobe", [*args, "@movie"])
    data = json.loads(raw)
    streams = data.get("streams", [])
    video = next(
        (
            s
            for s in streams
            if s["codec_type"] == "video" and not s.get("disposition", {}).get("attached_pic")
        ),
        None,
    )
    if not video:
        raise ValueError("缺少画面轨")
    audio = next((s for s in streams if s["codec_type"] == "audio"), None)
    return video, audio, data.get("format", {})


def _sample(source, image, video, audio, out, report):
    """Decode the entire file. Select frame numbers including the exact last frame."""
    count = int(video.get("nb_read_frames", 0))
    if count <= 0:
        raise ValueError("没有可解码画面")
    mid = count // 2
    indexes = sorted(
        {round(i * mid / 6) for i in range(6)}
        | {mid + round(i * (count - 1 - mid) / 5) for i in range(6)}
    )
    select = "+".join(f"eq(n,{n})" for n in indexes)
    vf = (
        f"select='{select}',scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=decrease,"
        f"pad={WIDTH}:{HEIGHT}:(ow-iw)/2:(oh-ih)/2,setsar=1"
    )
    args = [
        "-i",
        "@movie",
        "-map",
        f"0:{video['index']}",
        "-vf",
        vf,
        "-fps_mode",
        "passthrough",
        "-threads",
        "1",
        "-pix_fmt",
        "rgb24",
        "-f",
        "rawvideo",
        "pipe:1",
    ]
    if audio:
        args += [
            "-map",
            f"0:{audio['index']}",
            "-af",
            "astats=measure_perchannel=none:measure_overall=Peak_level+RMS_level",
            "-f",
            "null",
            "-",
        ]
    raw, log = _run(source, image, "ffmpeg", args)
    size = WIDTH * HEIGHT * 3
    if len(raw) != len(indexes) * size:
        raise ValueError("解码帧数和预期的采样数量不符")
    sheet = Image.new("RGB", (4 * WIDTH, 3 * (HEIGHT + 20)), "#141921")
    draw = ImageDraw.Draw(sheet)
    for i, index in enumerate(indexes):
        frame = Image.frombytes("RGB", (WIDTH, HEIGHT), raw[size * i : size * (i + 1)])
        for name, target in [("first", 0), ("middle", count // 2), ("last", count - 1)]:
            if index == target:
                frame.save(out / f"{name}.jpg", quality=93)
        x, y = i % 4 * WIDTH, i // 4 * (HEIGHT + 20)
        sheet.paste(frame, (x, y))
        draw.text((x + 5, y + HEIGHT + 2), f"frame {index}", fill="white")
    sheet.save(out / "contact.jpg", quality=91)
    report.update(contact=str(out / "contact.jpg"), frame_count=count, sample_frames=indexes)
    if not audio:
        return
    levels = dict(re.findall(r"\[Parsed_astats_[^\]]+\] (Peak|RMS) level dB: ([^\s]+)", log))
    if set(levels) != {"Peak", "RMS"} or not int(audio.get("nb_read_frames", 0)):
        raise ValueError("没有可测量的音频样本")
    report["audio"]["silent"] = levels["Peak"] == "-inf"
    for kind, value in levels.items():
        db = float(value)
        if not math.isfinite(db) and value != "-inf":
            raise ValueError("无效的音频电平")
        report["audio"][kind.lower() + "_dbfs"] = db if math.isfinite(db) else None
    if report["audio"]["silent"]:
        report["warnings"].append("音轨全静音，请核对是否符合创作意图")


def inspect_video(path, out_dir, *, image=None, require_audio=True):
    """Write technical evidence. A positive result says nothing about aesthetic quality."""
    source, out = Path(path).resolve(), Path(out_dir).resolve()
    out.mkdir(parents=True, exist_ok=True)
    if source.parent == out and source.name.lower() in {
        "report.json",
        "contact.jpg",
        "first.jpg",
        "middle.jpg",
        "last.jpg",
    }:
        raise ValueError("请将核验文件保存在单独目录")
    report = dict(
        ok=False, sha256=None, duration=None, audio=None, contact=None, errors=[], warnings=[]
    )
    try:
        report["sha256"] = _hash(source)
        video, audio, container = _probe(source, image, count=True)
        duration = float(video.get("duration", container.get("duration", 0)))
        if not math.isfinite(duration) or duration <= 0:
            raise ValueError("无法确认视频时长")
        report.update(duration=duration, video=video, audio=audio)
        if not 25 <= duration <= 35:
            report["errors"].append("画面时长超出 25–35 秒")
        if require_audio and not audio:
            report["errors"].append("缺少音轨")
        if audio and "duration" in audio and abs(float(audio["duration"]) - duration) > 0.25:
            report["warnings"].append("音画轨长度相差超过 0.25 秒，请复核")
        _sample(source, image, video, audio, out, report)
        report["ok"] = not report["errors"]
    except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
        report["errors"].append(str(exc))
    _json(out / "report.json", report)
    return report


def build_blind_review(videos, out_dir, *, image=None, seats=5):
    """Package selected cuts. For each block of N viewers, show all N cuts once."""
    if not videos or not isinstance(seats, int) or seats < 1:
        raise ValueError("需要至少一份参评成片及一个名额")
    root = Path(out_dir).resolve()
    root.mkdir(parents=True, exist_ok=True)
    if (root / "blind").exists() or (root / "key.json").exists():
        raise FileExistsError("该目录已有盲评包，请为新批次使用独立目录")
    items = []
    for label, path in videos.items():
        source = Path(path).resolve(strict=True)
        video, audio, _ = _probe(source, image)
        if not audio:
            raise ValueError(f"{label} 缺少音轨")
        items.append((label, source, video, audio))
    # Keep streams bit-for-bit when possible. Otherwise apply one policy to all versions.
    copy = all(
        v["codec_name"] == "h264" and v.get("pix_fmt") == "yuv420p" and a["codec_name"] == "aac"
        for _, _, v, a in items
    )
    codecs = (
        ["-c", "copy"]
        if copy
        else [
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "fast",
            "-crf",
            "12",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "256k",
        ]
    )
    rng = secrets.SystemRandom()
    rng.shuffle(items)
    versions = {}
    with TemporaryDirectory(dir=root) as temp:
        public = Path(temp) / "blind"
        public.mkdir()
        for label, source, video, audio in items:
            video_id = secrets.token_hex(8)
            target = public / f"{video_id}.mp4"
            with TemporaryDirectory(dir=temp) as work:
                movie = Path(work) / "movie.mp4"
                _run(
                    source,
                    image,
                    "ffmpeg",
                    [
                        "-i",
                        "@movie",
                        "-map",
                        f"0:{video['index']}",
                        "-map",
                        f"0:{audio['index']}",
                        "-map_metadata",
                        "-1",
                        "-map_metadata:s",
                        "-1",
                        "-map_chapters",
                        "-1",
                        *codecs,
                        "-movflags",
                        "+faststart",
                    ],
                    movie,
                )
                _probe(movie, image, count=True)
                movie.rename(target)
            versions[video_id] = dict(label=label, sha256=_hash(source), blind_sha256=_hash(target))
        order = []
        for _ in range(seats):
            order.extend(rng.sample(list(versions), len(versions)))
        assignments = {f"V{i:03d}": vid for i, vid in enumerate(order, 1)}
        browser = {
            "assignments": assignments,
            "hashes": {vid: v["blind_sha256"] for vid, v in versions.items()},
        }
        html = _HTML.replace("__PLAN__", json.dumps(browser)).replace("__COUNT__", str(len(order)))
        (public / "index.html").write_text(html, encoding="utf-8")
        key = dict(versions=versions, assignments=assignments, remux_only=copy)
        _json(root / "key.json", key)
        public.rename(root / "blind")
    return key


_HTML = """<!doctype html>
<html lang="zh-CN"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>短片观众反馈</title>
<style>
*{box-sizing:border-box}body{margin:0;background:#12171f;color:#eaf0fa;font:17px/1.7 system-ui,sans-serif}
main{max-width:920px;margin:auto;padding:5vh 5vw 10vh}h1{letter-spacing:.08em;font-size:27px}
p{color:#b9c6d6}label{display:block;margin-top:1em}video{width:100%;max-height:70vh;background:black}
input,textarea,button,select{border-radius:8px;font:inherit;padding:.45em .8em}
textarea,input,select{background:#1c2532;color:#fff;border:1px solid #788599}
textarea{display:block;width:100%}button{color:#101820;background:#87dfd1;border:0;cursor:pointer;margin:1em 0}
select{margin-left:1em}small{display:block;color:#8bdbd2}#err{color:#ffb6a7}
</style>
<main><small>观众研究 · 离线问卷</small><h1>短片观众反馈</h1>
<form id="start">
<p>请使用分配给你的匿名编号。每人只观看一个版本，请独立作答。共 __COUNT__ 个名额。</p>
<label>匿名编号 <input id="viewer" placeholder="V001" required autocomplete="off"></label>
<button>开始观看</button></form>
<section id="screen" hidden><video id="movie" controls playsinline></video>
<p>请确认声音可听，完整观看后再作答。</p></section>
<p role="alert" id="err"></p>
<form id="recall" hidden><h2>回想刚才的短片</h2>
<label>片中发生了什么？<textarea name="story" required></textarea></label>
<label>哪个瞬间改变了事情的发展？<textarea name="turning_point" required></textarea></label>
<label>你认为作品在讨论什么？<textarea name="meaning" required></textarea></label>
<button>继续评分</button></form>
<form id="rating" hidden><h2>观看体验</h2>
<p>每项 1–7 分。1 表示体验很差，4 表示基本成立，7 表示非常出色。</p>
<div id="fields"></div>
<button>保存匿名反馈</button><p>浏览器会下载一个 JSON 文件。请将这个文件交还给组织者，页面不会上传任何内容。</p></form>
</main>
<script>
const plan=__PLAN__, el=id=>document.getElementById(id);
let viewer_id,video_id,responses;
const rating_id=Array.from(crypto.getRandomValues(new Uint8Array(16)),x=>x.toString(16).padStart(2,'0')).join('');
el('start').onsubmit=e=>{
  e.preventDefault();
  viewer_id=el('viewer').value.trim().toUpperCase();
  video_id=plan.assignments[viewer_id];
  if(!video_id){el('err').textContent='请核对分配给你的匿名编号。';return}
  el('err').textContent='';el('start').hidden=true;el('screen').hidden=false;
  el('movie').src=video_id+'.mp4';
};
el('movie').onerror=()=>el('err').textContent='影片无法播放。请确认已解压完整文件夹，并联系组织者。';
el('movie').onended=()=>{if(!responses)el('recall').hidden=false};
el('recall').onsubmit=e=>{
  e.preventDefault();
  const answers=Object.fromEntries(new FormData(e.target));
  if(Object.values(answers).some(x=>!x.trim())){el('err').textContent='请回答全部问题。';return}
  responses=answers;el('err').textContent='';el('recall').hidden=true;
  el('rating').hidden=false;
};
for(const [name,title] of Object.entries({overall:'整体体验',story:'叙事',visual:'画面',sound:'声音',coherence:'视听配合'})){
  const label=document.createElement('label'), select=document.createElement('select');
  label.textContent=title;select.name=name;select.required=true;
  select.add(new Option('请选择',''));
  for(let n=1;n<=7;n++)select.add(new Option(n,n));
  label.append(select);el('fields').append(label);
}
el('rating').onsubmit=e=>{
  e.preventDefault();
  const scores=Object.fromEntries([...new FormData(e.target)].map(([k,v])=>[k,Number(v)]));
  const data={viewer_id,video_id,rating_id,blind_sha256:plan.hashes[video_id],responses,scores};
  const link=document.createElement('a');
  link.href=URL.createObjectURL(new Blob([JSON.stringify(data,null,2)],{type:'application/json'}));
  link.download='feedback-'+viewer_id+'.json';link.click();
  setTimeout(()=>URL.revokeObjectURL(link.href),60000);
};
</script></html>
"""
