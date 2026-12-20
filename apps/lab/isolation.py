"""A trusted, per-company recovery policy. It is never sourced from an employee directory."""
import json
import os
from pathlib import Path
import re
import shutil
import sys


def recovery_policy(company):
    if not company:
        return None
    state = company / "state"
    config = state / "execution_isolation.json"
    if not config.exists():
        if os.environ.get("AI_COMPANY_REQUIRE_ISOLATION") == "1":
            raise RuntimeError("公司尚无经验证的隔离配置，拒绝启动")
        return None
    if config.is_symlink() or not config.is_file() or config.resolve() != config.absolute():
        raise RuntimeError("隔离配置不可用")
    value = json.loads(config.read_text(encoding="utf-8-sig"))
    if (not isinstance(value, dict) or set(value) != {"version", "epoch", "image"}
            or value["version"] != 1
            or not isinstance(value["epoch"], str)
            or not re.fullmatch(r"[A-Za-z0-9_-]{1,64}", value["epoch"])
            or not isinstance(value["image"], str)
            or not re.fullmatch(r"sha256:[a-f0-9]{64}", value["image"])):
        raise RuntimeError("无效的恢复代号或隔离镜像")
    return value


def company_codex_home(env):
    """Return only an explicitly configured, independent Codex home."""
    home = Path(env.get("RUNTIME_CODEX_HOME") or "")
    if not home.is_absolute():
        return None
    try:
        home = home.resolve(strict=True)
        config = home / "config.toml"
        if (home.is_relative_to((Path.home() / ".codex").resolve()) or not config.is_file()
                or config.resolve(strict=True) != config):
            return None
    except (OSError, RuntimeError, ValueError):
        return None
    return home


def verify_isolation(policy, backend, proof):
    required = ("isolation_enforced", "cross_employee_read_denied", "cross_employee_write_denied",
                "input_read_only", "control_plane_canary_hidden", "child_checked",
                "host_environment_filtered", "review_read_only", "workspace_write_ok")
    if backend == "codex":
        required += ("isolated_dynamic_tools",)
    if (not isinstance(proof, dict) or proof.get("backend") != backend
            or any(proof.get(k) is not True for k in required)
            or proof.get("execution") != "disposable-container" or proof.get("network") != "none"
            or proof.get("native_tools") is not False or proof.get("image") != policy["image"]):
        raise RuntimeError(f"{backend} 缺少有效的容器隔离证明，拒绝使用")


def configure_isolation(policy, project, env, harness, bindings):
    if policy is None:
        return
    if harness not in ("dsh", "codex") or any(v not in ("dsh", "codex") for v in bindings.values()):
        raise RuntimeError("容器隔离模式只支持 DSH 和 Codex")
    home = company_codex_home(env)
    if (harness == "codex" or "codex" in bindings.values()) and not home:
        raise RuntimeError("容器隔离模式需要独立的 RUNTIME_CODEX_HOME 和 config.toml")
    exe = shutil.which("docker")
    if not exe or not Path(exe).is_absolute():
        raise RuntimeError("隔离模式需要本机容器执行器")
    root = project / "isolated" / policy["epoch"]
    if root.resolve() != root.absolute():
        raise RuntimeError("隔离工作区路径无效")
    root.mkdir(parents=True, exist_ok=True)
    # Keep the host-owned employee router. Never inherit the user's CLI profile.
    env.pop("CODEX_HOME", None)
    if home:
        env["RUNTIME_CODEX_HOME"] = str(home)
    else:
        env.pop("RUNTIME_CODEX_HOME", None)
    env.pop("AI_COMPANY_TOOLS_ROOT", None)
    env.pop("RUNTIME_SANDBOX_PREFLIGHT", None)
    env.update(
        RUNTIME_DSH_PERMISSION_MODE="workspace-write",
        RUNTIME_DSH_WORKSPACE_ROOT=str(root),
        RUNTIME_WORKSPACE_ROOT=str(root),
        RUNTIME_SANDBOX_IMAGE=policy["image"],
        AI_COMPANY_REQUIRE_ISOLATION="1",
        AI_COMPANY_EXECUTION_EPOCH=policy["epoch"],
        AI_COMPANY_EXEC_IMAGE=policy["image"],
        AI_COMPANY_DOCKER_CLI=str(Path(exe).resolve()),
        AI_COMPANY_USAGE_PYTHON=str(Path(sys.executable).resolve()),
    )
