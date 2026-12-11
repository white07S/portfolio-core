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
| [F11](#f11) | note | Cancel commands reach the venue with neither the risk nor the controls proof, as the architecture document intends | decide whether the gate requirement covers cancels |

**Result.** No dependency edge on this commit breaks the direction the policy enforces, and the
production chain has no path found that sends a place command without the risk check, controls'
clearance and recheck, and the dispatch guard. Not every order command passes them: a cancel
passes the dispatch guard only ([F11](#f11)). The gaps are in how far those guarantees reach (F1, F2)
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

A cancel does not take this path: it needs neither proof ([F11](#f11)).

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
- **Declarations:** the traits a program may implement are `Chain`
  (`node/src/message.rs:36`), `Durable` (`node/src/durable.rs:45`), `Engines`
  (`node/src/turn.rs:59`) and `DispatchGuard` (`node/src/dispatch.rs:21`); none is sealed.
  `OrdersClient` implements `OrdersPort<C>` for every `C: Clone + Into<orders::Command>`
  (`connector-client/src/orders_client.rs:159`), and `CommandData`, a public enum with public
  fields (`node/src/execution.rs:172`), is one (`:218`).
- **Evidence:** the [probe](#probe-for-f1) composes the real `Runner`, `Dispatcher` and
  `OrdersClient` with its own chain (`Command = CommandData`, `()` for both proof types), engines
  that emit a hand-written place command, and a guard that always answers `Eligible`. It passes:
  the fake connector accepts an order for 1,000,000 units that no risk or controls check has
  seen. Separately, the repository's own adapters run already uses its own chain and guard
  (`rust/tests/adapters/program.rs:46`).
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

### F11

**note, confirmed (read).** Cancel commands bypass the risk and controls proofs.

- **Conflict:** the question this audit answers is whether every path that can send an order
  command passes the risk engine, the controls and the dispatch guard. For cancels it does not,
  and architecture.md:135-136 says they need neither proof.
- **Evidence:** a strategy's cancel intent is passed by risk and cleared by controls without a
  check (`node/src/production/trading.rs:253`, `node/src/production/controls.rs:370`); an
  operator's cancel goes straight to execution (`trading.rs:335`). `ExecutionState::cancel`
  (`execution-engine/src/state.rs:630`) takes no proof, and the second barrier skips cancels
  (`node/src/turn.rs:908`). The guard checks that execution holds the command unsent and that
  its deadline has not passed (`node/src/production/guard.rs:118`), not the stop latch or a
  hold. The test `a_cancel_goes_under_a_halt_and_with_a_stale_reference`
  (`backtest/src/run/tests.rs:255`) sends one under a node halt.
- **Scenario:** none that adds exposure: a cancel can only name an order that execution holds,
  and a strategy only its own (`state.rs:637`). A reader who takes "every order command passes
  risk and controls" literally is wrong about cancels, including during a halt.
- **Proposed item:** the owner decides. Keeping the exemption (recommended, so that exposure can
  always be withdrawn), state the requirement as "every command that can add exposure". Covering
  cancels would change the design and architecture.md.

## Left as they are

- `CommandData` stays freely constructible: it is the journal's record and must deserialize.
- The generic node stays generic: tests and users' own chains depend on it.
- No new crate or layer is proposed; F5 is a stricter policy over the same crates.

## Probe for F1

On the subject commit, in a throwaway copy: save the source below as
`rust/crates/connector-client/tests/probe_unchecked.rs`, add `cache.workspace = true` under
`[dev-dependencies]` in `rust/crates/connector-client/Cargo.toml`, and run in `rust/`:

```sh
cargo test -p connector-client --test probe_unchecked
```

Output: `test an_unchecked_order_reaches_the_connector ... ok`, `1 passed; 0 failed`.

<details>
<summary>probe_unchecked.rs</summary>

```rust
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    reason = "a probe"
)]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

use std::cell::Cell;
use std::convert::Infallible;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt as _;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use cache::{Read, Write};
use clock::{Clock, Timestamp};
use connector_client::fake::FakeConnector;
use connector_client::*;
use contracts::OrderSide;
use ids::{ClientOrderId, CommandId, ExecutionPhase, InstrumentId, PhaseId, SessionId};
use journal::{
    BuildId, Capacity, Codec, Destination, Limits, Manifest, ManifestData, ManifestId, MemoryStore, StreamId,
};
use money::Quantity;
use node::*;
use node_runtime::*;
use rust_decimal::Decimal;
use tempfile::TempDir;
use venue_access::Access;

const TOKEN: &str = "made-up-token";

struct Files {
    _dir: TempDir,
    token: String,
}

fn token_file(token: &str, mode: u32) -> Files {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("token");
    std::fs::write(&path, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    Files {
        token: path.to_str().unwrap().to_owned(),
        _dir: dir,
    }
}

fn settings(endpoint: &str, files: &Files) -> OrdersClientSettings {
    OrdersClientSettings {
        endpoint: endpoint.to_owned(),
        auth: Auth {
            token_file: files.token.clone(),
        },
        send_timeout: 2000,
        access: AccessSetting::ReadWrite,
        query_timeout: 2000,
        query_endpoint: None,
        query_retry: RetrySettings::default(),
        behaviour: BehaviourSetting {
            duplicate_send: DuplicateSendSetting::Idempotent,
            absence_is_final: false,
        },
    }
}

const VENUE: &str = "example-venue";

fn listed(venue: &str, behaviour: BehaviourSetting) -> ListedVenue {
    ListedVenue {
        venue: venue.to_owned(),
        behaviour,
    }
}

/// Starts a client of a manifest whose `execution.venues` repeats its behaviour.
async fn connect(settings: &OrdersClientSettings) -> Result<OrdersClient, ConnectError> {
    OrdersClient::connect(settings, VENUE, &[listed(VENUE, settings.behaviour)]).await
}

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const OWN: SourceTag = SourceTag::new(0);
const FEED: SourceTag = SourceTag::new(7);
const ORDERS: Destination = Destination(9);

struct Number(u32);
impl cache::State for Number {
    type Config = ();
    type Error = Infallible;
    fn try_new((): &()) -> Result<Self, Infallible> {
        Ok(Self(0))
    }
    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}
impl ControlsState for Number {
    fn apply_fault_hold(&mut self, code: Code, _: Timestamp) -> HoldChange {
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        None
    }
}
impl Persist for Number {
    type Data = u32;
    fn empty_data(&self) -> u32 {
        0
    }
    fn save(&self, data: &mut u32) {
        *data = self.0;
    }
    fn restore(&mut self, data: &u32) -> Result<(), StateRefused> {
        self.0 = *data;
        Ok(())
    }
}

/// A command is the public `CommandData`, and both proofs are `()`.
struct Test;
impl Chain for Test {
    type Intent = ();
    type Passed = ();
    type Cleared = ();
    type Command = CommandData;
    fn is_cancel(_: &CommandData) -> bool {
        false
    }
    fn command_id(command: &CommandData) -> CommandId {
        *orders::Command::from(command.clone()).command_id()
    }
}
impl Partitions for Test {
    type Data = Number;
    type Strategy = Number;
    type Risk = Number;
    type Controls = Number;
    type Execution = Number;
    type Portfolio = Number;
}
impl Durable for Test {
    type CommandData = CommandData;
    fn command_data(command: &CommandData) -> CommandData {
        command.clone()
    }
}

/// An operator input makes execution emit one command that no engine checked.
struct Commanding;
#[rustfmt::skip]
impl Engines<Test> for Commanding {
    fn execution(&mut self, received: &ReceivedInput, _: Event<'_>, mut state: Write<'_, Number>,
        _: ExecutionViews<'_, Test>, mut out: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        if let Input::Operator(_) = received.input {
            state.get_mut().0 += 1;
            out.command(unchecked(state.get_mut().0)).unwrap();
        }
        Ok(())
    }
    fn check(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Number>, _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn clear(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Number>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn place(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Number>, _: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn apply_hold(&mut self, _: &ReceivedInput, _: HoldRequest, _: Write<'_, Number>,
        _: ControlsViews<'_, Test>, _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Number>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn permit(&mut self, _: &ReceivedInput, _: &CommandData, _: Read<'_, Number>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

/// A clock that moves only when a test moves it.
#[derive(Clone)]
struct Manual(Rc<Cell<i64>>);
impl Manual {
    fn new() -> Self {
        Self(Rc::new(Cell::new(100)))
    }
}
impl Clock for Manual {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.get())
    }
}

struct Ignore;
impl Release<CommandData> for Ignore {
    fn destination(&self, _: &OutputData<CommandData>) -> Option<Destination> {
        None
    }
    fn release(&mut self, _: &DurableTurn<CommandData>) {}
}

struct Guard;
impl DispatchGuard<Test> for Guard {
    fn check(&self, _: &CommandData, _: Views<'_, Test>, _: Timestamp, _: bool) -> Eligibility {
        Eligibility::Eligible
    }
}

struct Feed(Option<External>);
impl Arrivals for Feed {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.0.take().map_or(Poll::Pending, Poll::Ready)
    }
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// One operator input, on which `Commanding` emits its command.
fn order() -> Feed {
    let input = Input::Operator(OperatorInput {
        command_id: CommandId::new("operator-1").unwrap(),
        principal: PrincipalTag(1),
        command: OperatorCommand::Halt { scope: Scope::Node },
    });
    Feed(Some(External::new(FEED, None, input).unwrap()))
}

type Subject =
    Runner<Test, Commanding, MemoryStore, Manual, Dispatcher<CommandData, Ignore, OrdersClient, Guard>>;

fn limits() -> Limits {
    Limits::new(4, 1024, 4096).unwrap()
}

fn manifest() -> Manifest<u32, (), (), (), ()> {
    let id = BuildId::new("example").unwrap();
    let data = ManifestData {
        configuration: 1,
        definitions: (),
        calendar: (),
        initial_balances: (),
        strategy_id: id,
        build_id: id,
        initial_counters: (),
    };
    Manifest::new(STREAM, MANIFEST, data)
}

fn memory() -> MemoryStore {
    let capacity = Capacity {
        turns: 16,
        bytes: 64 * 1024,
        obligations: 64,
    };
    MemoryStore::new(Codec::new(limits()), &manifest(), capacity).unwrap()
}

fn node() -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    for tag in [Tag::OperatorInput, Tag::LifecycleInput] {
        subscriptions.subscribe(tag, Engine::Execution).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 8,
        outputs: 4,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 1,
            calendars: [].into(),
            data: (),
            strategy: (),
            risk: (),
            controls: (),
            execution: (),
            portfolio: (),
        },
    })
    .unwrap()
}

fn config() -> Config {
    Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: OWN,
        limits: limits(),
        ingress: NonZeroUsize::new(2).unwrap(),
    }
}

fn runner_over(port: OrdersClient) -> Subject {
    let capacity = NonZeroUsize::new(4).unwrap();
    let dispatcher = Dispatcher::try_new(Ignore, port, Guard, ORDERS, capacity).unwrap();
    Runner::try_new(node(), Commanding, memory(), Manual::new(), dispatcher, config()).unwrap()
}

/// An order no engine has checked.
fn unchecked(n: u32) -> CommandData {
    CommandData::Place {
        command_id: CommandId::new(format!("cmd-{n}")).unwrap(),
        client_order_id: ClientOrderId::new(format!("ord-{n}")).unwrap(),
        scope: orders::Scope::new(VENUE, "ACC-0001").unwrap(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        side: OrderSide::Buy,
        quantity: Quantity::from_decimal(Decimal::new(1_000_000, 0)).unwrap(),
        limit_price: None,
        phase: PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        deadline_ms: i64::MAX,
    }
}

#[tokio::test]
async fn an_unchecked_order_reaches_the_connector() {
    let connector = FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap();
    let files = token_file(TOKEN, 0o600);
    let client = connect(&settings(connector.endpoint(), &files)).await.unwrap();
    let mut runner = runner_over(client);
    for mut feed in [Feed(None), order()] {
        let turned = runner.turn(&mut feed).await;
        assert!(matches!(turned, Ok(Turned::Committed { .. })), "{turned:?}");
    }
    let sent = runner.dispatch().await.unwrap();
    assert!(matches!(sent, Dispatched::Sent { .. }), "{sent:?}");
    for _ in 0..200 {
        if connector.writes().await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    println!("{:?}", connector.accepted().await);
    assert_eq!(connector.accepted().await.len(), 1);
}
```

</details>
