"""Public HTTPS reading for training. Never share company credentials or project mounts."""
from dataclasses import dataclass
from html.parser import HTMLParser
from http.client import HTTPSConnection, HTTPException
from ipaddress import ip_address
import json
import socket
import ssl
import subprocess
import sys
import time
from urllib.parse import parse_qs, quote, urljoin, urlsplit, urlunsplit

MAX_FILE = 16 * 1024 * 1024
MAX_TEXT = 2_000_000
DEFAULT_SEARCH = "https://html.duckduckgo.com/html/?q={query}"


class ResearchError(ValueError):
    pass


def public_url(value):
    if (not isinstance(value, str) or len(value) > 2048 or "\\" in value
            or any(ord(c) <= 32 or ord(c) == 127 for c in value)):
        raise ResearchError("无效网址")
    try:
        parts = urlsplit(value)
        host = (parts.hostname or "").encode("idna").decode().rstrip(".")
        if (parts.scheme != "https" or not host or parts.port not in (None, 443)
                or parts.username is not None or "%" in host or host.endswith(".local")
                or "." not in host and ":" not in host):
            raise ResearchError("仅可读取公网 HTTPS 资料，禁止登录凭据及自定义端口")
        if ":" in host:
            host = "[" + host + "]"
        return urlunsplit(("https", host, quote(parts.path or "/", safe="/%:@+,$&;=-_~!()*'"),
                           quote(parts.query, safe="/%:@+,$&;=-_~!()*'?"), ""))
    except ValueError as exc:
        raise ResearchError("需要有效的公网 HTTPS 网址") from exc


def connect(host):
    # Validate the actual destinations once. Pin the TCP connection, retain TLS hostname checks.
    addresses = socket.getaddrinfo(host, 443, type=socket.SOCK_STREAM)
    for _, _, _, _, dest in addresses:
        ip = ip_address(dest[0])
        if (not ip.is_global or ip.is_multicast or ip.is_reserved
                or ip.version == 6 and (ip.ipv4_mapped or ip.sixtofour or ip.teredo)):
            raise ResearchError("禁止访问非公网地址")
    if not addresses:
        raise ResearchError("域名无可用地址")
    ctx = ssl.create_default_context()
    conn = HTTPSConnection(host, timeout=10, context=ctx)
    for family, kind, proto, _, dest in addresses[:3]:
        with socket.socket(family, kind, proto) as sock:
            sock.settimeout(10)
            try:
                sock.connect(dest)
            except OSError:
                continue
            conn.sock = ctx.wrap_socket(sock, server_hostname=host)
            return conn
    raise ResearchError("无法连接资料站点")


@dataclass
class Download:
    url: str
    mime: str
    data: bytes
    charset: str = "utf-8"


def download(url, limit=MAX_FILE):
    try:
        deadline = time.monotonic() + 40
        for _ in range(5):
            url = public_url(url)
            parts = urlsplit(url)
            conn = connect(parts.hostname)
            try:
                conn.request("GET", parts.path + ("?" + parts.query if parts.query else ""),
                             headers={"User-Agent": "CompanyLab-Research/1.0", "Accept-Encoding": "identity"})
                response = conn.getresponse()
                if response.status in (301, 302, 303, 307, 308):
                    try:
                        url = urljoin(url, response.getheader("Location", ""))
                    except ValueError as exc:
                        raise ResearchError("资料重定向地址无效") from exc
                    continue
                if response.status != 200:
                    raise ResearchError(f"资料站点返回 HTTP {response.status}")
                data = bytearray()
                while len(data) <= limit:
                    if time.monotonic() > deadline:
                        raise ResearchError("读取超时")
                    piece = response.read1(min(65536, limit + 1 - len(data)))
                    if not piece:
                        break
                    data.extend(piece)
                if not data or len(data) > limit:
                    raise ResearchError("资料为空或超过单份或剩余容量限制")
                return Download(url, response.headers.get_content_type(), bytes(data),
                                response.headers.get_content_charset() or "utf-8")
            finally:
                conn.close()
        raise ResearchError("重定向过多")
    except (OSError, HTTPException, UnicodeError) as exc:
        raise ResearchError("资料连接失败，请核对网址或更换来源") from exc


class Page(HTMLParser):
    def __init__(self, base):
        super().__init__()
        self.base, self.hidden, self.title, self.anchor = base, None, "", None
        self.body, self.links = [], []
        self.in_title = False

    def handle_starttag(self, tag, attrs):
        if self.hidden:
            return
        if tag in ("script", "style", "noscript", "svg"):
            self.hidden = tag
        if tag == "title":
            self.in_title = True
        if tag == "a" and len(self.links) < 200:
            props = dict(attrs)
            self.anchor = [props.get("href") or "", "", "result__a" in (props.get("class") or "")]

    def handle_endtag(self, tag):
        if self.hidden:
            if tag == self.hidden:
                self.hidden = None
            return
        if tag == "title":
            self.in_title = False
        if tag == "a" and self.anchor:
            href, label, result = self.anchor
            self.anchor = None
            if not label.strip() or not href or href.startswith("#"):
                return
            try:
                url = urljoin(self.base, href)
                if result:
                    url = parse_qs(urlsplit(url).query).get("uddg", [url])[0]
                self.links.append(dict(title=label.strip()[:180], url=public_url(url), result=result))
            except ValueError:
                pass

    def handle_data(self, data):
        if self.hidden or not data.strip():
            return
        if self.in_title:
            self.title = (self.title + data.strip())[:200]
        if self.anchor:
            self.anchor[1] = (self.anchor[1] + data)[:240]
        self.body.append(data.strip())


def decoded(doc):
    try:
        return doc.data.decode(doc.charset, errors="replace").replace("\0", "")
    except (LookupError, UnicodeError) as exc:
        raise ResearchError("不支持的资料编码") from exc


def search(query, endpoint):
    if "{query}" not in endpoint:
        raise ResearchError("搜索地址缺少 {query} 参数")
    doc = download(endpoint.replace("{query}", quote(query, safe="")), 2 * 1024 * 1024)
    if doc.mime == "application/json":
        try:
            data = json.loads(decoded(doc))
        except ValueError as exc:
            raise ResearchError("搜索服务返回了无效数据") from exc
        hits = data.get("results") if isinstance(data, dict) else None
        if not isinstance(hits, list):
            raise ResearchError("搜索服务未返回 results")
    else:
        page = Page(doc.url)
        page.feed(decoded(doc))
        hits = [v for v in page.links if v["result"] or endpoint != DEFAULT_SEARCH]
    results = {}
    for hit in hits:
        if not isinstance(hit, dict):
            continue
        try:
            url = public_url(hit.get("url"))
        except ResearchError:
            continue
        results[url] = dict(url=url, title=str(hit.get("title", ""))[:180])
        if len(results) == 10:
            break
    if not results:
        raise ResearchError("没有可读搜索结果，可调整查询、直接取资料或暂停")
    return list(results.values())


def extract(doc):
    """Return title, readable content, outgoing references and an optional case preview."""
    title, links, jpeg = urlsplit(doc.url).hostname, [], None
    if doc.mime in ("text/html", "application/xhtml+xml"):
        page = Page(doc.url)
        page.feed(decoded(doc))
        title, body = page.title or title, "\n".join(page.body)
        links = [dict(title=x["title"], url=x["url"]) for x in page.links]
    elif doc.mime == "application/pdf" or doc.data.startswith(b"%PDF-"):
        # Keep the parser out of the company process with a bounded output and deadline.
        script = """
import io, sys
from pypdf import PdfReader
remaining = 2000000
for number, page in enumerate(PdfReader(io.BytesIO(sys.stdin.buffer.read())).pages,1):
    text = (page.extract_text() or '').strip()
    if text:
        part = (f'[{number}] ' + text + '\\n')[:remaining]
        sys.stdout.buffer.write(part.encode('utf8', 'replace'))
        remaining -= len(part)
        if not remaining: break
"""
        try:
            result = subprocess.run([sys.executable, "-I", "-c", script], input=doc.data, timeout=30,
                                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True,
                                    creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            body = result.stdout.decode().replace("\0", "")
        except (OSError, subprocess.SubprocessError) as exc:
            raise ResearchError("PDF 提取失败，请检查 pypdf 或换用其他资料") from exc
    elif doc.mime in ("image/png", "image/jpeg", "image/webp"):
        if __package__:
            from . import materials
        else:
            import materials
        try:
            jpeg = materials.picture(doc.data, "案例")["jpeg"]
        except Exception as exc:
            raise ResearchError("无法预览图片") from exc
        body = "图像资料，参见附图。"
    elif doc.mime.startswith("text/") or doc.mime in ("application/json", "application/xml"):
        body = decoded(doc)
    else:
        raise ResearchError("暂不支持该资料格式")
    if not body.strip():
        raise ResearchError("没有可阅读的内容")
    return title, body[:MAX_TEXT], links, jpeg
