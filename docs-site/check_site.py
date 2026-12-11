"""Check the site: the built pages in `out/` and the generated sources in `content/`.

No dead internal link or anchor, nothing loaded from elsewhere, no backtick left as text, no
diagram drawn in text, no Mermaid block that does not parse and, in a browser at a phone's and a
desktop's width, no page that a diagram makes too wide and no diagram text that is too small.
"""

from functools import partial
from html.parser import HTMLParser
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from threading import Thread
from urllib.parse import unquote, urljoin, urlsplit

from markdown_it import MarkdownIt
from playwright.sync_api import Error as BrowserError, sync_playwright

import preview

HERE = Path(__file__).resolve().parent
OUT = HERE / "out"
CONTENT = HERE / "content"
# Box-drawing characters, arrowheads and ASCII arrows with a shaft of two or more.
DRAWING = re.compile("[\u2500-\u25ff]|--+>|<--+")
# A name in a drawing: words, also with a slash, a dot, a hyphen or a backtick.
NAME, ARROW = r"(?:[\w /.`]|-(?!>))+", r"(?:->|=>|\u2192)"
# A whole block that is only names joined by arrows, such as `a -> b -> c`.
CHAIN = re.compile(f"{NAME}(?:{ARROW}{NAME})+")
# One line of a block that joins three or more names so, beside other text such as a signature.
LINE_CHAIN = re.compile(f"{NAME}(?:{ARROW}{NAME}){{2,}}")
VERBATIM = ("code", "pre", "script", "style")  # where a backtick is meant to show
PHONE, DESKTOP = 390, 1912  # CSS pixels
SMALLEST = 12  # CSS pixels, a diagram's text on the screen
# Whether the page, its header or a diagram's box reaches past the screen's sides.
# A phone widens `innerWidth` to hold an overflowing page, so the screen's width is passed in.
TOO_WIDE = """(width) => document.documentElement.scrollWidth > width
    || [...document.querySelectorAll('header, [data-diagram]')].some((element) => {
        const box = element.getBoundingClientRect();
        return box.left < 0 || box.right > width;
    })"""
DRAWN = "() => [...document.querySelectorAll('[data-diagram]')].every((d) => d.querySelector('svg'))"
# The size on the screen of the smallest text in any diagram, after the drawing's own scaling.
TEXT_SIZE = """() => Math.min(...[...document.querySelectorAll('[data-diagram] svg')].flatMap(
    (svg) => [...svg.querySelectorAll('*:not(style, title, desc)')]
        .filter((element) => [...element.childNodes].some(
            (node) => node.nodeType === Node.TEXT_NODE && node.textContent.trim()))
        .map((element) => parseFloat(getComputedStyle(element).fontSize) * svg.getScreenCTM().a)))"""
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
            elif language in ("", "text") and (
                    DRAWING.search(token.content)
                    or CHAIN.fullmatch(" ".join(token.content.split()))
                    or any(LINE_CHAIN.fullmatch(" ".join(line.split()))
                           for line in token.content.splitlines())):
                yield f"{name}: a diagram drawn in text; write it as a mermaid block"
    if charts:
        parsed = subprocess.run(["node", HERE / "parse_mermaid.mjs"], input=json.dumps(charts),
                                capture_output=True, text=True)
        if parsed.returncode:
            yield parsed.stderr.strip()


class QuietHandler(preview.Handler):
    def log_message(self, *args):
        pass


class QuietServer(ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        if not isinstance(sys.exception(), ConnectionError):  # the browser left the page
            super().handle_error(request, client_address)


def screen_problems(out, base):
    """Draw each page that has a diagram on a phone's and a desktop's screen and name what is
    wrong there: a page too wide for the screen, or a diagram's text too small to read."""
    names = [path.relative_to(out).as_posix() for path in sorted(out.rglob("*.html"))
             if "data-diagram" in path.read_text()]
    if not names:
        return
    handler = partial(QuietHandler, base=base, directory=out)
    with QuietServer(("127.0.0.1", 0), handler) as server, sync_playwright() as driver:
        Thread(target=server.serve_forever, daemon=True).start()
        browser = driver.chromium.launch()
        for width in (PHONE, DESKTOP):
            page = browser.new_page(viewport={"width": width, "height": 844},
                                    is_mobile=width == PHONE)
            for name in names:
                route = name.removesuffix("index.html")
                try:
                    page.goto(f"http://127.0.0.1:{server.server_port}{base}/{route}")
                    page.wait_for_function(DRAWN)
                except BrowserError as error:
                    yield f"{name}: a diagram was not drawn: {error.message.splitlines()[0]}"
                    continue
                if page.evaluate(TOO_WIDE, width):
                    yield f"{name}: wider than a {width} px screen"
                size = page.evaluate(TEXT_SIZE)  # None for a diagram without text
                # The browser rounds a box to 1/64 px, which can cost a hair of the size.
                if size is not None and size < SMALLEST - 0.01:
                    yield (f"{name}: diagram text under {SMALLEST} px on a {width} px screen: "
                           f"{size:.1f} px")
        browser.close()
        server.shutdown()


def main():
    base = os.environ.get("DOCS_BASE_PATH", "")
    found = sorted(set(problems(OUT, base)) | set(diagram_problems(CONTENT))
                   | set(screen_problems(OUT, base)))
    for problem in found:
        print(problem, file=sys.stderr)
    if found:
        sys.exit(1)
    print("No dead link or anchor, nothing from another host, no stray backtick, every diagram "
          "parses, fits its screen and can be read.")


if __name__ == "__main__":
    main()
