"""Write the site's pages into `content/` from the repository's own documentation.

Sources: README.md, the guides it links to under docs/guides/, docs/architecture.md, docs/design/,
CHANGELOG.md, each crate's README.md and each config-schema.json. A README section that has a
guide of the same name is a summary: the guide is the section's page. Pages are plain Markdown (`.md`), not MDX, so text such as `<=` or `{` stays
text. A relative link or anchor becomes a site route, or a link to the file in the repository
where no page exists for it. A link to a file or heading that does not exist stops the run.
"""

from dataclasses import dataclass
import json
import os
from pathlib import Path
import posixpath
import re
import shutil
import sys
from urllib.parse import unquote, urlsplit

from markdown_it import MarkdownIt
from mdformat.plugins import PARSER_EXTENSIONS
from mdformat.renderer import MDRenderer
from mdit_py_plugins.anchors import anchors_plugin

ROOT = Path(__file__).resolve().parents[1]
CONTENT = Path(__file__).resolve().parent / "content"
sys.path.insert(0, str(ROOT / "scripts"))

# The schema walk is the one CI already checks.
import check_config_reference as reference  # noqa: E402

REPOSITORY = os.environ.get("DOCS_REPOSITORY_URL", "https://github.com/white07S/portfolio-core")
# README sections listed under the Guides tab, by sidebar group; the others are Documentation.
GUIDES = {"Get started": ["quick-start"], "Run it": ["configuration", "deployment", "contributing", "extending"]}
GUIDE_FOLDER = "docs/guides"
# Fence tags that rustdoc reads as Rust.
RUSTDOC = {"rust", "compile_fail", "should_panic", "no_run", "ignore"}
ID_MARK = "HEADINGID{}END"


def markdown():
    """A CommonMark and GFM parser that writes Markdown back and gives headings GitHub's ids."""
    parser = MarkdownIt(renderer_cls=MDRenderer)
    parser.options["parser_extension"] = [PARSER_EXTENSIONS["gfm"]]
    parser.options["mdformat"] = {}  # the extensions read their settings here
    PARSER_EXTENSIONS["gfm"].update_mdit(parser)
    parser.use(anchors_plugin, max_level=6)
    return parser


@dataclass
class Page:
    file: str  # under content/, without the suffix
    source: str  # repository path of the Markdown it comes from
    title: str
    tokens: list
    promote: int = 0  # how many levels its headings move up

    @property
    def route(self):
        parts = [part for part in self.file.split("/") if not part.startswith("(")]
        if parts[-1] == "index":
            parts.pop()
        return "/" + "".join(part + "/" for part in parts)


def title_of(inline):
    return "".join(child.content for child in inline.children
                   if child.type in ("text", "code_inline"))


def sections(tokens, level):
    """(heading, inline, body) of each heading of `level`; the first is what precedes them all."""
    starts = [index for index, token in enumerate(tokens)
              if token.type == "heading_open" and token.level == 0 and token.tag == f"h{level}"]
    parts = [(None, None, tokens[:starts[0] if starts else len(tokens)])]
    for start, end in zip(starts, starts[1:] + [len(tokens)]):
        parts.append((tokens[start], tokens[start + 1], tokens[start + 3:end]))
    return parts


def linked_guides(source, tokens, folder):
    """The Markdown files in `folder` that `tokens`, written in `source`, link to, in order."""
    found = []
    for token in tokens:
        for child in token.children or []:
            if child.type != "link_open":
                continue
            url = urlsplit(child.attrGet("href"))
            if url.scheme or url.netloc or not url.path:
                continue
            target = posixpath.normpath(posixpath.join(posixpath.dirname(source), url.path))
            if posixpath.dirname(target) == folder and target.endswith(".md"):
                found.append(target)
    return list(dict.fromkeys(found))


def split_title(tokens):
    """The level-1 heading's text and everything else."""
    for index, token in enumerate(tokens):
        if token.type == "heading_open" and token.tag == "h1":
            return title_of(tokens[index + 1]), tokens[:index] + tokens[index + 3:]
    raise ValueError("no level-1 heading")


class Site:
    def __init__(self):
        self.pages = []
        self.environments = {}
        self.anchors = {}  # source path -> {anchor: route with fragment}
        self.routes = {}  # source path -> route of the file's first page
        self.summaries = []  # (source, tokens) of sections without a page, whose links must hold

    def read(self, source):
        environment = {}
        tokens = markdown().parse((ROOT / source).read_text(), environment)
        self.environments[source] = environment
        self.anchors[source] = {}
        return tokens

    def add(self, page, heading=None):
        """`heading` is the one that became the page's title; links to it open the page."""
        self.pages.append(page)
        self.routes.setdefault(page.source, page.route)
        anchors = self.anchors[page.source]
        if heading is not None:
            anchors[heading.attrGet("id")] = page.route
        for token in page.tokens:
            if token.type == "heading_open":
                anchors[token.attrGet("id")] = f"{page.route}#{token.attrGet('id')}"

    def whole(self, file, source):
        tokens = self.read(source)
        title, body = split_title(tokens)
        self.add(Page(file, source, title, body))
        first = next((token for token in tokens if token.type == "heading_open"), None)
        self.anchors[source][first.attrGet("id")] = self.routes[source]

    def guide(self, file_of, source):
        self.whole(file_of(posixpath.splitext(posixpath.basename(source))[0]), source)

    def split(self, source, intro_file, file_of, guides=None):
        """One page for the text before the first level-2 heading and one for each such heading.

        With `guides`, a folder, each guide there that the text or a section links to is a page
        too, after it. A section whose guide has its name gets no page of its own: links to its
        heading open the guide.
        """
        tokens = self.read(source)
        title, body = split_title(tokens)
        (_, _, intro), *rest = sections(body, 2)
        self.add(Page(intro_file, source, title, intro))
        self.anchors[source][tokens[0].attrGet("id")] = self.routes[source]
        files = []

        def add_guides(linked):
            for guide in linked:
                if guide not in self.routes:
                    self.guide(file_of, guide)
                    files.append(self.pages[-1].file)

        add_guides(linked_guides(source, intro, guides))
        for heading, inline, content in rest:
            slug = heading.attrGet("id")
            linked = linked_guides(source, content, guides)
            own = f"{guides}/{slug}.md"
            if own in linked:
                add_guides([own])
                self.anchors[source][slug] = self.routes[own]
                self.summaries.append((source, content))
            else:
                file = file_of(slug)
                self.add(Page(file, source, title_of(inline), content, promote=1), heading)
                files.append(file)
            add_guides(linked)
        return files

    def link(self, source, href):
        """Where a link written in `source` leads on the site."""
        url = urlsplit(href)
        if url.scheme or url.netloc:
            return href
        fragment = unquote(url.fragment)
        target = source
        if url.path:
            target = posixpath.normpath(posixpath.join(posixpath.dirname(source), unquote(url.path)))
        if target in self.routes:
            if not fragment:
                return self.routes[target]
            if fragment not in self.anchors[target]:
                raise ValueError(f"{source}: no heading '#{fragment}' in {target}")
            return self.anchors[target][fragment]
        schema = re.fullmatch(r"rust/crates/([^/]+)/config-schema\.json", target)
        if schema and (ROOT / target).is_file():
            return f"/reference/settings/{schema[1]}/"
        if target.startswith("..") or not (ROOT / target).exists():
            raise ValueError(f"{source}: dead link '{href}'")
        kind = "tree" if (ROOT / target).is_dir() else "blob"
        return f"{REPOSITORY}/{kind}/main/{target}" + (f"#{url.fragment}" if url.fragment else "")

    def check_summaries(self):
        for source, tokens in self.summaries:
            for token in tokens:
                for child in token.children or []:
                    if child.type == "link_open":
                        self.link(source, child.attrGet("href"))

    def render(self, page):
        ids = []
        for index, token in enumerate(page.tokens):
            if token.type == "heading_open":
                token.tag = f"h{int(token.tag[1]) - page.promote}"
                token.markup = "#" * int(token.tag[1])
                mark = markdown().parseInline(ID_MARK.format(len(ids)))[0].children[0]
                page.tokens[index + 1].children.append(mark)
                ids.append(token.attrGet("id"))
            elif token.type == "fence":
                rust_fence(token)
            for child in token.children or []:
                if child.type == "link_open":
                    child.attrSet("href", self.link(page.source, child.attrGet("href")))
                    child.meta = {}  # written inline: a reference definition may be elsewhere
                elif child.type == "image":
                    raise ValueError(f"{page.source}: images are not supported yet")
        parser = markdown()
        text = parser.renderer.render(page.tokens, parser.options,
                                      {**self.environments[page.source]})
        for number, anchor in enumerate(ids):
            text = text.replace(ID_MARK.format(number), f" [#{anchor}]")
        return text


def rust_fence(token):
    """Highlight rustdoc's examples as Rust, without the lines rustdoc hides."""
    tags = [tag.strip() for tag in token.info.split(",")]
    if tags[0] not in RUSTDOC:
        return
    token.info = "rust"
    kept = []
    for line in token.content.splitlines(keepends=True):
        stripped = line.strip()
        if stripped == "#" or stripped.startswith("# "):
            continue
        if stripped.startswith("##"):
            line = line.replace("##", "#", 1)
        kept.append(line)
    token.content = "".join(kept)


def plain(text):
    """Plain text as Markdown: CommonMark lets any ASCII punctuation be escaped."""
    return re.sub(r"([!-/:-@\[-`{-~])", r"\\\1", " ".join(text.split()))


def description(text):
    """A schema's description is Markdown already (a Rust doc comment); keep it on one line."""
    return " ".join(text.split()).replace("|", "\\|")


def code(text):
    return "`" + text.replace("|", "\\|") + "`"


def bounds(schema):
    """The limits the schema itself states for one value."""
    found = [f"{label} {code(str(schema[key]))}" for key, label in (
        ("minimum", "min"), ("exclusiveMinimum", "above"), ("maximum", "max"),
        ("exclusiveMaximum", "below"), ("minLength", "min length"), ("maxLength", "max length"),
        ("minItems", "min items"), ("maxItems", "max items"), ("pattern", "pattern"),
        ("format", "format"),
    ) if key in schema]
    return ", ".join(found)


def settings_page(schema, prefix):
    rows = ["| Key | Type | Required | Bounds | Meaning |", "|---|---|---|---|---|"]
    for option, (kind, default, value) in reference.options(schema, prefix).items():
        required = {"required": "yes", "none": "no"}.get(default)
        required = required or f"no, default {code(default)}"
        meaning = description(value.get("description", ""))
        rows.append(f"| {code(option)} | {plain(kind)} | {required} | {bounds(value)} "
                    f"| {meaning} |")
    intro = description(schema.get("description", ""))
    return f"{intro}\n\n" + "\n".join(rows) + "\n"


def write(file, title, body):
    path = CONTENT / f"{file}.md"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"---\ntitle: {json.dumps(title)}\n---\n\n{body}")


def meta(folder, **values):
    path = CONTENT / folder / "meta.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(values, indent=2) + "\n")


def main():
    site = Site()
    documentation = "(documentation)"
    guides = {slug for group in GUIDES.values() for slug in group}
    readme = site.split(
        "README.md", f"{documentation}/index",
        lambda slug: f"guides/{slug}" if slug in guides else f"{documentation}/{slug}",
        guides=GUIDE_FOLDER)
    concepts = f"{documentation}/concepts"
    architecture = site.split("docs/architecture.md", f"{concepts}/index",
                              lambda slug: f"{concepts}/{slug}")
    design = f"{documentation}/design"
    proposals = sorted(ROOT.glob("docs/design/*.md"))
    for path in proposals:
        site.whole(f"{design}/{path.stem}", path.relative_to(ROOT).as_posix())
    site.whole("changelog/index", "CHANGELOG.md")
    crates = sorted(path.parent.name for path in ROOT.glob("rust/crates/*/README.md"))
    for crate in crates:
        site.whole(f"reference/{crate}", f"rust/crates/{crate}/README.md")

    site.check_summaries()
    shutil.rmtree(CONTENT, ignore_errors=True)
    for page in site.pages:
        write(page.file, page.title, site.render(page))

    settings = []
    for path in sorted(ROOT.glob("rust/crates/*/config-schema.json")):
        crate = path.parent.name
        settings.append(crate)
        write(f"reference/settings/{crate}", f"{crate} settings",
              settings_page(json.loads(path.read_text()), reference.prefix(crate)))

    lists = (("Crates", crates, ""), ("Settings", settings, "settings/"))
    write("reference/index", "Reference", "".join(
        f"## {heading}\n\n" + "".join(f"- [{crate}](/reference/{below}{crate}/)\n"
                                      for crate in names) + "\n"
        for heading, names, below in lists))

    def name(file):
        return file.rsplit("/", 1)[1]

    meta("", pages=[documentation, "guides", "reference", "changelog"])
    meta(documentation, title="Documentation", root=True, pages=[
        "index", *(name(file) for file in readme if file.startswith(documentation)),
        "---Concepts---", "...concepts", "---Design---", "...design"])
    meta(concepts, pages=["index", *map(name, architecture)])
    meta(design, pages=[path.stem for path in proposals])
    grouped = []
    for group, slugs in GUIDES.items():
        grouped += [f"---{group}---", *(slug for slug in slugs if f"guides/{slug}" in readme)]
    meta("guides", title="Guides", root=True, pages=grouped)
    meta("reference", title="Reference", root=True,
         pages=["index", "---Crates---", *crates, "---Settings---", "...settings"])
    meta("reference/settings", pages=settings)
    meta("changelog", title="Changelog", root=True, pages=["index"])
    print(f"Wrote {len(site.pages) + len(settings) + 1} pages.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError) as error:
        print(f"page generation failed: {error}", file=sys.stderr)
        sys.exit(1)
