"""One public research request over stdin. No access to employee or training state."""
import hashlib
import json
import os
from pathlib import Path
import re
import sys
from urllib.parse import unquote

if __package__:
    from . import research
else:
    # The server uses -I. Import only from beside this installed script.
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import research
    sys.path.pop(0)


MAX_REQUEST = 16 * 1024
MAX_REPLY = 24 * 1024
PAGE = 3000

# Guard against common accidental disclosures. Callers must only send public terms.
PRIVATE = re.compile(
    r"@|(?<!\w)[A-Za-z]:[\\/]|(?:^|[^\w])(?:api[_-]?key|access[_-]?token|token|password|"
    r"secret|signature|cookie|authorization|email|phone|user_id)\s*[:=]|"
    r"\bbearer\s+|\bsk-[A-Za-z0-9_-]{12,}|(?<!\d)1[3-9]\d{9}(?!\d)|(?<!\d)\d{17}[\dX]",
    re.I,
)


def public_term(value, limit):
    if not isinstance(value, str) or not value.strip() or len(value) > limit:
        return False
    decoded = unquote(value)
    return all(ch.isprintable() for ch in decoded) and not PRIVATE.search(decoded)


def unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def encode(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def add_links(output, field, links):
    output[field] = []
    for item in links:
        try:
            url = research.public_url(item["url"])
        except research.ResearchError:
            continue
        if not public_term(url, 2048):
            continue
        output[field].append({"title": item["title"][:180], "url": url})
        if len(encode(output)) > MAX_REPLY:
            output[field].pop()
            break
        if len(output[field]) == 10:
            break


def read(request):
    if not isinstance(request, dict):
        raise ValueError
    kind = request.get("kind")
    if kind == "search" and request.keys() == {"kind", "query"}:
        if not public_term(request["query"], 200):
            return {"error": "请用 1–200 字的公开关键词查询，去掉个人信息和凭据。"}
        endpoint = os.environ.get("LAB_STUDY_SEARCH", research.DEFAULT_SEARCH)
        hits = research.search(request["query"].strip(), endpoint)
        result = {}
        add_links(result, "results", hits)
        return result if result["results"] else {"error": "没有可用的公开结果，请调整查询。"}
    if kind != "fetch" or request.keys() - {"kind", "url", "offset"}:
        raise ValueError
    offset = request.get("offset", 0)
    if type(offset) is not int or not 0 <= offset < research.MAX_TEXT:
        return {"error": "请使用资料返回的非负整数偏移量。"}
    if not public_term(request.get("url"), 2048):
        return {"error": "请使用不含个人信息或凭据的公开 HTTPS 网址。"}
    doc = research.download(research.public_url(request["url"]))
    if not public_term(doc.url, 2048):
        return {"error": "该资料的来源网址不适合分享，请换用其他来源。"}
    if doc.mime.startswith("image/"):
        return {"error": "此处只提供可提取的文字资料，请选择网页、文本或 PDF。"}
    title, text, links, _ = research.extract(doc)
    if offset >= len(text):
        return {"error": "偏移量已超出正文范围，请从开头重新读取。"}
    end = min(offset + PAGE, len(text))
    result = dict(url=doc.url, title=title[:200], sha256=hashlib.sha256(doc.data).hexdigest(),
                  text=text[offset:end], offset=offset, length=len(text),
                  next_offset=end if end < len(text) else None)
    add_links(result, "links", links)
    return result


def respond(raw):
    try:
        if len(raw) > MAX_REQUEST:
            raise ValueError
        request = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object)
        output = encode(read(request))
        if len(output) <= MAX_REPLY:
            return output
        return encode({"error": "资料超过单次返回上限，请换用其他来源。"})
    except research.ResearchError:
        return encode({"error": "未取得可读的公网资料，请核对 HTTPS 网址、调整查询或换用其他来源。"})
    except (ValueError, RecursionError):
        return encode({"error": "请仅提交查询关键词，或公开网址和可选的阅读偏移量。"})
    except Exception:
        # Never return a traceback, local path, environment or request body.
        return encode({"error": "资料读取失败，请稍后重试或换用其他来源。"})


if __name__ == "__main__":
    sys.stdout.buffer.write(respond(sys.stdin.buffer.read(MAX_REQUEST + 1)))
