"""Summarize a single film pilot after blind ratings have been collected offline."""

import argparse
import json
import re
from fractions import Fraction
from pathlib import Path


VERSIONS = ("A", "B", "C", "D", "E", "R1", "R2")
ALIASES = {f"{name}_R0": name for name in "ABCDE"}
ALIASES.update(R0="E", E_R1="R1", E_R2="R2")
METRICS = {
    "overall": "整体体验",
    "story": "叙事",
    "visual": "画面",
    "sound": "声音",
    "coherence": "视听配合",
}
# Ordered pairs are subtracted in sequence. E and R0 are the same film.
CONTRASTS = {
    "B − A": ("B", "A"),
    "D − C": ("D", "C"),
    "C − A": ("C", "A"),
    "D − B": ("D", "B"),
    "(D − C) − (B − A)": ("D", "C", "B", "A"),
    "E − D": ("E", "D"),
    "R1 − R0": ("R1", "E"),
    "R2 − R1": ("R2", "R1"),
    "R2 − R0": ("R2", "E"),
}


def read_object(path):
    def unique_keys(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError(f"{path.name} 出现重复的 JSON 字段")
        return obj

    try:
        data = json.loads(path.read_text(encoding="utf-8-sig"), object_pairs_hook=unique_keys)
    except json.JSONDecodeError as exc:
        raise ValueError(f"{path.name} 不是有效的 JSON 文件") from exc
    if not isinstance(data, dict):
        raise ValueError(f"{path.name} 须为 JSON 对象")
    return data


def load_key(path):
    key = read_object(path)
    versions = key.get("versions")
    assignments = key.get("assignments")
    if not isinstance(versions, dict):
        raise ValueError("密钥文件缺少 versions 映射")
    mapping = {}
    labels = set()
    for video_id, entry in versions.items():
        if not video_id.strip() or not isinstance(entry, dict):
            raise ValueError("密钥文件中的匿名影片记录无效")
        label = entry.get("label")
        if not isinstance(label, str):
            raise ValueError(f"{video_id} 缺少版本标签")
        label = ALIASES.get(label, label)
        if label not in VERSIONS or label in labels:
            raise ValueError(f"未知或重复的版本标签 {label}")
        digest = entry.get("blind_sha256")
        if not isinstance(digest, str) or not re.fullmatch(r"[a-fA-F0-9]{64}", digest):
            raise ValueError(f"{video_id} 缺少有效的匿名影片哈希")
        labels.add(label)
        mapping[video_id] = (label, digest.lower())
    if not isinstance(assignments, dict) or any(
        not re.fullmatch(r"V[0-9]{3,8}", viewer) or not isinstance(video, str) or video not in mapping
        for viewer, video in assignments.items()
    ):
        raise ValueError("密钥文件缺少有效的匿名观众分配表")
    return mapping, assignments


def collect(directory, mapping, assignments):
    if not directory.is_dir():
        raise ValueError(f"请提供有效的评分目录 {directory}")
    groups = {v: [] for v in VERSIONS}
    viewers, submissions = set(), set()
    for path in sorted(directory.glob("*.json")):
        row = read_object(path)
        video = row.get("video_id")
        if not isinstance(video, str) or video not in mapping:
            raise ValueError(f"{path.name} 的匿名影片编号不属于本批次")
        label, digest = mapping[video]
        if str(row.get("blind_sha256")).lower() != digest:
            raise ValueError(f"{path.name} 的匿名影片哈希与密钥不符")
        viewer, receipt = row.get("viewer_id"), row.get("rating_id")
        if not isinstance(viewer, str) or assignments.get(viewer) != video:
            raise ValueError(f"{path.name} 的观众与影片分配不符")
        if not isinstance(receipt, str) or not re.fullmatch(r"[a-f0-9]{32}", receipt):
            raise ValueError(f"{path.name} 的评分回执编号无效")
        if receipt in submissions:
            raise ValueError(f"{path.name} 重复提交了同一份评分")
        number = int(viewer[1:])
        if number in viewers:
            raise ValueError(f"{path.name} 的观众已评分，每人在本批次只能评价一个版本一次")
        responses = row.get("responses")
        if not isinstance(responses, dict) or not all(
            isinstance(responses.get(k), str) and responses[k].strip()
            for k in ("story", "turning_point", "meaning")
        ):
            raise ValueError(f"{path.name} 缺少自由复述")
        scores = row.get("scores")
        if not isinstance(scores, dict) or not all(
            type(scores.get(k)) is int and 1 <= scores[k] <= 7 for k in METRICS
        ):
            raise ValueError(f"{path.name} 的五项评分须为 1–7 的整数")
        viewers.add(number)
        submissions.add(receipt)
        groups[label].append(scores)
    return groups


def summarize(mapping, groups, target):
    available = {label for label, _ in mapping.values()}
    means = {
        v: {k: Fraction(sum(r[k] for r in rows), len(rows)) for k in METRICS}
        for v, rows in groups.items()
        if len(rows) >= target
    }

    def difference(terms):
        if any(v not in means for v in terms):
            return None
        result = {}
        for k in METRICS:
            delta = means[terms[0]][k] - means[terms[1]][k]
            if len(terms) == 4:
                delta -= means[terms[2]][k] - means[terms[3]][k]
            result[k] = round(float(delta), 3)
        return result

    return {
        "target": target,
        "versions": {
            v: {
                "in_key": v in available,
                "n": len(rows),
                "needed": max(0, target - len(rows)),
                "means": {k: round(float(x), 3) for k, x in means[v].items()} if v in means else None,
            }
            for v, rows in groups.items()
        },
        "contrasts": {name: difference(terms) for name, terms in CONTRASTS.items()},
        "notes": [
            f"每版目标 {target} 名独立观众。未达目标的均分和相关差值留空，空白不计作零分。",
            "E 与 R0 为同一版本。整体体验为主要指标，各分项单独报告。评分范围为 1–7 分。",
            "本表只描述一次试跑，不能据此判定哪种组织方式更好。密钥中的版本不代表已通过交付核验。",
            "观众编号用于去重。组织者仍需保证每人只看一个版本，并另行独立判读匿名复述。",
        ],
    }


def markdown(report):
    def cells(scores):
        return " | ".join(f"{scores[k]:.3f}" if scores else "" for k in METRICS)

    columns = " | ".join(METRICS.values())
    bars = " ---: |" * len(METRICS)
    lines = [
        "# 短片试跑盲评汇总",
        "",
        *[f"- {text}" for text in report["notes"]],
        "",
        "## 各版本均分",
        "",
        f"| 版本 | 已收 | 尚缺 | {columns} |",
        f"| --- | ---: | ---: |{bars}",
    ]
    for v, row in report["versions"].items():
        name = v if row["in_key"] else f"{v}（未列入密钥）"
        lines.append(f"| {name} | {row['n']} | {row['needed']} | {cells(row['means'])} |")
    lines.extend(["", "## 均分差与交互", "", f"| 对照 | {columns} |", f"| --- |{bars}"])
    for name, values in report["contrasts"].items():
        lines.append(f"| {name} | {cells(values)} |")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description="离线汇总单批短片盲评，每名观众只评价一个版本")
    parser.add_argument("--key", required=True, type=Path, help="组织者保管的 key.json")
    parser.add_argument("--ratings", required=True, type=Path, help="仅存放本批评分 JSON 的目录")
    parser.add_argument("--out", required=True, type=Path, help="汇总报告路径，支持 Markdown 和 JSON")
    parser.add_argument("--target", type=int, default=5, help="每版目标人数，默认为 5")
    args = parser.parse_args()
    if args.target < 1:
        parser.error("每版目标人数须为正整数")
    out = args.out.resolve()
    if out == args.key.resolve() or (
        out.suffix.lower() == ".json" and out.parent == args.ratings.resolve()
    ):
        parser.error("汇总报告不能覆盖密钥。请将 JSON 报告保存到评分目录之外")
    try:
        mapping, assignments = load_key(args.key)
        report = summarize(mapping, collect(args.ratings, mapping, assignments), args.target)
        content = (
            json.dumps(report, ensure_ascii=False, indent=2)
            if out.suffix.lower() == ".json"
            else markdown(report)
        )
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(content + "\n", encoding="utf-8")
    except (ValueError, OSError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
