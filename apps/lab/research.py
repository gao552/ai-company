"""Public HTTPS reading for training. Never share company credentials or project mounts."""
from collections import Counter
from dataclasses import dataclass
from html.parser import HTMLParser
from http.client import HTTPSConnection, HTTPException
from ipaddress import ip_address
import json
import re
import socket
import ssl
import subprocess
import sys
import time
from urllib.parse import parse_qs, quote, urljoin, urlsplit, urlunsplit
from xml.etree import ElementTree

MAX_FILE = 16 * 1024 * 1024
MAX_TEXT = 2_000_000
DEFAULT_SEARCH = "https://html.duckduckgo.com/html/?q={query}"
BING_SEARCH = "https://cn.bing.com/search?q={query}"
BING_IMAGES = "https://cn.bing.com/images/search?q={query}"
BING_RSS = "https://www.bing.com/search?format=rss&q={query}"
OPENCLIPART = "https://openclipart.org/search/?query={query}"


class ResearchError(ValueError):
    pass


class NoResults(ResearchError):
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
    def __init__(self, base, *, image_links=False):
        super().__init__()
        self.base, self.hidden, self.title, self.anchor = base, None, "", None
        self.image_links = image_links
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
        if tag == "img" and self.image_links:
            props = dict(attrs)
            self.add_link(props.get("src"), "图片 " + (props.get("alt") or props.get("title") or ""))

    def add_link(self, href, label, result=False):
        if len(self.links) >= 200 or not label.strip() or not href or href.startswith("#"):
            return
        try:
            url = urljoin(self.base, href)
            if result:
                url = parse_qs(urlsplit(url).query).get("uddg", [url])[0]
            self.links.append(dict(title=label.strip()[:180], url=public_url(url), result=result))
        except ValueError:
            pass

    def handle_endtag(self, tag):
        if self.hidden:
            if tag == self.hidden:
                self.hidden = None
            return
        if tag == "title":
            self.in_title = False
        if tag == "a" and self.anchor:
            self.add_link(*self.anchor)
            self.anchor = None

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


class BingResults(HTMLParser):
    """Take only result cards, never navigation links or image thumbnails."""
    def __init__(self, images):
        super().__init__()
        self.images, self.hits = images, []
        self.card, self.heading, self.field = None, False, None

    def handle_starttag(self, tag, attrs):
        props = dict(attrs)
        classes = (props.get("class") or "").split()
        if self.images:
            if tag == "a" and "iusc" in classes:
                try:
                    data = json.loads(props.get("m") or "")
                except (ValueError, RecursionError):
                    return
                if isinstance(data, dict):
                    self.hits.append(dict(url=data.get("murl"), title=data.get("t", ""), page=data.get("purl")))
            return
        if tag == "li" and "b_algo" in classes:
            self.card = {}
            self.hits.append(self.card)
        if self.card is None:
            return
        if tag == "h2":
            self.heading = True
        elif tag == "a" and self.heading and "url" not in self.card:
            self.card["url"] = props.get("href")
            self.field = "title"
        elif tag == "p" and "url" in self.card and "snippet" not in self.card:
            self.field = "snippet"

    def handle_endtag(self, tag):
        if tag == "li":
            self.card = None
        if tag in ("li", "h2"):
            self.heading = False
        if tag in ("li", "h2", "p") or (tag == "a" and self.field == "title"):
            self.field = None

    def handle_data(self, data):
        if self.field:
            self.card[self.field] = (self.card.get(self.field, "") + data)[:240]


def bing_rss(doc):
    xml = decoded(doc)
    if "<!DOCTYPE" in xml:
        raise ResearchError("搜索结果不允许 XML 文档类型声明")
    try:
        feed = ElementTree.fromstring(xml)
    except ElementTree.ParseError as exc:
        raise ResearchError("搜索服务未返回有效的 RSS") from exc
    return [dict(url=item.findtext("link"), title=item.findtext("title", ""),
                 snippet=item.findtext("description")) for item in feed.findall("channel/item")]


def search_terms(query):
    words = re.findall(r"[a-z][a-z0-9]+|[\u3400-\u9fff]{2,}", query.casefold())
    ignored = {"the", "to", "of", "on", "in", "for", "and", "or", "how", "with", "what", "is", "an", "site"}
    return list(dict.fromkeys(w for w in words if w not in ignored))


def search_relevance(query, hit):
    """Score concrete articles by distinct query terms in their title and snippet."""
    target = urlsplit(hit["url"])
    if not target.path.strip("/") and not target.query:
        return 0
    title = hit["title"].casefold()
    text = title + " " + hit.get("snippet", "").casefold()
    terms = search_terms(query)
    matches = [word for word in terms if word in text]
    # Chinese compounds can be split in the article (e.g. two terms with
    # intervening punctuation). A partial match alone is insufficient.
    partial = any(len(word) >= 4 and not word.isascii() and word not in matches
                  and (word[:2] in text or word[-2:] in text) for word in terms)
    if not matches or len(matches) + partial < min(2, len(terms)):
        return 0
    return 2 * len(matches) + sum(word in title for word in matches)


def community_articles(term):
    # The community search takes one topic. Match its articles against the
    # complete query below, and ignore links to the site's help and navigation.
    rows = search_provider(term, "https://cloud.tencent.com/developer/search/article-{query}")
    articles = {}
    for row in rows:
        url = row["url"]
        if re.fullmatch(r"https://cloud\.tencent\.com/developer/article/\d+", url):
            if url in articles:
                articles[url]["snippet"] = row["title"]
            else:
                articles[url] = dict(url=url, title=row["title"])
    return list(articles.values())


def unavailable_hosts(failed_urls):
    failures = Counter(urlsplit(url).hostname for url in failed_urls)
    return {host for host, count in failures.items() if count >= 2}


def alternate_articles(query, unavailable):
    # Only the default web search can use a second provider. Keep caller-supplied
    # endpoints, images and SVG searches confined to their configured source.
    terms = search_terms(query)
    if not terms:
        return []
    chinese = [term for term in terms if not term.isascii()]
    if chinese:
        if "blog.csdn.net" in unavailable:
            if "cloud.tencent.com" in unavailable:
                return []
            return community_articles(next((word for word in chinese if 3 <= len(word) <= 6), chinese[0]))
        doc = download("https://so.csdn.net/api/v3/search?t=blog&q=" + quote(query, safe=""), 2 * 1024 * 1024)
        try:
            data = json.loads(decoded(doc))
        except ValueError as exc:
            raise ResearchError("博客搜索未返回有效数据") from exc
        rows = data.get("result_vos") if isinstance(data, dict) else None
        hits = []
        for row in rows if isinstance(rows, list) else []:
            if not isinstance(row, dict):
                continue
            url = str(row.get("url", "")).split("?", 1)[0]
            if re.fullmatch(r"https://blog\.csdn\.net/[^/?#]+/article/details/\d+", url):
                hits.append(dict(url=url, title=re.sub(r"</?em>", "", str(row.get("title") or "")),
                                 snippet=re.sub(r"</?em>", "", str(row.get("description") or ""))))
        return hits
    if "arxiv.org" in unavailable:
        return []
    expr = " AND ".join("all:" + word for word in terms[:3])
    doc = download("https://export.arxiv.org/api/query?search_query=" + quote(expr) + "&max_results=10",
                   2 * 1024 * 1024)
    xml = decoded(doc)
    if "<!DOCTYPE" in xml:
        raise ResearchError("搜索结果不允许 XML 文档类型声明")
    try:
        feed = ElementTree.fromstring(xml)
    except ElementTree.ParseError as exc:
        raise ResearchError("论文搜索未返回有效数据") from exc
    hits = []
    for item in feed.findall("{*}entry"):
        paper = re.fullmatch(r"https?://arxiv\.org/abs/([\w./-]+)", item.findtext("{*}id", ""))
        if paper:
            abstract = " ".join(item.findtext("{*}summary", "").split())
            # The terms may occur late in an abstract; retain a matching excerpt.
            starts = [max(0, abstract.casefold().find(term) - 30) for term in terms]
            snippet = max((abstract[start:start+140] for start in starts),
                          key=lambda part: sum(term in part.casefold() for term in terms))
            hits.append(dict(url="https://arxiv.org/pdf/" + paper[1], page="https://arxiv.org/abs/" + paper[1],
                             title=" ".join(item.findtext("{*}title", "").split()),
                             snippet=snippet))
    return hits


def search(query, endpoint, *, failed_urls=()):
    if "{query}" not in endpoint:
        raise ResearchError("搜索地址缺少 {query} 参数")
    if endpoint == BING_SEARCH:
        unavailable = unavailable_hosts(failed_urls)

        def readable(rows):
            return [hit for hit in ranked_articles(query, rows)
                    if hit["url"] not in failed_urls and urlsplit(hit["url"]).hostname not in unavailable]

        try:
            hits = search_provider(query, endpoint)
        except ResearchError:
            hits = []
        results = readable(hits)
        if not results or (len(search_terms(query)) > 1 and
                           len({urlsplit(hit["url"]).hostname for hit in results}) < 2):
            try:
                results = readable(hits + alternate_articles(query, unavailable))
            except ResearchError:
                if not results:
                    raise
    else:
        results = search_results(search_provider(query, endpoint))
    if not results:
        raise NoResults("没有可读搜索结果，可调整查询、直接取资料或暂停")
    return results[:10]


def search_provider(query, endpoint):
    doc = download(endpoint.replace("{query}", quote(query, safe="")), 2 * 1024 * 1024)
    if endpoint in (BING_SEARCH, BING_IMAGES):
        page = BingResults(endpoint == BING_IMAGES)
        page.feed(decoded(doc))
        hits = page.hits
    elif endpoint == BING_RSS:
        hits = bing_rss(doc)
    elif endpoint == OPENCLIPART:
        page = Page(doc.url)
        page.feed(decoded(doc))
        hits = []
        for link in page.links:
            path = urlsplit(link["url"]).path.split("/")
            if link["url"].startswith("https://openclipart.org/detail/") and path[2].isdigit():
                hits.append(dict(title=link["title"], page=link["url"],
                                 url="https://openclipart.org/download/" + path[2]))
    elif doc.mime == "application/json":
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
    return hits


def ranked_articles(query, hits):
    scored = [(search_relevance(query, hit), hit) for hit in search_results(hits)]
    hosts, first, other = set(), [], []
    for score, hit in sorted(scored, key=lambda pair: -pair[0]):
        if not score:
            break
        host = urlsplit(hit["url"]).hostname
        (other if host in hosts else first).append(hit)
        hosts.add(host)
    return first + other


def search_results(hits):
    results = {}
    for hit in hits:
        if not isinstance(hit, dict):
            continue
        try:
            url = public_url(hit.get("url"))
        except ResearchError:
            continue
        result = dict(url=url, title=str(hit.get("title", "")).strip()[:180])
        if isinstance(hit.get("snippet"), str) and hit["snippet"].strip():
            result["snippet"] = " ".join(hit["snippet"].split())[:140]
        if hit.get("page"):
            try:
                result["page"] = public_url(hit["page"])
            except ResearchError:
                pass
        results[url] = result
    return list(results.values())


def extract(doc, *, image_links=False):
    """Return title, readable content, outgoing references and an optional case preview."""
    title, links, jpeg = urlsplit(doc.url).hostname, [], None
    if doc.mime in ("text/html", "application/xhtml+xml"):
        page = Page(doc.url, image_links=image_links)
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
    if not body.strip() and not (image_links and links):
        raise ResearchError("没有可阅读的内容")
    return title, body[:MAX_TEXT], links, jpeg
