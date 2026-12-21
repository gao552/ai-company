"""One private loopback embedding worker per running company server."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import sysconfig
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.request import urlopen


REVISION = "75c43b069aac4d136ba6bc1122f995fedcfd2781"
BASE = f"https://huggingface.co/Xenova/bge-small-zh-v1.5/resolve/{REVISION}/"
CACHE = Path(os.environ.get("LOCALAPPDATA") or os.environ.get("XDG_CACHE_HOME")
             or Path.home() / ".cache") / "ai-company" / "embedding"
installer = None


def stop_with_parent():
    # Works during the first download and on Windows TerminateProcess, too.
    if os.name == "nt":
        # Reading stdin during DLL initialization can block NumPy on Windows.
        # Watch the server itself, even if a virtualenv launcher sits between us.
        import ctypes
        kernel = ctypes.windll.kernel32
        kernel.OpenProcess.restype = ctypes.c_void_p
        parent = kernel.OpenProcess(0x00100000, False, int(sys.argv[2]))  # SYNCHRONIZE
        if parent:
            kernel.WaitForSingleObject(ctypes.c_void_p(parent), 0xFFFFFFFF)
    else:
        os.read(sys.stdin.fileno(), 1)
    active = installer
    if active is not None:
        active.kill()
    os._exit(0)


def dependency(module, requirement, *options):
    global installer
    if importlib.util.find_spec(module):
        return
    target = CACHE / f"{sys.implementation.cache_tag}-{sysconfig.get_platform()}" / module
    if not target.is_dir():
        target.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=target.parent) as tmp:
            stage = Path(tmp) / "packages"
            installer = subprocess.Popen(
                [sys.executable, "-I", "-m", "pip", "install", "--disable-pip-version-check",
                 "--only-binary=:all:", "--no-input", "--quiet", "--target", str(stage),
                 *options, requirement],
                stdin=subprocess.DEVNULL, stdout=sys.stderr,
            )
            if installer.wait():
                raise RuntimeError(f"could not prepare {module}")
            installer = None
            try:
                stage.rename(target)
            except OSError:
                if not target.is_dir():
                    raise
    sys.path.insert(0, str(target))


def asset(name, size, digest):
    path = CACHE / REVISION / Path(name).name
    if path.is_file() and path.stat().st_size == size and hashlib.sha256(path.read_bytes()).hexdigest() == digest:
        return path
    with urlopen(BASE + name, timeout=60) as response:
        data = response.read(size + 1)
    if len(data) != size or hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"invalid model file: {name}")
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        download = Path(tmp) / path.name
        download.write_bytes(data)
        download.replace(path)
    return path


def encoder():
    dependency("tokenizers", "tokenizers==0.21.4", "--no-deps")
    dependency("onnxruntime", "onnxruntime>=1.20,<2")
    import numpy as np
    import onnxruntime as ort
    from tokenizers import Tokenizer

    tokenizer = Tokenizer.from_file(str(asset("tokenizer.json", 439125,
        "48cea5d44424912a6fd1ea647bf4fe50b55ab8b1e5879c3275f80e339e8fae26")))
    tokenizer.enable_truncation(max_length=512)
    tokenizer.enable_padding()
    options = ort.SessionOptions()
    options.intra_op_num_threads = 2
    session = ort.InferenceSession(str(asset("onnx/model_quantized.onnx", 24010842,
        "15b717c382bcb518ba457b93ea6850ede7f4f1cd8937454aa06972366cd19bcc")),
        options, providers=["CPUExecutionProvider"])

    def embed(texts):
        encodings = tokenizer.encode_batch(texts)
        inputs = {
            "input_ids": np.array([e.ids for e in encodings], dtype=np.int64),
            "attention_mask": np.array([e.attention_mask for e in encodings], dtype=np.int64),
            "token_type_ids": np.array([e.type_ids for e in encodings], dtype=np.int64),
        }
        # BGE uses the first token. The index normalizes all providers' vectors.
        return session.run(["last_hidden_state"], inputs)[0][:, 0, :].tolist()

    return embed


def serve(model):
    key = secrets.token_urlsafe(32)
    embed = encoder()

    class Handler(BaseHTTPRequestHandler):
        timeout = 10

        def log_message(self, *args):
            pass

        def do_POST(self):
            if self.path != "/v1/embeddings" or self.headers.get("Authorization") != f"Bearer {key}":
                return self.send_error(403)
            size = int(self.headers["Content-Length"])
            if not 0 < size <= 65536:
                return self.send_error(413)
            request = json.loads(self.rfile.read(size))
            if request["model"] != model:
                return self.send_error(400)
            rows = embed(request["input"])
            body = json.dumps({"data": [{"index": i, "embedding": v} for i, v in enumerate(rows)]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        print(json.dumps([server.server_port, key]), flush=True)
        server.serve_forever()


if __name__ == "__main__":
    threading.Thread(target=stop_with_parent, daemon=True).start()
    serve(sys.argv[1])
