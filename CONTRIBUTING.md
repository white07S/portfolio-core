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

No build output and no file larger than 5 MB may be tracked. CI checks this, and so can you,
from the repository root:

```sh
python3 scripts/check_tracked_files.py
```

Add or update tests for the behaviour you change. Floats do not hold amounts: clippy denies
`f32` and `f64` in the workspace.

A separate check, `leaks`, scans the code, the commit messages and the pull request text for
secrets and for text that must not go public. `scripts/leakscan.py` is the part you can run
locally; see the next section.

## Decision-turn checks

From the repository root, with `just`, `uv`, and the pinned Rust toolchain installed:

```sh
# Keep build and install output inside this working copy.
export CARGO_TARGET_DIR="$PWD/rust/target"
export CARGO_INSTALL_ROOT="$PWD/rust/target/tools"
export PATH="$CARGO_INSTALL_ROOT/bin:$PATH"
cargo install cargo-deny --version 0.20.2 --locked
cargo install gungraun-runner --version 0.20.1 --locked
# Install Valgrind using your operating system's package manager.
just decision-dependencies
just decision-allocations
just decision-sizes
just decision-instructions
just decision-wall-clock
uv run --no-project --with-requirements scripts/requirements.txt python -m unittest discover -s scripts -p 'test_*.py'
```

Run the workspace clippy command above for the workspace-wide float, clock, lock and wait
lints. The listed APIs include mutexes, reader/writer locks, condition variables, thread
sleep/park calls, barriers, blocking channel receives and lazy/one-time initialization.
The list does not cover every blocking standard-library API. Transport integration tests may
share observations across tasks, with a local lint exemption that explains why.

`rust/dependency-policy.json` classifies **every** workspace member as pure, adapter or tooling.
An added or removed member, duplicate classification or unknown policy field fails. The script
reads Cargo's JSON metadata for coverage; **cargo-deny** resolves and checks each pure crate's
graph with all features and no target filter. Its `rust/deny.toml` allow-list includes only the
current pure crates and their reviewed dependencies. New direct or transitive dependencies,
including an edge into an adapter, fail until reviewed. Normal and build dependencies count;
dev-dependencies do not. This checks crate boundaries, not standard-library I/O inside functions.

The policy's `dependents` entry fixes the direction between pure crates: for each crate it names,
only the listed pure crates may depend on it. Only `node` may use `bus`, and no pure crate may use
`node` or `inbox`. The script reads these direct edges from Cargo's metadata; dev-dependencies do
not count.

The development-only `decision-checks` package in `rust/benches` shares workloads between the
allocation tests and benchmarks. `allocation-counter` measures the current thread's total
allocations, including those freed during the closure. A negative test proves that the helper
rejects an allocation. The fixed-point and seven ID operations run 1,000 times each. ID and
market-data size pins reuse the existing tests in their owning crates; the memory layout is
not a wire format.

Whole turns run through the test engines in `rust/crates/node/tests/engines`, which book fills
into bounded partitions. `rust/benches/turn.rs` measures an applied turn, a turn rolled back
after booking, and a full book, ledger, output list, controls partition and a failed timer turn.
Replay and the commit runner are checked in the `node-runtime` tests. The instruction counts cover
the applied turn, the rolled-back turn and, separately, one copy of the same state, which holds
63 ledger entries and lots and 64 armed timers. A turn copies the state once, a failed turn twice.
The counts are for these test engines and sizes, not for your engines.

`rust/benches/collisions.rs` counts the execution ledger's worst case: 32 entries whose ids all
collide, one lookup that finds, one that does not, and a recording that drops an aged entry. Its
ids are the ones the ledger's unit test uses.

`turn.rs` is compiled into the benchmarks and tests, not into the `decision-checks` library.
Generic functions are compiled in the crate that calls them, so a new caller in the library can
change what is inlined into its other workloads and move their counts. Put a new family of
workloads in its own file in the same way.

### Updating the instruction baseline

`rust/benches/baseline.rs` commits absolute Callgrind `Ir` ceilings for each workload, the
Valgrind version, and the hosted runner image and image version used to measure them. The gate
works on a fresh checkout, without a previous run's cache. Use the pinned Rust toolchain and
Gungraun versions, the default release profile and generic CPU settings (no `target-cpu=native`).
CI uses `ubuntu-24.04` and its packaged Valgrind; package versions are not pinned because old
packages can disappear. The job prints `valgrind --version`.

The benchmark checks the Valgrind **major and minor** version before collecting counts. With
`CI` set, a mismatch fails and asks for a new baseline; counts from different versions are
never gated against one another. Locally, a mismatch prints a notice and reports counts without
ceilings. An unreadable or malformed version fails in either environment. Patch differences
are accepted. The `rust` job runs allocation tests, version-policy tests and existing size pins
as part of `cargo test --workspace`; `decision-rules` does not repeat those tests.

1. Measure on the GitHub-hosted `ubuntu-24.04` runner used by `decision-rules`, never from a
   developer-machine run. Its successful instruction step is sufficient when the existing
   version and ceilings still fit. The initial hosted measurements are linked in `baseline.rs`.
2. For a tool-version change or a deliberate workload change that exceeds the old ceilings,
   temporarily replace the instruction step's command on the PR branch with:
   `env -u CI cargo bench -p decision-checks --bench instructions --locked -- --callgrind-limits=ir=1000000000`.
   This is a measurement run only, not a passing gate. Keep the runner and tool installation
   steps unchanged. Investigate any increase before accepting it.
3. From that hosted run's log, record the Valgrind version, runner image/version (in **Set up
   job**), run URL and observed counts in `baseline.rs`. Set each ceiling to the count plus 5%
   (rounded up). Explain any increase in the PR; never
   refresh the baseline automatically.
4. Restore the normal instruction step with no override, commit the baseline with the
   code/toolchain change, and require a successful hosted gate on the final revision. A green
   measurement run alone is not validation.

`just decision-wall-clock` records elapsed nanoseconds for the same workloads; it has no
performance threshold. CI keeps the result in its job log. For a release, run it on a quiet
machine and include the result, tool versions and machine details in the release measurements.

### Proving that the gates reject a violation

These temporary mutations were checked against the unchanged primitive implementations when
the gates were introduced. Restore each mutation before running the passing checks again;
never commit a probe or raise a ceiling merely to pass it.

| Gate | Deliberate violation | Observed failure |
|---|---|---|
| Workspace coverage | Remove `ids` from the policy | `unclassified=['ids']` |
| Dependency boundary | Add `tokio` as a normal dependency of `ids` | cargo-deny rejects `contracts → ids → tokio` as not allowed |
| Dependency direction | Add `inbox` as a normal dependency of `timers` | `timers must not depend on inbox` |
| Locks | Return `std::sync::Mutex<()>` from a public function in `money` | clippy reports a disallowed type |
| Sleeps | Call `std::thread::sleep(Duration::ZERO)` in `money` | clippy reports a disallowed method |
| Allocations | Allocate and drop a black-boxed 32-byte vector in the arithmetic workload | 1,000 total allocations, zero retained; the zero-allocation test fails |
| ID sizes | Add a byte field to each ID wrapper | All seven existing size pins fail (for example 34 instead of 33 bytes) |
| Instructions | Add 1,000 black-boxed loop iterations to the arithmetic workload | 4,418 instructions exceed the committed ceiling of 436; benchmark exits 3 |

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
