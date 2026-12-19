"""Build bounded, labelled meeting previews from uploaded bytes on this host."""
import base64
import io
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

MAX_ORIGINAL = 64 * 1024 * 1024
MAX_TEXT = 16_000
MAX_IMAGES = 12
VIDEO = {".m4s": "mov", ".mp4": "mov", ".mov": "mov", ".m4v": "mov",
         ".mkv": "matroska", ".webm": "matroska", ".avi": "avi"}


def encode(raw):
    return base64.b64encode(raw).decode("ascii")


def picture(raw, label):
    from PIL import Image, ImageOps
    with Image.open(io.BytesIO(raw), formats=["JPEG", "PNG", "WEBP", "GIF", "BMP"]) as source:
        if source.width * source.height > 40_000_000:
            raise ValueError("图片超过 4000 万像素")
        source.thumbnail((1024, 1024))
        im = ImageOps.exif_transpose(source).convert("RGB")
        for quality in (85, 70, 50, 35):
            buf = io.BytesIO()
            im.save(buf, "JPEG", quality=quality)
            if buf.tell() <= 260_000:
                return {"label": label, "jpeg": encode(buf.getvalue())}
    raise ValueError("无法缩小图片，请降低分辨率")


def decoder(root):
    tools = root / ".tools" / "meeting-media" / "imageio_ffmpeg" / "binaries"
    exe = os.getenv("LAB_FFMPEG") or shutil.which("ffmpeg") or next(tools.glob("ffmpeg*.exe"), None)
    if not exe:
        raise ValueError("视频抽帧需要 FFmpeg，请配置 LAB_FFMPEG")
    return str(exe)


def frames(raw, fmt, root, times):
    exe = decoder(root)
    with tempfile.TemporaryDirectory(prefix="meeting-", dir=root) as folder:
        source = Path(folder) / "upload"
        source.write_bytes(raw)
        # Force the container demuxer. Never accept URLs, playlists or client paths.
        def decode(*args):
            return subprocess.run([exe, "-hide_banner", "-nostdin", "-protocol_whitelist", "file,pipe",
                                   "-f", fmt, "-threads", "2", *args], capture_output=True, timeout=20,
                                  creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))

        probe = decode("-i", str(source))
        meta = probe.stderr.decode(errors="replace")
        match = re.search(r"Duration: (\d+):(\d+):([\d.]+)", meta)
        if not match or "Video:" not in meta:
            raise ValueError("视频缺少可读的画面或时长，分段文件需包含初始化信息")
        h, m, s = map(float, match.groups())
        duration = h * 3600 + m * 60 + s
        if times.strip():
            stamps = [float(t.strip()) for t in times.replace("，", ",").split(",")]
            if (len(stamps) > MAX_IMAGES or any(not math.isfinite(t) or t < 0 or t >= duration for t in stamps)):
                raise ValueError(f"请填写最多 {MAX_IMAGES} 个采样秒数，范围为 0 至 {duration:g} 秒以内")
        else:
            n = min(6, max(1, math.floor(duration)))
            stamps = [duration * i / n for i in range(n)]
        previews = []
        for t in stamps:
            result = decode("-loglevel", "error", "-ss", f"{t:.6f}", "-i", str(source),
                            "-map", "0:v:0", "-an", "-sn", "-dn", "-frames:v", "1",
                            "-vf", "scale=1024:1024:force_original_aspect_ratio=decrease",
                            "-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "3", "pipe:1")
            if result.returncode or not result.stdout:
                raise ValueError(f"第 {t:g} 秒抽帧失败，请选择其他时间点或检查视频编码")
            previews.append(picture(result.stdout, f"{t:.3f} 秒 / {duration:g} 秒"))
        return previews


def prepare(name, raw, root, times=""):
    if not 0 < len(raw) <= MAX_ORIGINAL:
        raise ValueError("请选择非空文件，每份最大 64 MiB")
    if (not name.strip() or len(name) > 220 or name in (".", "..")
            or any(c in name for c in "/\\:") or not name.isprintable()):
        raise ValueError("请使用文件名，不要填写路径")
    ext = Path(name).suffix.lower()
    kind, excerpt, previews = "file", "", []
    try:
        if ext in (".txt", ".csv", ".json", ".md", ".tsv", ".log", ".yaml", ".yml", ".srt", ".vtt"):
            kind, excerpt = "text", raw.decode("utf-8-sig")[:MAX_TEXT]
            if not excerpt.strip() or "\0" in excerpt:
                raise ValueError("文件没有可读文字")
        elif ext in (".jpeg", ".jpg", ".png", ".webp", ".gif", ".bmp"):
            kind, previews = "image", [picture(raw, "首帧" if ext == ".gif" else "图片")]
        elif ext in VIDEO:
            kind, previews = "video", frames(raw, VIDEO[ext], root, times)
        elif ext == ".pdf":
            from pypdf import PdfReader
            kind = "document"
            pdf = PdfReader(io.BytesIO(raw))
            for i, page in enumerate(pdf.pages[:12], 1):
                text = page.extract_text() or ""
                if text.strip():
                    excerpt += f"第 {i} 页\n{text}\n"
                if len(excerpt) >= MAX_TEXT:
                    break
            excerpt = excerpt.replace("\0", "")[:MAX_TEXT]
        elif ext in (".wav", ".mp3", ".aac", ".flac", ".m4a", ".ogg"):
            kind = "audio"
    except ImportError as exc:
        raise ValueError("本机缺少预览组件 " + exc.name) from None
    except UnicodeDecodeError:
        raise ValueError("请将文本另存为 UTF-8") from None
    except subprocess.TimeoutExpired:
        raise ValueError("视频抽帧超时，请缩短视频") from None
    except ValueError:
        raise
    except Exception:
        raise ValueError("文件预览失败，请检查文件格式及本机预览组件") from None
    return dict(name=name, content=encode(raw), kind=kind, excerpt=excerpt, previews=previews)


def select_materials(ids, available):
    if not isinstance(ids, list) or len(ids) > 8 or not all(isinstance(i, str) for i in ids):
        raise ValueError("每轮最多共享 8 份资料")
    by_id = {m["id"]: m for m in available}
    if len(set(ids)) != len(ids) or not set(ids) <= by_id.keys():
        raise ValueError("附件重复或不存在，请重新选择")
    items = [by_id[i] for i in ids]
    if sum(len(m["labels"]) for m in items) > MAX_IMAGES or sum(m["chars"] for m in items) > MAX_TEXT:
        raise ValueError("每轮最多 12 张预览图、16000 字节选，请分轮分享或减少采样点")
    return items
