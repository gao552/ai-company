"""Offline accounting. No model calls or inferred viewer scores."""

from pathlib import Path
import csv
import json
import zipfile
from pilot import dependencies, VERSIONS, MODEL, EFFORT, IMAGE, PROTOCOL, source
from transport import save, read, digest
import media
import score


def account(files):
    attempts = [read(f) for f in files]
    usages = [x["usage"] for x in attempts if x.get("usage")]
    r = {
        "calls": len(attempts),
        "failed": sum(x.get("ok") is False for x in attempts),
        "missing": len(attempts) - len(usages),
    }
    for field, key in [
        ("input", "inputTokens"),
        ("output", "outputTokens"),
        ("reasoning", "reasoningOutputTokens"),
        ("cache", "cachedInputTokens"),
        ("total", "totalTokens"),
    ]:
        r[field] = sum(u.get(key, 0) for u in usages)
    if r["input"] + r["output"] != r["total"]:
        raise ValueError("token totals do not reconcile")
    r["call_seconds"] = round(sum(row.get("elapsed_s", 0) for row in attempts), 1)
    r["confirmed"] = sum(
        row.get("confirmed") == MODEL and row.get("default_effort") == EFFORT for row in attempts
    )
    return r


def calls(root, g):
    return sorted(
        f
        for prefix in dependencies(g) + ["post/" + g]
        for f in (root / "calls" / prefix).rglob("attempt-*.json")
    )


def verify(root, g):
    d = root / "final" / g / "master"
    f = d / "film.mp4"
    if not (d / "evidence/report.json").exists():
        return {"ok": False}
    report = read(d / "evidence/report.json")
    if report["sha256"] != digest(f.read_bytes()):
        raise ValueError("Edited master " + g)
    meta = report["video"]
    audio = report["audio"]
    ok = bool(
        report["ok"]
        and report["frame_count"] == 720
        and float(report["duration"]) == 30
        and meta["avg_frame_rate"] == "24/1"
        and meta["width"] == 960
        and meta["height"] == 540
        and audio["sample_rate"] == "48000"
        and abs(float(audio["duration"]) - 30) < 0.025
    )
    return {
        "ok": ok,
        "sha256": report["sha256"],
        "audio": audio,
        "warnings": report["warnings"],
        "frames": report["frame_count"],
        "duration": report["duration"],
        "changes": read(d / "changes.json"),
    }


def same_review_input(root):
    snapshots = [read(root / "final" / g / "source.json") for g in ("E", "R1", "R2")]
    if snapshots[0] != snapshots[1] or snapshots[0] != snapshots[2]:
        raise ValueError("Review fork mismatch")
    r1, r2 = [read(root / "calls/post" / g / "review/request.json") for g in ("R1", "R2")]
    if r1["system"] == r2["system"] or any(
        r1[k] != r2[k] for k in ("model", "effort", "prompt", "images")
    ):
        raise ValueError("Clean review inputs differ or roles not separated")
    if snapshots[0]["film.mp4"] != digest((root / "rough/E/master/film.mp4").read_bytes()):
        raise ValueError("Rough cut changed")
    return snapshots[0]["film.mp4"]


def summary(root):
    all_files = sorted((root / "calls").rglob("attempt-*.json"))
    total = account(all_files)
    visible = {}
    union = set()
    for g in VERSIONS:
        files = calls(root, g)
        union.update(files)
        if len(files) != len(set(files)):
            raise RuntimeError("Duplicated charge " + g)
        st = account(files)
        base = source(g)
        st["stages"] = {read(f)["tag"].split("/")[-1]: account([f]) for f in files}
        st["before_review"] = account([f for f in files if "post" not in f.parts])
        st["review"] = read(root / "calls/post" / g / "review/result.json")["answer"]
        st.update(verify(root, g))
        if st["total"] > PROTOCOL["max_tokens_per_version"]:
            st["ok"] = False
        visible[g] = st
    if union != set(all_files):
        raise RuntimeError("Unallocated calls")
    audit = same_review_input(root)
    save(root / "usage.json", {"physical": total, "versions": visible, "common_rough_sha256": audit})
    with (root / "calls.csv").open("w", encoding="utf-8-sig", newline="") as out:
        w = csv.writer(out)
        w.writerow(
            [
                "调用",
                "开始",
                "模型",
                "推理档",
                "耗时秒",
                "状态",
                "输入",
                "输出",
                "推理",
                "缓存",
                "合计",
                "归属版本",
            ]
        )
        for p in sorted(all_files, key=lambda x: read(x)["started"]):
            x = read(p)
            u = x.get("usage") or {}
            w.writerow(
                [
                    x["tag"],
                    x["started"],
                    x.get("confirmed"),
                    x.get("default_effort"),
                    x.get("elapsed_s"),
                    x.get("ok"),
                    u.get("inputTokens"),
                    u.get("outputTokens"),
                    u.get("reasoningOutputTokens"),
                    u.get("cachedInputTokens"),
                    u.get("totalTokens"),
                    " ".join(g for g in VERSIONS if p in calls(root, g)),
                ]
            )
    return visible, total


def package(root, visible):
    videos = {g: root / "final" / g / "master/film.mp4" for g, v in visible.items() if v["ok"]}
    bundle = root / "review"
    if not (bundle / "key.json").exists():
        media.build_blind_review(videos, bundle, image=IMAGE)
    key = read(bundle / "key.json")
    if set(videos) != {x["label"] for x in key["versions"].values()}:
        raise ValueError("Review bundle does not match outputs")
    for ident, row in key["versions"].items():
        if digest((bundle / "blind" / (ident + ".mp4")).read_bytes()) != row["blind_sha256"]:
            raise ValueError("Unexpected review file")
        if row["sha256"] != visible[row["label"]]["sha256"]:
            raise ValueError("Review bundle is stale")
    ratings = bundle / "ratings"
    ratings.mkdir(exist_ok=True)
    mapping, assignments = score.load_key(bundle / "key.json")
    results = score.summarize(mapping, score.collect(ratings, mapping, assignments), 5)
    (bundle / "results.md").write_text(score.markdown(results), encoding="utf-8")
    with zipfile.ZipFile(root / "blind.zip", "w", zipfile.ZIP_STORED) as z:
        for f in sorted((bundle / "blind").iterdir()):
            if f.name == "index.html" or f.stem in key["versions"]:
                z.write(f, f.name)
    template = Path(__file__).with_name("compare.html")
    if template.exists():
        data = json.dumps(visible, ensure_ascii=False).replace("<", r"\u003c")
        html = template.read_text(encoding="utf-8").replace("__PILOT_DATA__", data)
        (root / "index.html").write_text(html, encoding="utf-8")


if __name__ == "__main__":
    import sys

    root = Path(sys.argv[1]).resolve()
    versions, total = summary(root)
    package(root, versions)
    print(total)
    for g, v in versions.items():
        print(g, v["ok"], v["total"], v["before_review"]["input"])
