# Documentation site

The repository's documentation as one static site with search, built with
[Fumadocs](https://fumadocs.dev) on Next.js. No text is written here a second time: the pages are
generated from the files below on every build. Nothing in this folder publishes the site.

## Build and preview

You need Node 22 (22.15 or later; `.nvmrc` has the version used here),
[`uv`](https://docs.astral.sh/uv/) and [`just`](https://just.systems). From the repository's root:

```sh
just docs
```

It installs the locked packages, runs the generator's tests, generates the pages, builds the site
into `docs-site/out/` and fails on a dead internal link or anchor, on anything the pages would
load from another host, on a backtick left as text, on a diagram drawn in text, on a Mermaid
block that does not parse and, on a 390 px and a 1912 px screen, on a page that a diagram makes
too wide and on diagram text under 12 px. The first run downloads packages and the headless Chromium that
[Playwright](https://playwright.dev/python/) uses for the last checks (if the browser does not
start, its system libraries are missing: see Playwright's `install-deps`); the built site needs no
other host.

Pull requests that change `README.md`, `CHANGELOG.md`, `docs/**`, a crate README
(`rust/crates/*/README.md`), a config schema (`rust/crates/*/config-schema.json`) or `docs-site/**`
run the same build and checks in the `docs-check` workflow. It uses the Node version in `.nvmrc`
and installs locked packages with `npm ci --ignore-scripts`. The job has read-only repository
permissions, uses no secrets and publishes nothing. It also runs when its workflow file changes;
pull requests that change none of these paths skip it.

Look at the result at <http://127.0.0.1:3000/> (`PORT` picks another port):

```sh
cd docs-site
npm run preview
```

`npm run dev` serves the pages with reload while you change the app. Run it again after editing a
source document.

| Variable | Meaning | Default |
|---|---|---|
| `DOCS_BASE_PATH` | path the site is served under, for example `/portfolio-core`; set it for both the build and the preview | empty (the root) |
| `DOCS_REPOSITORY_URL` | where links to files without a page lead | this repository on GitHub |

## What is generated from what

| Source | Pages |
|---|---|
| `README.md` | the landing page (the text before the first section); a page for each section that has no guide of its own: Quick start and Configuration under Guides, Versioning and Licence under Documentation |
| `docs/guides/*.md` that `README.md` links to | one page per guide, under Guides (Deployment, Extending, Contributing) or Documentation (the rest). A guide named like a README section is that section's page |
| `docs/architecture.md` | Concepts: an overview and one page per top-level section |
| `docs/design/*.md` | One page per proposal under Design in Documentation |
| `rust/crates/*/README.md` | Reference: one page per crate |
| `rust/crates/*/config-schema.json` | Reference: one settings page per schema: key, type, required, bounds and meaning |
| `CHANGELOG.md` | Changelog |

A setting's type, default, bounds and meaning come from its schema alone. Relative links and anchors become site routes; a link to a file that has no page leads to
the file in the repository, and a link to a file or heading that does not exist fails the build.
Pages are plain Markdown, so `<=` and `{` need no escaping, and the lines rustdoc hides are left
out of Rust examples.

The generated pages (`content/`) and the build output are not tracked.

## Diagrams

Write a diagram as a ```` ```mermaid ```` block in the source document; GitHub draws it too. The
site draws it in the browser in the page's colours. A wide diagram shrinks to its column until its
text is 12 px, and then scrolls inside its frame. A code block without a language (or `text`) that
holds box-drawing characters or long arrows, or is a chain of arrows such as `a -> b -> c`, fails
the check.

## Where things are

- `generate.py`: sources to `content/`. A new README section or guide goes under Documentation
  unless `GUIDES` lists it.
- `app/global.css`: the accent colour, one pair of tokens for the light and the dark scheme
  (`app/icon.svg` repeats the light mark colour, as an icon cannot read the tokens).
- `components.tsx`: the cards on the landing page.
- `mermaid.tsx`: draws the Mermaid blocks.
- `check_site.py`: the check of the site; `parse_mermaid.mjs` parses its Mermaid blocks.

Python packages are pinned in `requirements.txt`, compiled from `requirements.in` with
`uv pip compile requirements.in --generate-hashes --universal -o requirements.txt`.
