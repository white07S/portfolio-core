import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import check_site
import generate


class Pages(unittest.TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        (root / "docs").mkdir()
        (root / "LICENSE").write_text("")
        (root / "docs/a.md").write_text(
            "# A\n\n[top](#a) [there](#two-parts) [file](../LICENSE)\n\n## Two parts\n\n"
            "### Deeper\n\n```rust,no_run\n# use hidden;\n#\n## kept\nshown();\n```\n\n"
            "| x |\n|---|\n| a <= b |\n")
        original, generate.ROOT = generate.ROOT, root
        self.addCleanup(setattr, generate, "ROOT", original)
        self.site = generate.Site()
        self.site.split("docs/a.md", "x/index", lambda slug: f"x/{slug}")

    def test_split_page_rewrites_links_and_keeps_the_heading_ids(self):
        intro, part = (self.site.render(page) for page in self.site.pages)
        self.assertIn("[top](/x/)", intro)
        self.assertIn("[there](/x/two-parts/)", intro)
        self.assertIn(f"[file]({generate.REPOSITORY}/blob/main/LICENSE)", intro)
        self.assertIn("## Deeper [#deeper]", part)
        self.assertIn("```rust\n# kept\nshown();\n```", part)
        self.assertIn("a <= b", part.replace("\\<", "<"))

    def test_a_dead_link_or_anchor_is_refused(self):
        for href in ("missing.md", "#missing", "../LICENSE/x", "../../outside"):
            with self.subTest(href), self.assertRaises(ValueError):
                self.site.link("docs/a.md", href)


    def test_a_guide_is_the_page_of_the_section_it_expands(self):
        root = generate.ROOT
        (root / "docs/guides").mkdir()
        (root / "R.md").write_text(
            "# R\n\n[all](docs/guides/list.md)\n\n## Run\n\n[more](docs/guides/run.md)\n\n"
            "## Keep\n\n[run](#run)\n")
        (root / "docs/guides/run.md").write_text("# Run\n\nThe long text.\n")
        (root / "docs/guides/list.md").write_text("# List\n\n[back](../../R.md#run)\n")
        site = generate.Site()
        files = site.split("R.md", "index", str, guides="docs/guides")
        self.assertEqual(files, ["list", "run", "keep"])
        self.assertEqual([page.source for page in site.pages],
                         ["R.md", "docs/guides/list.md", "docs/guides/run.md", "R.md"])
        _, listed, _, kept = (site.render(page) for page in site.pages)
        self.assertIn("[back](/run/)", listed)
        self.assertIn("[run](/run/)", kept)

    def test_design_pages_are_listed_and_linked_from_concepts(self):
        root = generate.ROOT
        (root / "README.md").write_text("# Project\n")
        (root / "CHANGELOG.md").write_text("# Changes\n")
        (root / "docs/architecture.md").write_text(
            "# Architecture\n\n[plan](design/node.md#steps)\n\n## Adapters\n\n### Ports\n")
        crate = root / "rust/crates/node"
        crate.mkdir(parents=True)
        (crate / "README.md").write_text("# Node\n\n## Production\n")
        (root / "docs/design").mkdir()
        (root / "docs/design/node.md").write_text(
            "# Node\n\n## Steps\n\n[ports](../architecture.md#ports) "
            "[chain](../../rust/crates/node/README.md#production)\n")
        with patch.object(generate, "CONTENT", root / "content"):
            generate.main()
        docs = root / "content/(documentation)"
        self.assertIn("...design", json.loads((docs / "meta.json").read_text())["pages"])
        self.assertEqual(json.loads((docs / "design/meta.json").read_text())["pages"], ["node"])
        self.assertIn("[plan](/design/node/#steps)", (docs / "concepts/index.md").read_text())
        proposal = (docs / "design/node.md").read_text()
        self.assertIn("[ports](/concepts/adapters/#ports)", proposal)
        self.assertIn("[chain](/reference/node/#production)", proposal)

    def test_a_dead_link_in_a_section_without_a_page_is_refused(self):
        root = generate.ROOT
        (root / "docs/guides").mkdir()
        (root / "R.md").write_text("# R\n\n## Run\n\n[more](docs/guides/run.md) [x](gone.md)\n")
        (root / "docs/guides/run.md").write_text("# Run\n")
        site = generate.Site()
        site.split("R.md", "index", str, guides="docs/guides")
        with self.assertRaises(ValueError):
            site.check_summaries()


class SettingsPage(unittest.TestCase):
    def test_each_row_takes_type_default_bounds_and_meaning_from_the_schema(self):
        schema = {
            "description": "The settings.",
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "a | b"},
                "size": {"type": "integer", "default": 8, "minimum": 1, "maximum": 64,
                         "description": "the\n`size`"},
                "limit": {"anyOf": [{"$ref": "#/$defs/Limit"}, {"type": "null"}]},
            },
            "$defs": {"Limit": {"type": "integer", "description": "the limit"}},
        }
        page = generate.settings_page(schema, "x")
        self.assertTrue(page.startswith("The settings.\n\n"))
        self.assertEqual(page.splitlines()[4:], [
            "| `x.name` | string | yes | min length `1` | a \\| b |",
            "| `x.size` | integer | no, default `8` | min `1`, max `64` | the `size` |",
            "| `x.limit` | integer | no |  | the limit |",
        ])


class BuiltSite(unittest.TestCase):
    def test_dead_links_anchors_and_other_hosts_are_named(self):
        with TemporaryDirectory() as folder:
            out = Path(folder)
            (out / "index.html").write_text(
                '<h2 id="here"></h2><a href="/base/#here">ok</a><a href="/base/#gone">x</a>'
                '<a href="/base/none/">x</a><a href="/other">x</a>'
                '<script src="https://example.com/a.js"></script>')
            found = "\n".join(check_site.problems(out, "/base"))
        for text in ("dead anchor: /base/#gone", "dead link: /base/none/",
                     "outside the base path: /other", "another host"):
            self.assertIn(text, found)
        self.assertEqual(found.count("\n"), 3)

    def test_a_backtick_left_as_text_is_named(self):
        with TemporaryDirectory() as folder:
            out = Path(folder)
            (out / "index.html").write_text(
                "<p>The `data` section</p><pre><code>`kept`</code></pre>")
            self.assertEqual(list(check_site.problems(out, "")),
                             ["index.html: literal backtick: The `data` section"])


class Diagrams(unittest.TestCase):
    def problems(self, markdown):
        with TemporaryDirectory() as folder:
            (Path(folder) / "a.md").write_text(markdown)
            return list(check_site.diagram_problems(Path(folder)))

    def test_a_diagram_drawn_in_text_is_named(self):
        for drawing in ("a ──▶ b", "A --Start--> B", "└── money", "data -> strategy -> risk",
                        "your program\n  → venue port"):
            with self.subTest(drawing):
                self.assertIn("drawn in text", self.problems(f"```text\n{drawing}\n```\n")[0])
        self.assertEqual(self.problems("```\nfn size(book: &Book) -> u64\n```\n"), [])

    def test_a_chain_of_arrows_on_one_line_beside_other_text_is_named(self):
        block = "step(state, input) -> (state, outputs)\n\nadmit -> step -> append -> commit\n   no I/O"
        self.assertIn("drawn in text", self.problems(f"```text\n{block}\n```\n")[0])
        hyphens = "data-engine -> risk-engine -> controls-engine"
        self.assertIn("drawn in text", self.problems(f"```text\n{hyphens}\n```\n")[0])
        signatures = "fn size(book: &Book) -> u64\nfn step(state: State) -> (State, Outputs)"
        self.assertEqual(self.problems(f"```text\n{signatures}\n```\n"), [])

    def test_a_mermaid_block_that_does_not_parse_is_named(self):
        self.assertEqual(self.problems('```mermaid\nflowchart LR\n  a["x"] -- y --> b\n```\n'), [])
        found = self.problems("```mermaid\nflowchart LR\n  a -->\n```\n")
        self.assertIn("a.md", found[0])


class Screens(unittest.TestCase):
    def problems(self, box, drawing='<svg width="900"></svg>'):
        with TemporaryDirectory() as folder:
            (Path(folder) / "index.html").write_text(
                '<meta name="viewport" content="width=device-width, initial-scale=1">'
                f'<header>h</header><div data-diagram {box}>{drawing}</div>')
            return list(check_site.screen_problems(Path(folder), "/base"))

    def test_a_diagram_that_widens_the_page_is_named(self):
        self.assertEqual(self.problems(""), ["index.html: wider than a 390 px screen"])
        self.assertEqual(self.problems('style="overflow-x: auto"'), [])

    def test_diagram_text_scaled_too_small_is_named(self):
        drawing = ('<svg viewBox="0 0 700 20" style="width: 350px">'
                   '<text y="15" font-size="14">a</text></svg>')
        self.assertEqual(self.problems("", drawing), [
            f"index.html: diagram text under 12 px on a {width} px screen: 7.0 px"
            for width in (390, 1912)])


if __name__ == "__main__":
    unittest.main()
