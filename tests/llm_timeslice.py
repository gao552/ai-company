"""Offline round-robin probe. --live uses only the internal DeepSeek gateway."""
import argparse
import asyncio
from collections import deque
from heapq import heappop, heappush
import http.client
import json
import os
from time import monotonic


def request(employee):
    tag = f"E{employee:02d}"
    body = json.dumps({
        "model": os.environ["RUNTIME_MODEL"],
        "messages": [{"role": "user", "content": f"Reply with exactly {tag} and nothing else."}],
        "max_tokens": 32,
        "temperature": 0,
        "chat_template_kwargs": {"thinking": False},
    })
    headers = {"Content-Type": "application/json",
               "Authorization": "Bearer " + os.environ["RUNTIME_MODEL_KEY"]}
    from urllib.parse import urlsplit
    endpoint = urlsplit(os.environ["RUNTIME_MODEL_URL"])
    if endpoint.scheme != "http" or not endpoint.hostname:
        raise ValueError("expected a trusted HTTP gateway")
    conn = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=45)
    try:
        conn.request("POST", endpoint.path, body, headers)
        res = conn.getresponse()
        if res.status != 200:
            raise RuntimeError(f"HTTP {res.status}")
        data = json.load(res)
        choice = data["choices"][0]
        ok = (choice["message"]["content"] or "").strip() == tag
        usage = data["usage"]
        return ok, choice["finish_reason"], usage["prompt_tokens"], usage["completion_tokens"]
    finally:
        conn.close()


async def live(slots):
    # One short synthetic step per employee. No automatic retries.
    waiting = deque(range(1, 11))
    start = monotonic()
    results = []

    async def worker():
        while waiting:
            employee = waiting.popleft()
            begin = monotonic()
            ok, reason, inputs, outputs = await asyncio.to_thread(request, employee)
            end = monotonic()
            print(f"E{employee:02d} start={begin-start:.3f} elapsed={end-begin:.3f} "
                  f"match={ok} finish={reason} tokens={inputs}+{outputs}", flush=True)
            results.append((ok, inputs, outputs))

    await asyncio.gather(*(worker() for _ in range(slots)))
    print(f"elapsed={monotonic()-start:.3f}s matched={sum(r[0] for r in results)}/10 "
          f"input={sum(r[1] for r in results)} output={sum(r[2] for r in results)}")
    assert all(r[0] for r in results)


def simulate(work, slots, quantum, step_cap=None):
    """Virtual seconds. Running requests finish even if the slice expires."""
    ready = deque(range(len(work)))
    remaining = [deque(steps) for steps in work]
    running = []
    first = {}
    order = []
    now = peak = overrun = 0
    while ready or running:
        while ready and len(running) < slots:
            employee = ready.popleft()
            first.setdefault(employee, now)
            order.append(employee)
            elapsed = count = 0
            while remaining[employee] and elapsed < quantum:
                elapsed += remaining[employee].popleft()
                count += 1
                if count == step_cap:
                    break
            overrun = max(overrun, elapsed - quantum)
            heappush(running, (now + elapsed, employee))
            peak = max(peak, len(running))
        now, employee = heappop(running)
        if remaining[employee]:
            ready.append(employee)
    return max(first.values()), now, peak, overrun, order


def offline(slots, quantum):
    work = [[30] * 20 for _ in range(10)]
    for seconds, cap in [(quantum, None), (60, None), (quantum, 1)]:
        last, total, peak, over, order = simulate(work, slots, seconds, cap)
        assert peak <= slots and set(order[:10]) == set(range(10))
        print(f"slice={seconds}s steps={cap or 'unlimited'} last_start={last}s "
              f"total={total}s peak={peak} max_overrun={over}s")
    assert simulate([[2], [30], [4]], 2, 300)[:2] == (2, 30)
    assert simulate([[90, 1], [5]], 1, 60) == (90, 96, 1, 30, [0, 1, 0])
    assert simulate(work, 2, 300)[:3] == (1200, 3000, 2)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--slots", type=int, default=2)
    parser.add_argument("--slice-seconds", type=int, default=300)
    parser.add_argument("--live", action="store_true", help="also send ten short model requests")
    args = parser.parse_args()
    if not 1 <= args.slots <= 10 or args.slice_seconds <= 0:
        parser.error("slots must be 1..10 and slice length must be positive")
    offline(args.slots, args.slice_seconds)
    if args.live:
        asyncio.run(live(args.slots))
