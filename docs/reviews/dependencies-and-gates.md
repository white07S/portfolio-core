# Audit: dependency direction and mandatory gates

Subject: every crate under `rust/crates` (and the `benches` and `tests` members) at commit
`bcd9dfdbcf03f70579846adb6728a1da70718136`, compared with [architecture.md](../architecture.md)
and [`rust/dependency-policy.json`](../../rust/dependency-policy.json). Toolchain 1.97.1,
cargo-deny 0.20.2. Nothing under `rust/` was changed.

## Summary

| Id | Severity | Finding | Proposed item |
|---|---|---|---|
| [F1](#f1) | blocks v0.2.0 | "A program that skips a check does not compile" holds for the shipped production chain only | state the guarantee's limits where it is claimed |
| [F2](#f2) | should be fixed | `Production::try_new` accepts risk policies that differ from those the control register was checked against | bind the chain to the checked policies |
| [F3](#f3) | should be fixed | No end-to-end run puts the production chain and its guard in front of the venue client | run the adapters' acceptance through the production chain |
| [F4](#f4) | should be fixed | The dependency tables in the architecture document disagree with the crates | correct the tables |
| [F5](#f5) | should be fixed | Several stated direction rules pass the dependency gate when broken | extend the policy and its script |
| [F6](#f6) | note | The default branch's rules name no required status check | require the `ci` jobs |
| [F7](#f7) | note | The test that `Dispatch` cannot be forged would pass on any compile error | pin the error code |
| [F8](#f8) | note | A proof does not say which risk or controls state issued it | document it, or tie proofs to a node |
| [F9](#f9) | note | The guard's verdict does not expire if a port keeps the `Dispatch` | state the port's duty in its contract |
| [F10](#f10) | note | The production chain does not run the first barrier's checks before the strategy | correct the description, or run them |

**Result.** No dependency edge on this commit breaks the direction the policy enforces, and the
production chain has no path found that sends a place command without the risk check, controls'
clearance and recheck, and the dispatch guard. The gaps are in how far those guarantees reach (F1, F2)
and in what keeps them true (F3, F5, F6).

"Blocks v0.2.0" means that releasing as things stand would publish a safety statement that is not
true. The smallest fix for F1 is text.

## Method

**Tier:** the node owns durable state (journal, outbox) and its commands move money.

**Not covered:** state ownership, recovery and failure handling (a separate audit), memory safety,
vulnerabilities, the security of the HTTP and broker links, authentication of operator and
approval inputs, and the correctness of each limit's arithmetic.

**Checks run** on the subject commit:

| Check | Result |
|---|---|
| `cargo fmt --all --check` | passed |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | passed |
| `cargo test --workspace --locked` | passed: 1287 tests, 61 ignored |
| `scripts/check_decision_dependencies.py` | passed |
| `python -m unittest discover -s scripts -p 'test_*.py'` | passed |
| `scripts/check_tracked_files.py` | passed |
| `scripts/check_config_reference.py` | passed |

Not run: the ignored tests that need PostgreSQL and NATS, and the instruction-count and
wall-clock benchmarks.

**Probes** were temporary tests and manifest edits in a throwaway copy of the workspace. Each
finding says whether it was run or only read.

## Dependency direction

Actual edges are normal and build dependencies from `cargo metadata --no-deps --locked`.

### Statements and what enforces them

"Policy coverage" is the script's rule that every member is classified exactly once. "Allow-list"
is `rust/deny.toml`, applied by cargo-deny to each pure crate's whole graph. "Dependents" is the
policy's `dependents` map. "Cargo" means the opposite edge already exists, so adding this one
would be a cycle.

| Statement (architecture.md line) | Holds | Enforced by |
|---|---|---|
| every crate is classified (685) | yes | policy coverage |
| no pure crate reaches an adapter, runtime, store, `outbox` (649, 685, 775) | yes | allow-list |
| `node` does not depend on `inbox` (685) | yes | dependents (`inbox: []`) |
| no pure crate depends on `node` (614, 620) | yes | dependents (`node: []`) |
| only `node` uses `bus` (620) | yes | dependents (`bus: [node]`) |
| `cache`, `timers`, `journal` depend on no engine crate (614) | yes | Cargo where an engine already uses them; otherwise **nothing** ([F5](#f5)) |
| `bus` and `cache` have no project dependencies (662, 663) | yes | **nothing** |
| an upstream engine never depends on its consumer (621) | yes | Cargo for existing pairs; otherwise **nothing** |
| `session`, `session-uds`, `venue-access` are no decision-kernel dependency (700) | yes | allow-list for `session-uds` only; `session` and `venue-access` are on it: **nothing** |
| no adapter is a dependency of `node` or an engine (1797, 2105) | yes | allow-list |
| `connector-wire` has no I/O (2104), `ibkr-mapping` performs none (2451), `sim-venue` has none and no async runtime (1789) | yes (manifests and a search for file access) | **nothing**: all three are classified as adapters |
| `journal` and the decision crates perform no I/O (638, 649) | not audited line by line | dependencies: allow-list. Standard-library I/O: **nothing**, as the document says |
| clock reads stay outside decision code (775) | yes | clippy `disallowed_methods`; every member inherits the workspace lints |
| `node-runtime` contains no trading decisions (640) | no counter-example found | **nothing** (a design rule) |
| `backtest` is the only proof crate that reads files (1790) | no: the `example-backtest` binary reads files too | **nothing** |
| `example-strategies` depends on the strategy interface only (1796) | not as listed ([F4](#f4)) | **nothing** |
| the four proof crates are classified as adapter or tool (1798) | no: `venue-contract` is `pure` | **nothing** |

### Crate tables against the crates

Rows not listed here agree with the document: `market-data`, `instruments`, `contracts`,
`orders`, `session`, `session-uds`, `outbox`, `inbox`, `bus`, `cache`, `timers`,
`journal-postgres` and `venue-contract`. The document gives no dependency row for `ids`, `money`,
`clock`, `venue-access`, `approval-http`, `closes-file`, `connector-wire`, `facts-nats`,
`ibkr-mapping`, `notify-http`, `projections-postgres` or the tooling crates; for those only the
policy applies, and all agree with it.

For engine rows the document says it lists the required dependencies and that other base value
crates are fixed with each signature (647), so extra value crates are not differences.

| Crate | Document | Manifest |
|---|---|---|
| `portfolio` | `orders`, `contracts`, `ids`, `money` | also `clock` |
| `journal` | `clock`, `ids`, `money`, `market-data`, `orders` | `clock`, `ids`, `market-data` |
| `strategy-engine` | `cache`, `clock`, `market-data`, `orders` | `market-data` is a dev-dependency only; uses `data-engine`, `portfolio` |
| `controls-engine` | `cache`, `clock`, `risk-engine` | also `data-engine`, `strategy-engine`, `portfolio-engine` (a fact type, in `detector.rs`) |
| `execution-engine`, `risk-engine`, `data-engine`, `portfolio-engine` | required set | required set present, with further crates |
| `node` | listed crates (674) | also `contracts` |
| `node-runtime` | `node`, `journal`, `clock` | also `contracts`, `ids`, `inbox`, `orders` |
| `sim-venue` | nine crates (1789) | also `contracts`, `portfolio` |
| `backtest` | `node-runtime`, `node`, `sim-venue`, `journal`, `market-data` | also `controls-engine`, `data-engine`, `portfolio-engine`, `risk-engine`, `strategy-engine`, `clock`, `contracts`, `ids`, `instruments`, `money`, `orders`, `portfolio`, `timers` |
| `example-strategies` | `strategy-engine`, `market-data`, `orders`, `money` | also `clock`, `contracts`, `data-engine`, `ids`; with the default `tool` feature, `backtest`, `node`, `node-runtime`, `sim-venue`, `journal` |
| `connector-client` | `connector-wire`, `node-runtime`, `orders`, `market-data`, `money`, `venue-access` (2104) | also `clock`, `contracts`, `data-engine`, `ids`, `instruments`, `journal`, `node`, `session`, `session-uds`, `timers`, `venue-contract` |

## Mandatory gates

### The path of a place command in the production chain

| Step | Where | What it requires |
|---|---|---|
| risk check and reservation | `RiskState::admit` / `recheck` (`risk-engine/src/check.rs:461`, `:502`) | returns the only `PassedOrder` |
| before the strategy | pending holds applied, detectors armed (`node/src/turn.rs:863`); the strategy is told the node and strategy hold state | advisory only, see [F10](#f10) |
| clearance | `ControlsState::clear` (`barrier.rs:205`), through `submit` (`approval.rs:404`) | consumes `PassedOrder`; same turn and revision; approval |
| staging | `ExecutionState::place` (`execution-engine/src/state.rs:426`) | consumes `ClearedOrder`; the only place a place `Command` is made (`:516`) |
| second barrier | `Turn::judge` (`node/src/turn.rs:900`) calls `permit`, which calls `ControlsState::recheck` (`barrier.rs:280`) | every staged non-cancel; a fault hold refuses all |
| commit, then dispatch | `Runner::dispatch` (`node-runtime/src/dispatch.rs`) | only commands released by a commit of this process |
| dispatch guard | `ProductionGuard` (`node/src/production/guard.rs:144`) | latch, deadline, unchanged order, reservation, rule and data and book revisions, holds, session, reference, approval |
| send | `OrdersPort::send` | takes a `Dispatch`, which only the runtime constructs |

Cancels need neither proof (architecture.md:136): they come from `ExecutionState` for an order it
already holds (`state.rs:687` and the kill sweep), and the guard checks identity and deadline.

### Every public way to obtain each witness

| Witness | Public ways | Skips a check? |
|---|---|---|
| `PassedOrder` | `RiskState::admit`; `RiskState::recheck` of an existing reservation | No. Private fields and constructor, no `Clone` or `Deserialize` |
| `AwaitingOrder` | `ControlsState::submit`, when only the approval is missing | No. It is not sendable; the approval leads back through `recheck` and `submit` |
| `ClearedOrder` | `ControlsState::clear`, directly or through `submit` | No. One construction site (`barrier.rs:260`) |
| `execution_engine::Command` (place) | `ExecutionState::place` with a `ClearedOrder` | No. `ExecutionState::restore` is public and rebuilds orders from plain values, but emits no place |
| `CommandData` | public enum, freely constructed and deserialized | It is a record, not a proof. It cannot be put into a `Dispatch` |
| `Dispatch` | `Runner::dispatch` only (private fields) | No, given the guard the program chose ([F1](#f1)) |
| `ProductionGuard` | `Production::dispatch_guard` only | No |

Nothing found on these further routes, all checked by reading:

- replay and restore release nothing to the dispatcher; a command left by an earlier process
  returns as an unknown delivery and is not sent;
- recovery and the sweeps in `ExecutionState` emit no place;
- the runner injects `Start` as its first input, so the startup hold is placed before external
  input is taken;
- the production chain's engines receive write handles only from the node;
- `OrdersClient`, the one client of a real venue connector, sends only from `OrdersPort::send`
  (`start` is crate-private), and its test fakes are behind `test-support`, enabled by
  dev-dependencies only;
- `SimOrders::submit` and `SimVenue::on_command` are public but reach no venue;
- no setting or feature found turns off the risk check, controls' clearance and recheck or the
  guard (which orders need approval is configuration), and `Policies::new` refuses an empty rule
  set.

A program holding the connector's credentials can of course call the connector without this
library; the connector's wire types are public. That is outside what the library can enforce.

## Findings

### F1

**blocks v0.2.0, confirmed (run).** The compile-time guarantee is narrower than stated.

- **Claim:** "A program that skips a check does not compile" (architecture.md:135).
- **Condition:** `Chain`, `Durable`, `Engines` and `DispatchGuard` are public traits with no
  restriction on the command type or the guard. `OrdersClient` implements `OrdersPort<C>` for
  every `C: Into<orders::Command>`, and `CommandData` is freely constructible.
- **Evidence:** a temporary test defined a chain with `Command = CommandData`, `()` for both proof
  types and a guard that always answers `Eligible`, and required `OrdersPort<_>` of
  `OrdersClient` and `DispatchGuard<_>` of the guard. It compiled and passed. The repository's own
  adapters run already uses its own chain and its own guard (`rust/tests/adapters/program.rs:46`).
- **Scenario:** a user composes their own chain or guard, trusts the sentence above, and sends
  orders that no risk or controls check has seen.
- **Proposed item:** say in the architecture document and the `node`, `node-runtime` and
  `connector-client` READMEs that the guarantee belongs to `Production` with its own
  `dispatch_guard`, and that a custom chain or guard carries the duty itself. Making the venue
  client accept only the production chain's commands would be a larger design change.

### F2

**should be fixed, confirmed (run).** The chain's policies are not tied to the checked register.

- **Condition:** `controls_engine::Config::new` checks that the register covers every rule of the
  `Policies` it is given (`controls-engine/src/state.rs:74`). `Production::try_new` takes
  `Policies` again (`node/src/production.rs:188`) and only checks that each of its rules has an
  emitter (`:218`). Its documentation says they are the ones the configuration was checked
  against (`:181`), which nothing verifies.
- **Evidence:** a temporary test checked the configuration against rules 1 and 2 and composed the
  chain with rule 1 only; `try_new` returned `Ok`.
- **Scenario:** a program builds the two from different sources. Risk enforces fewer rules, or
  looser limits under the same ids, than the register says are in force, with no error. The
  backtest tool passes one value to both and is not affected.
- **Proposed item:** have the controls configuration keep the `Policies` it checked and let
  `try_new` use those, or refuse a different set. It changes a public signature or error type, so
  it is cheapest before the release.

### F3

**should be fixed, confirmed (read).** The shipped gates and the shipped venue client are never
run together.

- **Evidence:** `rust/tests/adapters.rs:331` builds the dispatcher with `Guard` from
  `rust/tests/adapters/program.rs:50`, which holds a command back for the stop latch only, over
  the chain `Trading` (`rust/tests/adapters/composition.rs`). `ProductionGuard` is exercised with
  the production chain by the `node` and `node-runtime` tests and the backtest, against fake or
  simulated ports.
- **Scenario:** a change that makes `ProductionChain`'s command data or guard disagree with the
  connector client is not caught.
- **Proposed item:** add an end-to-end run of `Production` and its guard with `OrdersClient`
  against the fake connector, including one command the guard holds back.

### F4

**should be fixed, confirmed (run).** The crate tables are out of date.

- **Evidence:** the [table above](#crate-tables-against-the-crates), from `cargo metadata`. The
  page also still says there is no node or engine chain (architecture.md:9, :2553).
- **Scenario:** a contributor takes the table as the rule and either removes a needed edge or
  treats the rule as advisory.
- **Proposed item:** part of the open work on the architecture document
  ([#249](https://github.com/white07S/portfolio-core/issues/249),
  [#251](https://github.com/white07S/portfolio-core/issues/251)): list the real edges, including
  what `example-strategies`' default feature pulls in.

### F5

**should be fixed, confirmed (run).** The gate passes some forbidden edges.

Each edge was added alone to a manifest in the throwaway copy, then
`scripts/check_decision_dependencies.py` was run:

| Added edge | Result |
|---|---|
| `journal` → `risk-engine` | passed |
| `timers` → `portfolio-engine` | passed |
| `bus` → `cache` | passed |
| `controls-engine` → `session` | passed |
| `venue-contract` → `risk-engine` | passed |
| `risk-engine` → `journal` | passed |
| `clock` → `money` | passed |
| `cache` → `bus` (control) | refused by `dependents` |
| `risk-engine` → `outbox` (control) | refused by the allow-list |
| `controls-engine` → `session-uds` (control) | refused by the allow-list |

The first four break a statement of the document. The others are edges no statement allows, which
the single pure layer cannot express. None exists on this commit.

- **Proposed item:** let the policy give each kernel and engine crate its allowed project
  dependencies and have the script compare them (it already reads them), instead of adding one
  `dependents` entry per rule. Decide at the same time whether the no-I/O adapter crates
  (`connector-wire`, `ibkr-mapping`, `sim-venue`) should be held to an allow-list.

### F6

**note, confirmed (run).** `gh api repos/white07S/portfolio-core/rules/branches/main` lists
`update`, `deletion`, `pull_request` and `non_fast_forward` rules and no required status check.
A pull request with a failing dependency check can therefore be merged unless whoever merges
looks. **Proposed item:** require the `ci` jobs on the default branch.

### F7

**note, confirmed (read).** The `compile_fail` block on `Dispatch`
(`node-runtime/src/dispatch.rs:25`) names no error code, unlike the others that guard proofs. It
would still pass if the fields became public and the example broke for another reason.
**Proposed item:** add `E0451`.

### F8

**note, confirmed (read).** `RiskState` and `ControlsState` can be constructed by anyone, and
`ControlsState::record_startup` is public. A `PassedOrder` or `ClearedOrder` shows that *some*
state ran the checks, not the node's (`controls-engine/tests/barriers.rs:45` obtains one through
the public API alone). A custom `Engines` implementation that wraps `Production` could clear
against a second state. The dispatch guard would catch a missing reservation in the node's risk
state, but does not repeat the limits. The program that composes the node is trusted, so this
needs no code today. **Proposed item:** cover it in the text of [F1](#f1).

### F9

**note, confirmed (read).** `OrdersPort::send` receives the `Dispatch` by value. A port that wraps
another can keep it and forward it later; the guard is not asked again. The command's deadline
still travels with it. **Proposed item:** state in the `OrdersPort` documentation that a
`Dispatch` is to be sent at once or reported as not sent.

### F10

**note, confirmed (read).** architecture.md:161 says controls' preventative checks run before the
strategy is asked and again before the send, and line 1130 that the first barrier reports
permission per phase. In the production chain, `preventative` only arms detectors
(`node/src/production.rs`), and the strategy is given the hold state of the node and strategy
scopes (`node/src/production/strategy.rs:53`). `ControlsState::permission` is called by the
dispatch guard only. No order escapes: `clear` runs every check on each order. A strategy can,
however, be told trading is open while the session or reconciliation will refuse its order.
**Proposed item:** correct the description under
[#251](https://github.com/white07S/portfolio-core/issues/251), or give the strategy the per-phase
permission.

## Left as they are

- `CommandData` stays freely constructible: it is the journal's record and must deserialize.
- The generic node stays generic: tests and users' own chains depend on it.
- No new crate or layer is proposed; F5 is a stricter policy over the same crates.
