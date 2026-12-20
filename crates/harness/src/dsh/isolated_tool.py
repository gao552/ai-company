"""Trusted tool adapter, executed only inside a disposable, networkless Linux container."""
import base64
import json
import os
import pathlib
import subprocess
import sys

ROOT = pathlib.Path("/work")
LIMIT = 48000
READ_PAGE = 6000
LIST_PAGE = 60
MAX_ENTRIES = 160
MAX_IMAGE = 6 * 1024 * 1024


def path_for(value, *, write=False):
    if not isinstance(value, str) or not value or "\0" in value:
        raise ValueError("invalid workspace path")
    path = (ROOT / value).resolve()
    rel = path.relative_to(ROOT)
    if write and (not rel.parts or rel.parts[0] in {"_inputs", "_shared"}):
        raise ValueError("protected input or workspace root")
    return path


def shell(cmd, seconds):
    if not isinstance(cmd, str) or not cmd.strip():
        raise ValueError("empty command")
    with open("/tmp/tool-output", "w+b") as out:
        try:
            code = subprocess.run(
                ["/bin/bash", "--noprofile", "--norc", "-c", cmd],
                cwd=ROOT, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT,
                timeout=max(1, min(600, int(seconds))),
            ).returncode
        except subprocess.TimeoutExpired:
            return {"error": "command timeout"}
        out.seek(0)
        data = out.read(LIMIT + 1)
        return {"exit": code, "output": data[:LIMIT].decode("utf-8", "replace"),
                "truncated": len(data) > LIMIT}


def page_window(msg, default, maximum):
    offset = max(0, int(msg.get("offset", 0)))
    limit = msg.get("limit", default)
    if type(limit) is not int or limit < 1:
        raise ValueError("limit must be a positive integer")
    return offset, min(limit, maximum)


def process(msg):
    tool = msg["tool"]
    if tool == "shell":
        return shell(msg.get("command"), msg.get("timeout", 180))
    if tool == "list":
        folder = path_for(msg.get("path", "."))
        offset, limit = page_window(msg, LIST_PAGE, MAX_ENTRIES)
        names = sorted(e.name + ("/" if e.is_dir() else "") for e in folder.iterdir())
        end = offset + limit
        return {"entries": names[offset:end], "total": len(names),
                "next_offset": end if end < len(names) else None}
    if tool in ("read", "read_image"):
        path = path_for(msg["path"])
        if not path.is_file():
            raise ValueError("not a file")
        if tool == "read_image":
            if path.stat().st_size > MAX_IMAGE:
                raise ValueError("image exceeds 6 MiB, supply a smaller preview")
            raw = path.read_bytes()
            if raw.startswith(b"\x89PNG\r\n\x1a\n"):
                mime = "image/png"
            elif raw.startswith(b"\xff\xd8\xff"):
                mime = "image/jpeg"
            else:
                raise ValueError("use a PNG or JPEG image")
            return {"mime": mime, "image": base64.b64encode(raw).decode("ascii")}
        offset, limit = page_window(msg, READ_PAGE, LIMIT)
        with path.open("r", encoding="utf-8-sig", errors="replace") as source:
            remaining = offset
            while remaining > 0:
                skip = source.read(min(remaining, LIMIT))
                if not skip:
                    break
                remaining -= len(skip)
            body = source.read(limit + 1)
        return {"text": body[:limit], "next_offset": offset + limit if len(body) > limit else None}
    if tool == "write":
        path = path_for(msg["path"], write=True)
        text = msg["content"]
        if not isinstance(text, str):
            raise ValueError("content must be text")
        path.parent.mkdir(exist_ok=True, parents=True)
        with path.open("a" if msg.get("append") is True else "w", encoding="utf-8") as handle:
            handle.write(text)
        return {"bytes": path.stat().st_size}
    if tool == "edit":
        path = path_for(msg["path"], write=True)
        if not path.is_file() or path.stat().st_size > 8 * 1024 * 1024:
            raise ValueError("invalid edit target")
        body = path.read_text(encoding="utf-8")
        old, new = msg["old"], msg["new"]
        if not isinstance(old, str) or not old or body.count(old) != 1 or not isinstance(new, str):
            raise ValueError("expected exactly one matching passage")
        path.write_text(body.replace(old, new, 1), encoding="utf-8")
        return {"bytes": path.stat().st_size}
    raise ValueError("unsupported tool")


if __name__ == "__main__":
    try:
        answer = process(json.load(sys.stdin))
    except (OSError, KeyError, TypeError, ValueError, OverflowError, RuntimeError) as err:
        answer = {"error": str(err)[:512]}
    print(json.dumps(answer, ensure_ascii=False))
