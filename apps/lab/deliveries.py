"""Owner access to immutable submissions. Never read a team's live workspace."""
import hashlib
import io
import json
import re
import shutil
import tempfile
import zipfile
from pathlib import Path, PureWindowsPath
from uuid import UUID


def checked_path(value):
    if not isinstance(value, str) or not value or any(
            not part or part in (".", "..") or part.endswith((" ", "."))
            or re.search(r'[\\:<>|"?*\x00-\x1f]', part)
            or PureWindowsPath(part).is_reserved()
            for part in value.split("/")):
        raise ValueError("交付文件路径无效")
    return value


def local(root, *components):
    path = root.resolve()
    for part in components:
        child = path / checked_path(part)
        if child.is_symlink() or child.resolve() != child or child.resolve().parent != path:
            raise ValueError("禁止重定向交付目录")
        path = child
    return path


def label(key):
    try:
        return checked_path(key)
    except ValueError:
        return "item-" + hashlib.sha256(key.encode()).hexdigest()[:12]


def directory_digest(entries):
    # Same canonical root as ArtifactStore::compute_root_sha256.
    h = hashlib.sha256()
    for e in sorted(entries, key=lambda v: v["path"]):
        h.update(f"{e['path']}\0{e['size_bytes']}\0{e['sha256']}\n".encode())
    return h.hexdigest()


def selection(lab, body):
    if not lab.project_dir or lab.phase != "running":
        raise ValueError("请先打开有交付记录的项目")
    task, version = UUID(body["task"]), int(body["version"])
    if not 1 <= version <= 2147483647:
        raise ValueError("交付版本无效")
    row = lab.query(lab.scoped(f"""SELECT coalesce((SELECT to_jsonb(s) ||
        jsonb_build_object('checks',submission_checks(s.task_id,s.version))
        FROM scoped_submissions s WHERE s.task_id='{task}' AND s.version={version}), 'null'::jsonb)"""))
    if not row:
        raise ValueError("找不到本项目中的指定交付版本")
    return Delivery(lab.project_dir, row)


class Delivery:
    def __init__(self, root, row):
        self.root, self.row = root, row
        self.files, self.inline, self.groups = {}, {}, []
        self._names, self._parents = set(), set()
        for key, value in sorted(row["outputs"].items()):
            if not isinstance(value, dict):
                if type(value) not in (int, str):
                    raise ValueError("未知的交付格式")
                raw = str(value).encode()
                path = label(key)
                if isinstance(value, str) and re.match(r"\s*<svg\b", value) and not path.lower().endswith(".svg"):
                    path = re.sub(r"_svg$", "", path, flags=re.I) + ".svg"
                self.add(path, len(raw), hashlib.sha256(raw).hexdigest(), key)
                self.inline[path] = raw
                continue
            snap = row["snapshots"].get(key)
            if not snap:
                raise ValueError("此引用缺少已固定的文件版本，不能使用当前工作区替代")
            if snap.get("ref_type") == "artifact":
                entries = [snap]
                kind, digest = "artifact", snap["sha256"]
            elif snap.get("ref_type") == "manifest":
                manifest_id = snap["manifest_id"]
                if not re.fullmatch(r"mf_[a-f0-9]{24}", manifest_id):
                    raise ValueError("目录清单标识无效")
                path = local(root, "artifacts", "manifests", manifest_id + ".json")
                manifest = json.loads(path.read_text(encoding="utf-8"))
                entries = manifest["entries"]
                kind, digest = "manifest", directory_digest(entries)
                if (manifest["manifest_id"] != manifest_id or digest != snap["root_sha256"]
                        or manifest["root_sha256"] != digest or len(entries) != snap["file_count"]
                        or sum(e["size_bytes"] for e in entries) != snap["total_bytes"]):
                    raise ValueError("交付清单与提交记录不符")
            else:
                raise ValueError("没有可用的文件快照")
            self.groups.append(dict(key=key, kind=kind, digest=digest, commit=value.get("commit")))
            prefix = label(key) + "/" if len(row["outputs"]) > 1 else ""
            for e in entries:
                self.add(prefix + checked_path(e["path"]), e["size_bytes"], e["sha256"], key)

    def add(self, path, size, digest, key):
        checked_path(path)
        if not re.fullmatch("[0-9a-f]{64}", digest) or type(size) is not int or size < 0:
            raise ValueError("交付文件摘要无效")
        folded = path.casefold()
        parts = folded.split("/")
        parents = {"/".join(parts[:i]) for i in range(1, len(parts))}
        if folded in self._names or folded in self._parents or parents & self._names:
            raise ValueError("交付路径重复或存在文件和目录同名")
        self._names.add(folded)
        self._parents.update(parents)
        self.files[path] = dict(path=path, size=size, sha256=digest, key=key)

    def index(self, previous=None):
        changes = {}
        if previous:
            for path in self.files.keys() | previous.files.keys():
                if path not in previous.files:
                    changes[path] = "added"
                elif path not in self.files:
                    changes[path] = "deleted"
                elif self.files[path]["sha256"] != previous.files[path]["sha256"]:
                    changes[path] = "modified"
        return dict(task=self.row["task_id"], version=self.row["version"], sha256=self.row["sha256"],
                    files=[self.files[p] for p in sorted(self.files)], groups=self.groups,
                    changes=changes, checks=self.row["checks"])

    def copy(self, path, target):
        if path not in self.files:
            raise ValueError("文件不属于此次交付")
        entry = self.files[path]
        sha = entry["sha256"]
        source = (io.BytesIO(self.inline[path]) if path in self.inline else
                  local(self.root, "artifacts", "blobs", sha[:2], sha).open("rb"))
        h, size = hashlib.sha256(), 0
        with source:
            while chunk := source.read(1024 * 1024):
                size += len(chunk)
                if size > entry["size"]:
                    raise ValueError("交付文件大小不符")
                h.update(chunk)
                target.write(chunk)
        if size != entry["size"] or h.hexdigest() != sha:
            raise ValueError("交付文件校验失败，禁止使用损坏的版本")

    def download(self, path=None):
        # Spool to disk before sending headers. Never send partially verified bytes.
        stream = tempfile.SpooledTemporaryFile(max_size=2**20, dir=local(self.root, "cache", "tmp"))
        try:
            if path is not None:
                self.copy(path, stream)
            else:
                with zipfile.ZipFile(stream, "w", allowZip64=True) as archive:
                    for name in sorted(self.files):
                        with archive.open(name, "w", force_zip64=True) as dst:
                            self.copy(name, dst)
            stream.seek(0)
            return stream
        except Exception:
            stream.close()
            raise

    def checkout(self):
        # A new copy per verification. No command is accepted by the web service.
        dest = local(self.root, "releases", "checks")
        dest.mkdir(exist_ok=True, parents=True)
        folder = Path(tempfile.mkdtemp(dir=dest, prefix=f"{self.row['task_id']}-v{self.row['version']}-"))
        try:
            for name in self.files:
                target = folder / name
                target.parent.mkdir(parents=True, exist_ok=True)
                with target.open("xb") as f:
                    self.copy(name, f)
            return dict(path=str(folder), sha256=self.row["sha256"], count=len(self.files))
        except Exception:
            shutil.rmtree(folder)
            raise
