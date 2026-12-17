"""Container-only transport. This file is embedded in the Rust binary."""
import json
import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import tempfile

signal.alarm(29)
request = json.load(sys.stdin)
for name, content in request["files"].items():
    target = Path(name)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(content.encode())

cmd = ["/bin/sh", "-c"] if request["tool"] == "shell" else ["python3", "-B", "-c"]
with tempfile.TemporaryFile() as log:
    proc = subprocess.Popen(cmd + [request["command"]], stdin=subprocess.DEVNULL,
                            stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    try:
        code = proc.wait(timeout=25)
    except subprocess.TimeoutExpired:
        code = 124
    finally:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    log.seek(0)
    output = log.read(32769)

files = {}
size = 0
for root, dirs, names in os.walk(".", followlinks=False):
    for name in names:
        path = Path(root) / name
        if not stat.S_ISREG(path.lstat().st_mode):
            continue
        with path.open("rb") as f:
            data = f.read(2097153)
        size += len(data)
        if size > 2097152 or len(files) >= 128:
            raise ValueError("workspace quota exceeded")
        files[str(path)] = data.decode("utf-8")
json.dump(dict(files=files, exit=code, output=output[:32768].decode(errors="replace"),
               truncated=len(output) > 32768), sys.stdout, ensure_ascii=False)
