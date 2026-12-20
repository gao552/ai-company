"""Render one authorized film stage in a disposable, offline container.

Only the expected input bytes cross stdin. No host directory is mounted.
The caller supplies a fresh directory for each attempt.
"""

import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import stat
import subprocess
import threading
import time
import uuid


IMAGE = "sha256:c3d0fa9a63ec72b4313097c07b27f0ebf3341696564325fe9c5d0eedccaa0179"
_MIB = 1024 * 1024
# Filename, maximum output size, wall-clock budget in seconds.
_STAGES = {
    "visual": ("visual.mp4", 128 * _MIB, 600),
    "audio": ("audio.wav", 6 * _MIB, 180),
    "mux": ("film.mp4", 144 * _MIB, 90),
}
_MIX = {"gain_db": (-60, 12), "delay_ms": (-5000, 5000), "fade_in": (0, 15), "fade_out": (0, 15)}

# This entire program runs inside Docker. The script under test has no host
# file descriptors. Reserve stdout for the finished file and bound it again
# on the host independently of anything the container reports.
_RENDER = r"""
import json, os, runpy, shutil, subprocess, sys, wave

out = os.fdopen(os.dup(1), 'wb')
os.dup2(2, 1)
mode = sys.argv[1]
ff = ['/usr/bin/ffmpeg', '-nostdin', '-v', 'error', '-filter_threads', '1']
sr, samples = 48000, 1440000

def check_movie(path, with_audio):
    args = ['/usr/bin/ffprobe', '-v', 'error', '-of', 'json', '-show_entries',
            'stream=codec_type,codec_name,width,height,avg_frame_rate,nb_frames,duration,sample_rate,channels',
            '-f', 'mov', path]
    streams = json.loads(subprocess.check_output(args))['streams']
    if len(streams) != 1 + int(with_audio):
        raise ValueError('unexpected stream count')
    v = streams[0]
    if (v['codec_name'], v['width'], v['height'], v['avg_frame_rate'], v['nb_frames']) != (
            'h264', 960, 540, '24/1', '720') or abs(float(v['duration']) - 30) > 0.001:
        raise ValueError('expected exactly 720 frames at 960x540, 24 fps')
    if with_audio:
        a = streams[1]
        if (a['codec_name'] != 'aac' or a['sample_rate'] != '48000'
                or a['channels'] not in (1, 2) or abs(float(a['duration']) - 30) > 0.025):
            raise ValueError('expected 30 seconds of AAC audio')

def visual(frame):
    from PIL import Image
    args = ff + ['-f', 'rawvideo', '-pix_fmt', 'rgb24', '-s', '960x540', '-r', '24',
                 '-i', 'pipe:0', '-an', '-c:v', 'libx264', '-threads', '2',
                 '-pix_fmt', 'yuv420p', '-preset', 'veryfast', '-crf', '17',
                 '-movflags', '+faststart', 'visual.mp4']
    with subprocess.Popen(args, stdin=subprocess.PIPE) as encoder:
        for i in range(720):
            im = frame(i / 24.0)
            if not isinstance(im, Image.Image) or im.mode != 'RGB' or im.size != (960, 540):
                raise ValueError(f'frame {i} must be an RGB PIL.Image of size 960x540')
            encoder.stdin.write(im.tobytes())
    if encoder.returncode:
        raise RuntimeError('video encode failed')
    check_movie('visual.mp4', False)
    return 'visual.mp4'

def sound(audio):
    import numpy as np
    x = audio(sr)
    if (not isinstance(x, np.ndarray) or x.dtype.kind != 'f'
            or x.shape not in ((samples,), (samples, 2))):
        raise ValueError('audio(48000) must return a float ndarray of shape (1440000,) or (1440000, 2)')
    if not np.isfinite(x).all() or np.max(np.abs(x)) > 1.000001:
        raise ValueError('samples must be finite and within [-1, 1]')
    pcm = np.rint(x.astype(np.float64).clip(-1, 1) * 32767).astype('<i2')
    with wave.open('audio.wav', 'wb') as wav:
        wav.setparams((1 if x.ndim == 1 else 2, 2, sr, samples, 'NONE', 'not compressed'))
        wav.writeframes(pcm.tobytes())
    return 'audio.wav'

def mux():
    n, mix = json.loads(sys.stdin.buffer.readline())
    with open('visual.mp4', 'xb') as v, open('audio.wav', 'xb') as a:
        v.write(sys.stdin.buffer.read(n))
        shutil.copyfileobj(sys.stdin.buffer, a)
    check_movie('visual.mp4', False)
    with wave.open('audio.wav', 'rb') as wav:
        if (wav.getnchannels() not in (1, 2) or wav.getsampwidth() != 2
                or wav.getframerate() != sr or wav.getnframes() != samples):
            raise ValueError('invalid audio input')
    delay = round(mix['delay_ms'] * sr / 1000)
    filters = []
    if delay > 0:
        filters.append(f'adelay={delay}S:all=1')
    elif delay < 0:
        filters += [f'atrim=start_sample={-delay}', 'asetpts=PTS-STARTPTS']
    filters += [f'apad=whole_len={samples}', f'atrim=end_sample={samples}',
                'volume=%.9fdB' % mix['gain_db']]
    if mix['fade_in']:
        filters.append('afade=t=in:st=0:d=%.9f' % mix['fade_in'])
    if mix['fade_out']:
        filters.append('afade=t=out:st=%.9f:d=%.9f' % (30 - mix['fade_out'], mix['fade_out']))
    subprocess.run(ff + ['-f', 'mov', '-i', 'visual.mp4', '-f', 'wav', '-i', 'audio.wav',
                         '-map', '0:v:0', '-map', '1:a:0', '-map_metadata', '-1',
                         '-map_chapters', '-1', '-c:v', 'copy', '-af', ','.join(filters),
                         '-c:a', 'aac', '-b:a', '192k', '-ar', '48000', '-threads', '1',
                         '-movflags', '+faststart', 'film.mp4'], check=True)
    check_movie('film.mp4', True)
    return 'film.mp4'

if mode == 'mux':
    result = mux()
else:
    with open(mode + '.py', 'xb') as f:
        shutil.copyfileobj(sys.stdin.buffer, f)
    module = runpy.run_path(mode + '.py')
    result = visual(module['frame']) if mode == 'visual' else sound(module['audio'])
with open(result, 'rb') as f, out:
    shutil.copyfileobj(f, out)
"""


def _check(path, *, directory=False):
    info = path.lstat()
    if getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT or (
        not stat.S_ISDIR(info.st_mode)
        if directory
        else not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
    ):
        raise ValueError(f"unsafe input path: {path.name}")


def _read(path, limit):
    _check(path)
    with path.open("rb") as stream:
        data = stream.read(limit + 1)
    if not 0 < len(data) <= limit:
        raise ValueError(f"{path.name} must contain 1 to {limit} bytes")
    return data


def _inputs(work, mode):
    if mode != "mux":
        return [_read(work / (mode + ".py"), 2 * _MIB)]
    try:
        options = json.loads(_read(work / "mix.json", 4096))
    except FileNotFoundError:
        options = {}
    if not isinstance(options, dict) or options.keys() - _MIX.keys():
        raise ValueError("invalid mix.json fields")
    mix = dict.fromkeys(_MIX, 0)
    for field, value in options.items():
        lo, hi = _MIX[field]
        if type(value) not in (int, float) or not lo <= value <= hi or not math.isfinite(value):
            raise ValueError(f"{field} must be a number in [{lo}, {hi}]")
        mix[field] = value
    v = _read(work / "visual.mp4", _STAGES["visual"][1])
    a = _read(work / "audio.wav", _STAGES["audio"][1])
    return [(json.dumps([len(v), mix]) + "\n").encode(), v, a]


def _container(mode, inputs, max_size, budget):
    exe = shutil.which("docker.exe" if os.name == "nt" else "docker")
    if not exe:
        raise RuntimeError("local Docker CLI unavailable")
    engine = (
        "npipe:////./pipe/dockerDesktopLinuxEngine"
        if os.name == "nt"
        else "unix:///var/run/docker.sock"
    )
    name = "film-render-" + uuid.uuid4().hex
    # Local engine, pinned image, no registry lookup or inherited CLI configuration.
    docker = [exe, "--host", engine, "--config", str(Path(exe).parent / name)]
    client = dict(
        env={k: os.environ[k] for k in ("SystemRoot", "WINDIR", "SystemDrive") if k in os.environ},
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    args = docker + [
        "run",
        "--rm",
        "--pull=never",
        "--name",
        name,
        "-i",
        "--network=none",
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--user=65534:65534",
        "--pids-limit=64",
        "--cpus=2",
        "--memory=2g",
        "--memory-swap=2g",
        "--ulimit=nofile=256:256",
        "--ulimit=core=0:0",
        "--log-driver=none",
        "--no-healthcheck",
        "--shm-size=32m",
        "--tmpfs=/tmp:rw,nosuid,nodev,noexec,size=512m,mode=1777",
        "--workdir=/tmp",
        "--entrypoint=/usr/bin/env",
        IMAGE,
        "-i",
        "PATH=/usr/bin:/bin",
        "HOME=/tmp",
        "LANG=C.UTF-8",
        "TMPDIR=/tmp",
        "OPENBLAS_NUM_THREADS=1",
        "OMP_NUM_THREADS=1",
        "/usr/bin/timeout",
        "-k",
        "3",
        str(budget),
        "/usr/bin/python3",
        "-IB",
        "-c",
        _RENDER,
        mode,
    ]
    result, errors = bytearray(), bytearray()
    with subprocess.Popen(
        args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **client
    ) as proc:

        def drain(pipe, data, limit):
            while chunk := pipe.read1(65536):
                if len(data) + len(chunk) > limit:
                    proc.kill()
                    return
                data.extend(chunk)

        def feed():
            try:
                with proc.stdin:
                    for block in inputs:
                        proc.stdin.write(block)
            except (OSError, ValueError):
                pass  # An early exit is reported through status and stderr.

        threads = [
            threading.Thread(target=drain, args=(proc.stdout, result, max_size)),
            threading.Thread(target=drain, args=(proc.stderr, errors, _MIB)),
            threading.Thread(target=feed),
        ]
        for thread in threads:
            thread.start()
        try:
            status = proc.wait(timeout=budget + 10)
        finally:
            if proc.poll() is None:
                proc.kill()
            if proc.returncode != 0:
                subprocess.run(
                    docker + ["rm", "-f", name],
                    timeout=15,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    **client,
                )
            for thread in threads:
                thread.join()
    if status:
        diagnostic = errors[-1800:].decode("utf-8", "replace").strip()
        raise RuntimeError(f"render exited {status}: {diagnostic or 'timeout or resource limit'}")
    if mode == "audio":
        valid = result[:4] == b"RIFF" and result[8:12] == b"WAVE" and len(result) in (2880044, 5760044)
    else:
        valid = result[4:8] == b"ftyp"
    if not valid:
        raise RuntimeError("no valid media returned by renderer")
    return result


def run(work: Path, mode: str, *, image: str) -> dict:
    """Render only the requested stage. A positive delay shifts sound later."""
    started = time.monotonic()
    report = {"ok": False, "mode": mode, "error": ""}
    try:
        if image != IMAGE or mode not in _STAGES:
            raise ValueError("expected pinned film image and visual, audio or mux")
        work = Path(os.path.abspath(work))
        for folder in (*reversed(work.parents), work):
            _check(folder, directory=True)
        filename, max_size, budget = _STAGES[mode]
        target = work / filename
        if os.path.lexists(target):
            raise FileExistsError(f"{filename} already exists, use a fresh directory")
        data = _container(mode, _inputs(work, mode), max_size, budget)
        with target.open("xb") as dest:
            dest.write(data)
        report.update(ok=True, file=filename, bytes=len(data), sha256=hashlib.sha256(data).hexdigest())
    except subprocess.TimeoutExpired:
        report["error"] = "render exceeded its time budget"
    except (ValueError, RuntimeError, OSError) as exc:
        report["error"] = str(exc)[:2000]
    report["elapsed_s"] = round(time.monotonic() - started, 3)
    return report
