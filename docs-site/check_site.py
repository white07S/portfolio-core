"""Check the site: the built pages in `out/` and the generated sources in `content/`.

No dead internal link or anchor, nothing loaded from elsewhere, no backtick left as text, no
diagram drawn in text and no Mermaid block that does not parse.
"""

from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote, urljoin, urlsplit

from markdown_it import MarkdownIt

HERE = Path(__file__).resolve().parent
OUT = HERE / "out"
CONTENT = HERE / "content"
# Box-drawing characters, arrowheads and ASCII arrows with a shaft of two or more.
DRAWING = re.compile("[\u2500-\u25ff]|--+>|<--+")
VERBATIM = ("code", "pre", "script", "style")  # where a backtick is meant to show
HINTS = ("preconnect", "dns-prefetch")  # name a host, not a file
LOADS = {"script": "src", "img": "src", "iframe": "src", "source": "src", "link": "href"}


class Links(HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids, self.links, self.loads, self.hosts = set(), [], [], []
        self.verbatim, self.backticks = 0, []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag in VERBATIM:
            self.verbatim += 1
        if attrs.get("id"):
            self.ids.add(attrs["id"])
        if tag == "a" and attrs.get("href"):
            self.links.append(attrs["href"])
        if attrs.get(LOADS.get(tag)) and attrs.get("rel") != "canonical":
            found = self.hosts if attrs.get("rel") in HINTS else self.loads
            found.append(attrs[LOADS[tag]])

    def handle_endtag(self, tag):
        if tag in VERBATIM:
            self.verbatim -= 1

    def handle_data(self, data):
        if "`" in data and not self.verbatim:
            self.backticks.append(data.strip())


def problems(out, base):
    pages = {}
    for path in out.rglob("*.html"):
        parser = Links()
        parser.feed(path.read_text())
        pages[path] = parser
    if not pages:
        yield f"no pages under {out}"
    for path, page in pages.items():
        name = path.relative_to(out).as_posix()
        here = f"{base}/{name.removesuffix('index.html')}"
        for text in page.backticks:
            yield f"{name}: literal backtick: {text}"
        for url in page.loads + page.hosts:
            if urlsplit(url).netloc:
                yield f"{name}: loads from another host: {url}"
        for href in page.links + page.loads:
            if urlsplit(href).scheme or urlsplit(href).netloc:
                continue
            url = urlsplit(urljoin(here, href))
            if not url.path.startswith(f"{base}/"):
                yield f"{name}: link outside the base path: {href}"
                continue
            target = out / unquote(url.path.removeprefix(f"{base}/"))
            if target.is_dir():
                target /= "index.html"
            if not target.is_file():
                yield f"{name}: dead link: {href}"
            elif url.fragment and (target not in pages
                                   or unquote(url.fragment) not in pages[target].ids):
                yield f"{name}: dead anchor: {href}"
    for path in out.rglob("*.css"):
        for url in re.findall(r"url\(\s*[\"']?((?:https?:)?//[^)\"']+)", path.read_text()):
            yield f"{path.name}: loads from another host: {url}"


def diagram_problems(content):
    """Text drawings left in the generated pages, and Mermaid blocks that do not parse."""
    charts = []
    for path in sorted(content.rglob("*.md")):
        name = path.relative_to(content).as_posix()
        for token in MarkdownIt("commonmark").parse(path.read_text()):
            if token.type not in ("fence", "code_block"):
                continue
            language = token.info.strip()
            if language == "mermaid":
                charts.append({"page": name, "chart": token.content})
            elif language in ("", "text") and DRAWING.search(token.content):
                yield f"{name}: a diagram drawn in text; write it as a mermaid block"
    if charts:
        parsed = subprocess.run(["node", HERE / "parse_mermaid.mjs"], input=json.dumps(charts),
                                capture_output=True, text=True)
        if parsed.returncode:
            yield parsed.stderr.strip()


def main():
    base = os.environ.get("DOCS_BASE_PATH", "")
    found = sorted(set(problems(OUT, base)) | set(diagram_problems(CONTENT)))
    for problem in found:
        print(problem, file=sys.stderr)
    if found:
        sys.exit(1)
    print("No dead link or anchor, nothing from another host, no stray backtick, every diagram parses.")


if __name__ == "__main__":
    main()
