"""Trusted adapter. Run with -I -B inside the job's read-only, offline container."""
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
from pathlib import Path

MAX_FILES = 32768
MAX_BYTES = 512 << 20
MAX_METADATA = 32 << 20
OID = re.compile(r"[a-f0-9]{40}")
BLOCKED = {".git", "_shared", "_inputs", "_tmp"}
DEV = re.compile(r"(con|prn|aux|nul|com[0-9¹²³]|lpt[0-9¹²³]|conin\$|conout\$)(?:\..*)?", re.I)


def require(ok):
    if not ok:
        raise ValueError("invalid Git export")


def component(name):
    require(name and len(name.encode()) <= 255 and not name.endswith((" ", ".")))
    require(not any(c in '/\\:*?"<>|' or ord(c) < 32 for c in name))
    require(name.casefold() not in BLOCKED and not DEV.fullmatch(name))
    # Reject DOS short aliases for hidden or mounted directories.
    require("~" not in name)


def directory(path):
    require(stat.S_ISDIR(path.lstat().st_mode))
    return path


def prepare(repo):
    source = directory(Path("/work"))
    if repo != ".":
        for part in repo.split("/"):
            component(part)
            source = directory(source / part)
    git = directory(source / ".git")
    objects = directory(git / "objects")
    require(not os.path.lexists(git / "commondir"))
    if os.path.lexists(objects / "info"):
        info = directory(objects / "info")
        for name in ("alternates", "http-alternates"):
            require(not os.path.lexists(info / name))

    # Never point git at the original repository. In particular, no repository
    # config, refs, hooks, replacement refs, alternates or filters are copied.
    bare = Path("/tmp/verified.git")
    bare.mkdir()
    (bare / "HEAD").write_text("ref: refs/heads/export\n")
    (bare / "refs").mkdir()
    dest = bare / "objects"
    dest.mkdir()
    count = total = 0
    for group in objects.iterdir():
        loose = bool(re.fullmatch(r"[a-f0-9]{2}", group.name))
        if not loose and group.name != "pack":
            continue
        directory(group)
        target = dest / group.name
        target.mkdir()
        for obj in group.iterdir():
            pattern = r"[a-f0-9]{38}" if loose else r"pack-[a-f0-9]{40}\.(?:pack|idx)"
            if not re.fullmatch(pattern, obj.name):
                continue
            attrs = obj.lstat()
            require(stat.S_ISREG(attrs.st_mode) and attrs.st_nlink == 1)
            count += 1
            total += attrs.st_size
            require(count <= 65536 and total <= MAX_BYTES)
            with obj.open("rb") as src, (target / obj.name).open("xb") as dst:
                shutil.copyfileobj(src, dst, length=1 << 20)
                require(dst.tell() == attrs.st_size)
    return bare


class Export:
    def __init__(self, proc):
        self.proc = proc
        self.files = {}
        self.size = self.meta = 0

    def read(self, oid, kind, path=None):
        require(OID.fullmatch(oid))
        self.proc.stdin.write(oid.encode() + b"\n")
        self.proc.stdin.flush()
        reply = self.proc.stdout.readline(128)
        fields = reply.rstrip(b"\n").split(b" ")
        require(len(fields) == 3 and fields[:2] == [oid.encode(), kind] and fields[2].isdigit())
        size = int(fields[2])
        if kind == b"blob":
            self.size += size
            require(self.size <= MAX_BYTES and len(self.files) < MAX_FILES)
        else:
            self.meta += size
            require(self.meta <= MAX_METADATA)
        # Git's advertised object name alone is not proof of its content.
        raw = hashlib.sha1(kind + b" " + str(size).encode() + b"\0")
        blob = hashlib.sha256()
        buf = bytearray()
        out = (Path("/export") / path).open("xb") if path else None
        try:
            left = size
            while left:
                part = self.proc.stdout.read(min(1 << 20, left))
                require(part)
                left -= len(part)
                raw.update(part)
                if out:
                    blob.update(part)
                    out.write(part)
                else:
                    buf.extend(part)
            require(self.proc.stdout.read(1) == b"\n" and raw.hexdigest() == oid)
        finally:
            if out:
                out.close()
        if path:
            self.files[path] = (size, blob.digest())
        return bytes(buf)

    def tree(self, oid, prefix="", depth=0):
        require(depth <= 64)
        data = self.read(oid, b"tree")
        require(data)
        index, previous, seen = 0, b"", set()
        while index < len(data):
            space = data.index(b" ", index)
            end = data.index(b"\0", space + 1)
            mode = data[index:space]
            name = data[space + 1:end]
            require(mode in (b"40000", b"100644", b"100755") and end + 21 <= len(data))
            sortkey = name + (b"/" if mode == b"40000" else b"")
            require(previous < sortkey)
            previous = sortkey
            text = name.decode("utf-8")
            component(text)
            require(text.casefold() not in seen)
            seen.add(text.casefold())
            path = prefix + text
            require(len(path.encode()) <= 512)
            child = data[end + 1:end + 21].hex()
            index = end + 21
            if mode == b"40000":
                (Path("/export") / path).mkdir()
                self.tree(child, path + "/", depth + 1)
            else:
                self.read(child, b"blob", path)

    def finish(self, commit):
        data = self.read(commit, b"commit")
        headers, split, _ = data.partition(b"\n\n")
        lines = headers.split(b"\n")
        require(split and re.fullmatch(b"tree [a-f0-9]{40}", lines[0]))
        require(sum(line.startswith(b"tree ") for line in lines) == 1)
        for field in (b"author ", b"committer "):
            require(sum(line.startswith(field) for line in lines) == 1)
        self.tree(lines[0][5:].decode("ascii"))
        require(self.files)
        receipt = hashlib.sha256()
        for name, (size, digest) in sorted(self.files.items()):
            receipt.update(name.encode() + b"\0" + size.to_bytes(8, "big") + digest)
        return {"commit": commit, "files": len(self.files), "bytes": self.size, "digest": receipt.hexdigest()}


def main():
    request = json.load(sys.stdin)
    require(os.geteuid() == 65534 and not any(directory(Path("/export")).iterdir()))
    require(set(os.listdir("/sys/class/net")) <= {"lo"})
    bare = prepare(request["repo"])
    with subprocess.Popen(
        ["/usr/bin/git", "--no-replace-objects", "--git-dir=" + str(bare), "cat-file", "--batch"],
        cwd="/tmp", stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        env={"HOME": "/tmp", "PATH": "/usr/bin:/bin", "LANG": "C", "GIT_NO_LAZY_FETCH": "1",
             "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_TERMINAL_PROMPT": "0"},
    ) as proc:
        try:
            result = Export(proc).finish(request["commit"])
            proc.stdin.close()
            require(proc.stdout.read(1) == b"" and proc.wait() == 0)
        finally:
            if proc.poll() is None:
                proc.kill()
    print(json.dumps(result))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        sys.exit(1)
