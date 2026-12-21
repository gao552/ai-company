"""Observe public project signals without retrieving transcripts or running a service."""
import argparse
import json
import os
import time
from http.client import HTTPConnection, HTTPException
from uuid import UUID


def request(port, endpoint, body=None, timeout=20):
    # Use the same loopback session as the lab. Never store or print its token.
    host = f"127.0.0.1:{port}"
    conn = HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request("GET", "/")
        with conn.getresponse() as page:
            token = page.getheader("X-Room")
            if page.status != 200 or not token:
                raise RuntimeError("无法获取测试台会话")
            page.read()
        conn.request("POST", endpoint, json.dumps(body or {}), {
            "Content-Type": "application/json", "Origin": "http://" + host, "X-Room": token})
        with conn.getresponse() as response:
            result = json.load(response)
            if response.status != 200:
                raise RuntimeError(result.get("error", "测试台请求失败"))
            return result
    finally:
        conn.close()


def assistance(port, reply=None):
    return request(port, "/assistance", reply)


def observe(port, watch):
    previous = None
    while True:
        try:
            current = request(port, "/monitor")
        except (OSError, HTTPException, RuntimeError, ValueError):
            if not watch:
                raise
            current = {"unreachable": True, "notice": "测试台或服务不可达，正在等待恢复"}
        if current != previous:
            print(json.dumps(current, ensure_ascii=False), flush=True)
            previous = current
        if not watch:
            return
        time.sleep(3)


def main():
    parser = argparse.ArgumentParser(description="查看项目异常、等待、审批和求助，或在本人确认后答复。")
    parser.add_argument("--port", type=int, default=int(os.environ.get("LAB_PORT", "8765")))
    commands = parser.add_subparsers(dest="command")
    commands.add_parser("watch", help="仅在执行步骤、工具、待处理事项或连接状态变化时输出，Ctrl+C 停止")
    answer = commands.add_parser("reply", help="答复一次指定的求助")
    answer.add_argument("id", type=UUID)
    answer.add_argument("step", type=int)
    answer.add_argument("result", choices=["done", "unavailable"])
    args = parser.parse_args()
    if args.command == "reply":
        print(json.dumps(assistance(args.port, dict(id=str(args.id), step=args.step,
                                                    completed=args.result == "done"))))
        return
    observe(args.port, args.command == "watch")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
    except (OSError, HTTPException, RuntimeError, ValueError) as exc:
        raise SystemExit(f"测试台监测失败，未自动重试。{exc}") from None
