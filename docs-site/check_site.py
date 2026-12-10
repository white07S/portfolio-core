"""Check the built site in `out/`: no dead internal link or anchor, nothing loaded from elsewhere."""

from html.parser import HTMLParser
import os
from pathlib import Path
import re
import sys
from urllib.parse import unquote, urljoin, urlsplit

OUT = Path(__file__).resolve().parent / "out"
HINTS = ("preconnect", "dns-prefetch")  # name a host, not a file
LOADS = {"script": "src", "img": "src", "iframe": "src", "source": "src", "link": "href"}


class Links(HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids, self.links, self.loads, self.hosts = set(), [], [], []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if attrs.get("id"):
            self.ids.add(attrs["id"])
        if tag == "a" and attrs.get("href"):
            self.links.append(attrs["href"])
        if attrs.get(LOADS.get(tag)) and attrs.get("rel") != "canonical":
            found = self.hosts if attrs.get("rel") in HINTS else self.loads
            found.append(attrs[LOADS[tag]])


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


def main():
    found = sorted(set(problems(OUT, os.environ.get("DOCS_BASE_PATH", ""))))
    for problem in found:
        print(problem, file=sys.stderr)
    if found:
        sys.exit(1)
    print("No dead link or anchor, and nothing loaded from another host.")


if __name__ == "__main__":
    main()
