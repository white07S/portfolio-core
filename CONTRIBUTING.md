# Contributing

Thank you for helping. This page says how to build and test the project, what a commit and a
pull request should look like, and how a change lands. Everything in this repository is public:
write code, comments, commit messages and pull request text for a stranger who uses the project,
and keep out anything private to one deployment (hostnames, paths, accounts, real figures,
secrets). A need that only one program has becomes a configuration option or an extension point
with a neutral default.

## Toolchain

The Rust workspace is in `rust/`. `rust/rust-toolchain.toml` pins the toolchain (with `rustfmt`
and `clippy`); with [rustup](https://rustup.rs) installed, it is fetched on first use. Run the
commands below from `rust/`:

```sh
cd rust
```

## What CI runs

A pull request must pass these, so run them before you push:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Tests include the doc-tests, so the README's example is run too. CI also builds the fuzz target
(its own workspace) and runs the decoder's never-panics properties with more cases:

```sh
(cd fuzz && cargo build --locked)
PROPTEST_CASES=20000 cargo test -p session-uds --locked --lib -- never_panics
```

Add or update tests for the behaviour you change. Floats do not hold amounts: clippy denies
`f32` and `f64` in the workspace.

A separate check, `leaks`, scans the code, the commit messages and the pull request text for
secrets and for text that must not go public. `scripts/leakscan.py` is the part you can run
locally; see the next section.

## Commits

One coherent change per commit, with a message of this form:

```text
<area>: <what changed, imperative, at most 72 characters>

<optional: one to three short lines on why, for a user of the project>
```

For example `session: refuse a logon with a repeated peer` or `docs: add a systemd example`.
Do not add trailers that credit a tool or a person (`Co-authored-by`, `Signed-off-by`, session
links, "Generated with" lines); CI rejects them. Mention an issue of this repository as `#12`.

A commit-message hook refuses such a message before the commit is made. Install it once per
clone, from the repository root:

```sh
git config core.hooksPath .githooks
```

It needs `python3` and `git`.

## Pull requests

- Branch from `main`; name the branch `<area>-<short-topic>`. Do not commit to `main`.
- Start the description with `Closes #<issue>` when there is one, then use this layout:
  Summary, Why (what a user gains), How to use (with placeholder values), Tests, Breaking
  changes, and Changelog (one line).
- Keep the diff to one change. Do not mix a feature with renaming or reformatting.
- Say which existing code you reused or extended, or that nothing fit.

A maintainer reviews every pull request. Review is about the code and its users: correctness,
tests, the public API, documentation and compatibility. A pull request lands once CI is green
and a maintainer approves it; it is merged as a fast-forward, so the commits you push are the
commits that appear on `main`. Rebase on `main` if it has moved, and keep each commit message
in the form above, because it will not be rewritten.

## Licence

By contributing you agree that your contribution is licensed under the Apache License,
Version 2.0, like the rest of the project (see `LICENSE`).
