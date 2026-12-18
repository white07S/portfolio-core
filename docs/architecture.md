# Architecture

Portfolio Core is a framework for building a **trading node**: a program that takes in market
data, runs a strategy, checks what the strategy wants against limits and controls, sends the
orders that pass to a venue, and keeps the books. The framework supplies the loop, the engines
and the safety rules. Your program supplies the strategy, the configuration and any adapter it
needs that the project does not have.

```mermaid
flowchart LR
  subgraph inputs["in"]
    direction TB
    market["market data:<br/>bars, quotes, trades"] ~~~ facts["from the venue: fills,<br/>order state, reports,<br/>fees, cash movements"] ~~~ people["operator commands<br/>and approvals"]
  end
  subgraph node["node: one process, one event loop"]
    direction TB
    engines["engines, in a fixed order:<br/>data, strategy, risk, controls,<br/>execution, portfolio"] ~~~ kernel["kernel: clock, bus,<br/>cache, journal"]
  end
  subgraph outputs["out, after the journal commit"]
    direction TB
    commands["orders and questions<br/>to the venue"] ~~~ notices["notices, posted<br/>to a destination"] ~~~ tables["tables to read: positions,<br/>orders, the audit log"]
  end
  inputs --> node --> outputs
```

Everything crosses the node's edge through a [port](#ports-and-adapters); an adapter connects a
port to something outside. [`node-app`](../rust/crates/node-app/README.md) wires the adapters
for a [data-only node](guides/data-only.md) and for the full profile in shadow. To trade, supply
a strategy and a program that connects the trading adapters.

**Where to read what.** The first nine sections give the idea in short. Node, Engines, Proof,
Adapters and Base types are the contracts in full, and the other four are short.

| Section | What it tells you |
|---|---|
| [The node and its parts](#the-node-and-its-parts) | the four kernel parts, and where engines and ports sit |
| [The engine chain](#the-engine-chain) | the fixed order of the six engines, in one picture |
| [Ports and adapters](#ports-and-adapters) | each way in or out of the node, and the adapters that implement it |
| [Environments and profiles](#environments-and-profiles) | replay, paper, shadow and live as one node with different adapters |
| [The decision turn](#the-decision-turn) | the rules that keep a turn fast, and how CI checks them |
| [Links the compiler enforces](#links-the-compiler-enforces) | why an order cannot skip risk or controls |
| [Risk and Controls](#risk-and-controls) | what each of the two decides |
| [Trading state and holds](#trading-state-and-holds) | active, reduce-only and halted, and how a hold is placed and released |
| [The journal](#the-journal) | the one record of what came in and what went out |
| [Node](#node) | the kernel contract: the turn and its commit, messages, the bus, the cache, the journal, timers, errors |
| [Engines](#engines) | the contract of each engine, and the exact order of a turn |
| [Proof](#proof) | the simulated venue, the backtest runner and the example strategies |
| [Adapters](#adapters) | the clients of a broker connector, the Postgres store, notices, approvals, the audit log and the security of each link |
| [The data port](#the-data-port) | the one way market data comes in |
| [The venue link in the slow profile](#the-venue-link-in-the-slow-profile) | the three paths between the node and a connector |
| [Order of work](#order-of-work) | the order the crates were built in, and the tests that hold each |
| [Base types](#base-types) | ids, prices and quantities, time, instruments, market-data events and orders |
| [Not built yet](#not-built-yet) | what remains after v0.8.0 |

This page describes [v0.8.0](../CHANGELOG.md#080). See [Not built yet](#not-built-yet)
for the remaining work, including live order delivery in `node-app`.
The original design is in [#6](https://github.com/white07S/portfolio-core/issues/6).

## The node and its parts

A node is one process with one event loop, and all its state is in memory.

Four kernel parts serve everything else:

- **clock:** the only source of time;
- **bus:** typed, in-process delivery of messages between the parts;
- **cache:** the current state (instruments, latest market data, orders, positions), read by many
  and written by one;
- **journal:** the ordered record of what came in and what the node decided.

On top of them sit the engines, which make the decisions, and at the edges the ports, which are
the only way in or out.

## The engine chain

The engines run in a fixed order:

```mermaid
flowchart TB
  feed["data port (live feed, stored data, replay)"]
  subgraph node["node: one process, one event loop"]
    direction LR
    data --> strategy --> risk
    risk -- passed --> controls
    controls -- cleared --> execution
    execution -- fills --> portfolio
    clock ~~~ bus ~~~ cache
    io["every input and output"] --> journal
    style io fill:none,stroke:none
  end
  feed -- "observation, recovery, instrument revision" --> node
  node ~~~ ports["storage, notices, approvals (ports)"]
  node -- "after the journal commit" --> orders["orders port<br/>(answers with the send outcome)"]
  orders --> venue
  venue -- "fills, order state and reports, as inputs" --> node
```

- **data** keeps the cache's market data current;
- **strategy** is your code: it reads the cache and asks for orders;
- **risk** and **controls** decide whether an order may go ([below](#risk-and-controls));
- **execution** owns each order's life, from the send to the last fill;
- **portfolio** keeps positions and cash from the fills.

The `Engines` trait also has a `validators` hook, called ahead of data. The production chain
subscribes nothing to it: the data engine's validators run inside data.

## Ports and adapters

A **port** is an interface the node owns. An **adapter** implements it against something outside.

| Port | Interface | Direction | Adapters in this repository |
|---|---|---|---|
| inputs: market data, session status, cash movements, adoptions, classifications | `Arrivals` | in | `connector-client` (bars, liveness), `closes-file`, `accounting-file` (cash movements, adoptions, classifications), `backtest`, the audit monitor of `projections-postgres` |
| inbound deliveries: venue facts, approvals, operator commands | `Inbound` | in, acknowledged | `facts-nats`; `approval-http` and `operator-http` publish approvals and commands to the broker it reads |
| orders | `OrdersPort` | out, answered with the send outcome | `connector-client`, `sim-venue`, `node-runtime` (`ShadowOrders`, which sends nothing) |
| venue queries (read-only) | `VenueQueries` | out, with an answer | `connector-client`, `sim-venue`; your program drives it, the runner does not |
| storage | `Journal`, `Snapshots`, `Deliveries` | out and in | `journal-postgres`; an in-memory store in `journal` |
| notices | a delivery destination | out | `notify-http` |

## Environments and profiles

The **environments** are replay, paper, shadow and live. They name ways of running one node, not
settings: nothing in the code names an environment, and they differ only in adapters and
configuration. Replay is `node_runtime::Replay`; a backtest runs the node against `sim-venue`;
paper and live are whatever venue your connector reaches; shadow runs on live data with
`node_runtime::ShadowOrders`, an orders port that holds no transport: it answers every placement
as withheld, the production chain closes the order as never sent with the code `shadow_withheld`,
and for a withheld placement no hold is raised and no account is halted. The journal then records
each command the node committed and that it was withheld. A shadow run does halt an account where
a command is owed and not held (after a restart between a placement's commit and its withholding,
or beyond the dispatcher's `capacity`), and where a journal that holds orders working at a venue is
continued with `ShadowOrders`, whose cancels cannot leave; it starts on a journal with no open
orders. There is no separate backtest engine whose
behaviour could drift from the live one.

The **profiles** say how the node is deployed. This release supports the **slow** profile: the
journal is in a database and the venue is behind a separate connector process. A **fast** profile
[is not built](#not-built-yet).

## The decision turn

The design is built to be fast and may be run slowly: a design made for speed can be run slowly,
while the reverse is a rewrite. "Fast" is defined on the **decision turn**, the code that runs
from an event entering the node to its orders being ready to leave.

Inside a turn:

1. No memory is allocated after start-up. Rejections are codes, not text.
2. There is no I/O and no waiting: no file, socket, database, sleep, log write or `await`.
   Engines are synchronous functions.
3. There is no lock. One thread owns all state.
4. Messages are fixed-size values with no pointers inside, and collections are sized at start-up.
5. Time is read once per turn and passed in.

Outside the turn there are two waits, each behind a port: the journal commit and the send to the
venue. Neither is part of the turn. The benchmarks measure turns and primitives only, and
`node-runtime` does not time the commit or the send.

### How CI checks the rules

| Rule | Check | Held by |
|---|---|---|
| no allocation | counting-allocator tests require zero allocations for fixed-point arithmetic, ID construction and comparison, and whole turns | `rust/benches`, the `node` tests |
| no I/O, no locks | every workspace member is classified; cargo-deny allows only reviewed dependencies in pure crates, and clippy bans locks and sleeps | `rust/dependency-policy.json`, `rust/deny.toml`, `rust/clippy.toml` |
| bounded message size | tests pin the ID types, fixed-point values and market-data messages; a node whose message envelope exceeds 512 bytes does not compile | the owning crates' tests, `node` |
| no floats, one clock | clippy lints that ban `f32`, `f64` and clock reads outside one module | `rust/clippy.toml` |
| speed | Callgrind instruction counts for primitive operations, an applied turn, a rolled-back turn and a state copy are gated against committed limits; wall-clock timings are recorded without a threshold | `rust/benches` |
| determinism | replaying recorded turns gives the same outputs | the `node` and `node-runtime` tests |

See [Contributing](../CONTRIBUTING.md#decision-turn-checks) for commands, scope and baseline
updates. Dependency checks cover normal and build dependencies, including optional and
target-specific edges; dev-dependencies are excluded. They cannot detect standard-library I/O
inside a function. The lints cover the listed standard-library locks and waits, not every
blocking API; external runtime and lock crates fail the dependency allow-list. The dependency
policy and the allocation tests fail closed within their checked graphs and workloads.
These checks do not claim that every existing operation is allocation-free: startup
configuration, for example, is outside the workloads, and whole turns are measured with the
test engines and sizes of the tests, not with yours. Release wall-clock measurements should be
taken on a quiet machine and recorded with the toolchain and machine details.

## Links the compiler enforces

The order of the chain is a matter of types, not of discipline:

- the bus carries a closed set of message types;
- only risk can build a **passed** order;
- only controls can build a **cleared** order, from a passed one;
- execution accepts nothing but a cleared order;
- the cache gives out read handles and write handles, and only the engine that owns some data
  holds the write handle for it.

A program that skips a check does not compile. Cancels are not orders that add exposure and need
neither proof.

## Risk and Controls

They are separate engines. Risk decides whether one order is acceptable; Controls decides whether
trading is allowed to go ahead.

**Risk makes every check on a single order**, in one step with the reservation of exposure:

- the instrument and the order type are allowed;
- position rules, such as long only or no margin;
- size, price collar, rate and exposure.

An order that fails any of them reserves nothing. A working order counts against its limit until
it is filled, cancelled or rejected. Risk reports a breach and marks every passed order as
reducing exposure or not.

**Controls enforces state and procedure:**

- the [trading state and its holds](#trading-state-and-holds);
- start-up reconciliation;
- session and market-data freshness;
- approvals and the kill switch;
- the **detective** controls, which run off the order path, on bus events and timers.

Its **preventative** controls judge each order in the turn: when it is cleared, again before the
turn commits, and once more when the command is about to be sent. They do not run before the
strategy is asked; the strategy sees only the holds on the node and on itself. A **finding**
places a hold on trading.

**The control register** lists every control and names the engine that enforces it. For each it
records the risk it covers, its type (preventative or detective), its owner, how often it runs,
the evidence it leaves and its last test. A pre-trade check enforced by Risk has its entry too,
with its owner, evidence and last test.

## Trading state and holds

Trading is in one of three states: **active**, **reduce-only** or **halted**. Cancels always
pass.

The state is the strictest of the active **holds**. A hold has:

- a **source:** a control, a limit or an operator;
- a **scope:** the node, an account, a strategy or an instrument;
- a **reason**;
- a **release rule**, one of two kinds: the hold clears itself when its condition clears, or an
  operator releases it, and the release is recorded.

```mermaid
flowchart TB
  ask["any part asks for a hold"] --> place["controls places it: source,<br/>scope, reason, release rule"]
  place --> holds[("the active holds,<br/>kept in the journal")]
  ends["its condition clears,<br/>or an operator releases it"] -- "ends a hold" --> holds
  holds -- "none covers the scope" --> active["active"]
  holds --> strictest["the strictest hold that<br/>covers the scope decides"]
  strictest --> reduce["reduce-only"]
  strictest --> halted["halted"]
```

An operator releases a hold with `OperatorCommand::ReleaseHold`, an operator input. The
`operator-http` adapter connects an operator to the node: a signed request becomes that input,
and the start-up hold is lifted through it. The approvals port only decides approval requests.

Any part may ask for a hold. Only controls places and releases one, and its check before the send
enforces it. The node starts halted. A lost venue session or an ingress gap halts it again until a
reconciliation agrees and an operator releases that hold. Holds are journal records, so a restart
never clears one.

In the production chain, controls emits one `hold_placed` notice when it adds a hold and
one `hold_released` notice when it removes one. Each names the scope and the full reason
from the hold fact, including a finding's control and number or a breach's rule.
Placing a halt is critical and placing a reduce-only restriction is a warning.
Every release has severity `info`.
The trading state can stay unchanged throughout. For example, a missed bar can halt an
instrument while the start-up hold already halts the node.

A repeat request updates the existing hold and still produces a fact. It adds no notice,
even when the request restarts a kill sweep. Once released, the same hold can produce a
new placement notice. Budget one extra message and output per placement or release.

When a hold request replaces the current fault with a different fault code, operators
get a `hold_placed` notice for the new reason and no `hold_released` notice for the old
one. When a turn fails, the [reserved fault path](#errors-and-holds) places or replaces
the fault hold and emits its own critical fault notice without a `hold_placed` notice.

## The journal

- The journal and the outbox are one record.
- Nothing leaves the node before its record is committed.
- Inputs and outputs are recorded in one sequence, so a replay reproduces the decisions.

## Node

This section is the kernel contract: what v0.8.0 does, and where its limits are. It builds on the
[Base types](#base-types). The node favours
one owner and explicit commit boundaries; a faster queue or store must preserve the same
observable behaviour.

### A turn and its commit

One turn consumes **one admitted input**, runs its synchronous consequences to completion, and
produces a bounded, ordered list of outputs. Its mathematical contract is:

```text
step(committed_state, input, now) -> (candidate_state, outputs, disposition)
```

```mermaid
flowchart TB
  admit["admit one input"] --> step
  subgraph turn["the turn: no I/O"]
    step["step"]
  end
  step --> append
  subgraph wait["outside the turn: the journal wait"]
    append["append the complete turn"] --> commit["durable commit"]
  end
  commit --> install["install state: the banks swap"] --> release["release outputs"]
```

`now` is one `clock::Timestamp`, sampled by the runner when it selects the input, not by an
engine. It is recorded even if the input is refused. Source event time remains separate from
this processing time. Configuration, instrument definitions, strategy state and deterministic
id counters are part of the state or its immutable manifest; there is no ambient randomness.

There is **one pending turn**. Two state banks are allocated at start-up: committed
and working. Before `step`, the working bank is reset from the committed bank using bounded,
allocation-free copying, including engine and strategy state. The turn writes only the working
bank. After commit the banks swap. Read handles cannot escape the call, so no reader sees
uncommitted state. Both banks and the rollback mechanism are private to the kernel. Engines
change state only through the write handles `node` passes them; they cannot observe which bank
backs a handle or how a failed turn is rolled back. This costs a state copy without requiring a
transaction protocol in every engine. The kernel could instead copy only the partitions whose
write handle was taken, use an undo log or use a page overlay without changing any engine. Engine and strategy partitions must support bounded copying and deterministic
restoration; the kernel alone decides when to use those operations.

An ordinary refusal (for example an order failing risk) is a successful turn with a rejection
fact. A structural failure, such as exhausting the bus or a state table, discards **all** working
changes and ordinary outputs. The kernel resets the working bank, records the input as
`NotApplied`, and uses reserved slots to produce a coded fault and a request for a node hold;
controls applies that hold in the same turn. The input is retained, not silently treated as
applied. **Nothing retries it.** Its delivery receipt is stored with the turn, so the same
delivery again is acknowledged as already recorded. This matters for a fill that cannot be booked:
it is booked only if the venue's side delivers it again as a venue execution under a new delivery
identity, since a report's execution rows are compared and never booked. Until the books agree
with the venue, the fault hold cannot be released.
For a failed timer turn, the reserved fault transition also suspends that timer generation;
otherwise an overdue timer would be selected and fail forever. Its suspended status is durable.
A reconciliation asked for after the failure that agrees arms it again
([the rule](#rearming-a-suspended-timer)). No business effect from the failed turn is kept.

While append/commit is in flight, new arrivals wait in a bounded ingress queue; they do not run
against candidate state and are not acknowledged. The runner takes an input only while the queue
has room, so the rest waits with the adapter. A source that cannot pause reports a gap
(`Arrivals::poll_gap`); it cannot overwrite an accepted input. From the report until the
`IngressGap` turn is committed, `Runner::sending_blocked` is set; it only restricts, never
authorises a send. That turn places a node-wide halt, which an operator releases after a
reconciliation agrees. Losing the session with the node's venue halts it in the same way. A source
that has ended for good (`Arrivals::source_ended`) keeps sending blocked for the life of that
runner, whatever holds are released. Gaps that wait together become one, and a gap and the
runner's lifecycle work have reserved slots that a full queue cannot fill. External inputs keep
FIFO admission order. The recorded order, rather than thread scheduling, is what replay
reproduces.

The storage operation takes a slice of **complete turns** and returns a committed end position.
The runner always passes one turn. [Appending several at once](#not-built-yet) would change the
runner and its buffers, not `step` or message order.

An append error known to precede commit leaves committed state unchanged, and the next call
retries the same turn. A lost commit reply is **unknown**, not failure: the runner reads the
turn's journal position and compares the complete turn. An identical committed turn is installed
once; a confirmed absent turn is retried unchanged; different contents or an unreadable journal
[stop the runner](#errors-and-holds). A process never retries by giving the same input a new
identity.

**Start-up:** own the journal stream exclusively (the store's job), then `restore`: it checks the
stored manifest against yours, loads the latest snapshot unless you ask for `Genesis`, and replays
the committed turns after it, delivering nothing. It preserves the historical trading state, so
decisions remain reproducible. A snapshot that a partition refuses fails the restore; run it again
with `RestoreFrom::Genesis`. Stored turns and snapshots are accepted only in the exact bytes the
codec writes. The runner's first turn is then always a `Start` lifecycle input that adds a
non-expiring start-up hold: the live node starts **halted**, regardless of its last historical
state. Existing holds remain, and reconciliation and an operator's release lift the start-up hold.
A restored order command is never sent from its old record (see
[delivery](#journal-format-storage-and-delivery)). Read-only reconciliation can run while halted.

**Shutdown:** `Runner::shutdown` takes a deadline and a drain closure. It stops admission,
finishes the pending commit, records a waiting gap, and commits a `Stop` lifecycle input, whose
turn halts the node. Then it gives your closure the journal, to deliver what is owed, and stores a
snapshot if the closure finished before the deadline. **Shutdown sends no order command, cancels
included**, and takes no further send result. A committed command not yet sent, or sent without a
recorded result, stays owed and returns after a restart as an unknown outcome. So confirm that the
cancels you need have been acknowledged before you stop the node. Holds are not cleared, and
recovery does not depend on a successful drain. A forced stop relies on the same recovery path as
a crash.

### Message vocabulary and size

Inputs and outputs are closed Rust enums with exhaustive matches, not strings, trait objects or
an arbitrary payload escape hatch. `node::Input` and `node::Output` hold:

| Set | Variants and contents |
|---|---|
| Input: market data | `Observation` (a value with its revision and stream metadata) and `Recovery` (a complete baseline that starts a later generation of its stream); `InstrumentRevision` selects an already loaded definition by id and revision. The set also has bare `Bar`, `Quote` and `Trade` variants, which **the production chain rejects** as invalid input: they have no stream |
| Input: venue facts | an order event (acknowledgement, rejection, cancellation or change), execution, reconciliation row and end, command not found, session status and command-delivery outcome; ids and coded reasons, not venue text |
| Input: timer | `TimerFired { timer_id, generation, scheduled_at }` |
| Input: operator | halt, kill, cancel, reconcile and release-hold, each with a command id and authenticated principal tag. `operator-http` produces them: a signed request becomes an `operator.command` envelope that reaches the node as a delivery, and `operator_http::operator_input` reads it |
| Input: approval | decision, request id, scope, principal tag and expiry; authentication happens at the port, validity against current state in controls |
| Input: accounting | a fee, cash movement, conversion or adoption of held positions, accepted only from a source bound to its book |
| Input: lifecycle/fault | `Start`, `Stop`, `IngressGap`, `InputFault`, `DeliveryCheck`, `DeliveryFailed`, `ReportContinue` and `SweepContinue`, which come from the runtime |
| Output: order command | the execution engine's place or cancel, with stable command and client order ids and a deadline; a place also carries its scope (venue and account) and instrument, and a cancel is tied to its order by client order id. **Modifying an order is not supported**: a strategy's modify is refused as an unsupported intent |
| Output: fact to publish | data results; refusals and limit breaches; order, portfolio, fee, movement, conversion and adoption changes; report results and differences; timer scheduled, cancelled and rearmed; hold changes; operator and command dispositions; reconciliation results; findings, evidence and approvals; venue queries; and work left for a later turn |
| Output: notice | severity, stable code, scope, correlation ids and the reason for a hold placement or release |
| Output: request for a hold | source, scope, reason and requested restriction; only controls turns it into a hold-change fact |

Reconciliation is a sequence of bounded rows plus an end marker, not a vector in one message.
Definitions and their revisions are loaded at start-up, and
[none can be added while the node runs](#not-built-yet); an unknown revision is refused with a hold
request. Large tick tables never enter the bus. This is v0.8.0's answer to the instrument-update
question listed under Base types.

**Budget:** each complete in-memory input, output or internal bus envelope, including its tag
and sequencing metadata, is at most **512 bytes**, with at most 16-byte alignment. This is a
project budget, not a claim about a cache line. It leaves space for inline scoped execution ids
without allowing collections to hide in a message. Tests pin exact sizes on supported targets
and enforce the ceiling. Changing the budget requires a design change and new benchmarks.
Values have no pointers, `String`, `Vec`, `Box`, references or heap-backed error chains. Proof
values need not be `Copy`: a fixed-size, move-only capability prevents accidental reuse.
Borrowed read/write handles are call arguments, never bus messages.

Every journal stream has a persistent 128-bit identity. Within it, `RecordSeq` starts at 1 and
increases by one for every input and output; 0 means before the first record. A turn's id is its
input's sequence number. Each output names that input as its cause and carries its output index.
Internal bus deliveries use `(turn_id, delivery_index)` and do not consume journal positions.
These are distinct from venue sequence numbers and execution ids. Counters use checked `u64`
arithmetic, with journal positions capped at `i64::MAX`; exhaustion stops
admission before wraparound. Admission reserves enough positions for the maximum turn plus the
fault path. Command ids are generated deterministically from the configured namespace and
persisted counter, within the venue's validated id limit, and never regenerated on retry.

### Bus order and authority

The bus is an array allocated at start-up with a read cursor and a write cursor, cleared
between turns. Messages appended during a handler run go to the tail: delivery is breadth-first,
never a recursive callback. Each message is delivered to its subscribers in this fixed order:
validators, data, strategy, risk, controls, execution, portfolio. An absent subscription does
nothing. Registration builds fixed subscriber bitsets indexed by the closed message tag at
start-up; there are no strings, hash lookups, new subscriptions or allocated closures in a turn.
This gives one total delivery order, including messages emitted by different engines.

There are two explicit barriers around ordinary delivery. Before strategy runs for an input,
controls processes relevant status/hold requests and performs its preventative check. After the
ordinary queue drains, all pending hold requests are applied and controls performs the final
check on staged order commands. Only then are permitted commands added to the output list.
Thus a finding later in a turn cannot leave an earlier staged exposure command authorised. Rejected staged
commands produce coded dispositions. Cancels use their separate path and do not need exposure
proofs. The [engines](#engines) decide what each step does.
Strategy subscribes to accepted data/accounting facts and its own timer events, not raw venue
executions: the owning engine updates state before a strategy can react to that fact. Barrier
processing is a fixed kernel phase, not subscriber registration that can change the order.

| Producer | Authority it receives |
|---|---|
| Data | accepted data facts and the market-data write handle |
| Strategy | order intents, timers, hold and notice requests, and decision records |
| Risk | the only constructor of move-only `PassedOrder`, after checking an intent |
| Controls | the only constructor of `ClearedOrder` from a passed order; hold/state changes |
| Execution | commands from a cleared order, or cancels; order-state and execution facts |
| Portfolio | accounting facts from a successfully booked execution |
| Every engine | a restricted hold/notice emitter, with its source fixed by construction |

The bus instance and access to its unrestricted enqueue operation are private to `node`.
Each engine defines a small output trait exposing only its permitted methods; `node` implements
it with a distinct emitter over the generic `bus` crate. Engines name neither that bus nor
`node`'s closed message sets. Proof types have private fields and constructors in the engine
crate that performs the check, with no public constructor, `Default`, deserializer or unchecked
conversion. The strategy callback cannot build another engine's proof or obtain its emitter.
Compile-fail tests paired with valid-path tests hold these privacy boundaries
(`node/src/compile_fail.rs`).
In particular, an order-output variant contains an execution-owned opaque value, not a publicly
constructible `orders::Command`. The runtime's orders port accepts a committed dispatch
capability built only after journal confirmation and the final dispatch guard. Decoded journal
fields are data, not a way to deserialize or forge these capabilities; restore validates them
through replay and the recovery checks before delivery.

The existing `orders::NewExecution::apply` and `FillBook` remain the single fill-booking path.
Their borrowed witnesses stay within a direct execution-to-portfolio call; only the resulting
fixed-size accounting facts go on the bus. Moving a witness through the bus would break both
the no-pointer rule and the ledger's exclusive admission borrow.

A [ring-buffer bus](#not-built-yet) would replace the cursor array's storage and enqueue/dequeue
mechanics only. It would not add engine threads, reorder messages or replace compiler-enforced
emitters, and would have to pass the same ordering, overflow and zero-allocation tests. A full
queue aborts the turn through its reserved fault path; it never drops the oldest message.

### Cache ownership and bounds

The cache is the in-memory state used for decisions, not another database or a second set of
accounting rules. The `cache` crate owns the generic state banks and the split into borrowed
read views and write handles; each engine crate owns its partition's type. `node` composes those
partitions and is the only place that hands out write handles, one call at a time. An engine
receives the sole mutable handle for its partition and only read views of other partitions.
Engines have no access to the banks, commit, reset or swap operations, no general-purpose
`get_mut` over the composed state and no clonable write handle.

| Partition | Writer | Contents |
|---|---|---|
| Instruments and current market data | Data | active preloaded revision, latest bar/quote/trade per configured instrument/feed, freshness and gap status |
| Orders and execution deduplication | Execution | existing `Order` state and `ExecutionLedger`; pending command identities and outcomes |
| Positions and cash | Portfolio | existing `Book` accounting, with bounded storage; no second execution-id set |
| Reservations | Risk | exposure reserved against working orders |
| Holds and approvals | Controls | active holds, pending approval requests, reconciliation status |
| Timers and sequencing | Kernel | timer heap, generations, deterministic counters and committed position |
| Strategy state | Strategy | explicitly bounded, replayable state included in the turn's state bank |

All capacities are supplied and validated at start-up: ingress, bus deliveries per turn, outputs
per turn, instruments/revisions/feeds, orders, ledger entries, positions/lots/currencies,
reservations, holds/approvals, timers and strategy state. There is no universal safe trading
capacity, so these are required configuration values, with checked memory-size arithmetic and
fallible reservation before start. Validation includes space for **both** banks, the buffers,
and one non-evictable kernel hold plus a fixed three-output fault reserve (fault, hold request,
hold-change fact). Repeated faults update the same sticky kernel hold rather than allocating
new holds; each fault remains in the journal and release requires reconciliation. Ordinary work
cannot consume the reserve. Fault handling runs directly, without using the exhausted ordinary
bus. Each timer entry has a suspended state, so recording its failure needs no additional slot.

A full partition refuses the operation and invokes the turn's `NotApplied` path. Latest market
data may replace the value for the same key; it cannot evict another instrument to make space.
Terminal orders are reclaimed only after their outcomes are durable and reconciliation and
deduplication retention requirements are met
([the rule](#reclaiming-closed-orders)). The existing execution ledger's horizon rule
continues to govern its eviction; young ids are never dropped. Lots are not merged or discarded
to fit. `portfolio` reserves its books' storage at start-up and refuses what does not fit.

Restore loads the complete decision state, not just the visible cache: reservations, holds,
strategy state, timer generations and id counters matter too. A snapshot carries all retained
ledger entries; without one, replay rebuilds them and applies the ledger's horizon rule using
recorded turn time. Different capacity or manifest settings cannot silently alter historical
decisions. `restore` accepts only the manifest the journal stream was started with, so a run with
changed settings is refused on resume, and [no migration exists](#not-built-yet).
`node-app` also puts a library-owned replay revision in that manifest, so a library whose replay
differs refuses the stream before loading a snapshot
([replay revision](../rust/crates/node-app/README.md#replay-revision)).

### Journal format, storage and delivery

The journal is the authoritative history. Version 1 stores logical records with these fields:

| Field | Meaning |
|---|---|
| `format_version`, `message_version`, `kind` | explicit versions and stable tags; never Rust enum discriminants or a memory dump |
| `stream_id`, `seq`, `turn_id`, `cause_seq` | stream identity, total position, owning turn and causation (absent for its input) |
| `output_index` | an output's place among its turn's outputs, from 0 (absent for the input) |
| `now`, `source`, `source_key` | recorded processing time, configured source tag and optional fixed-size delivery identity |
| `payload` | the complete input or output, including coded refusals and hold changes |

A turn frame records its input first, then its outputs in bus/finalisation order, followed by a
footer with disposition, record count and end position. The footer is framing, not another bus
message. Even a turn with no outputs has a committed input and footer. Internal intermediate
messages are reproducible consequences, not separate inputs. The initial manifest records
configuration, definitions, calendar data, initial balances, strategy/build identity and the
initial deterministic counters; snapshots and turns refer to that immutable manifest.
The immutable manifest is stored durably before the first turn and is not an engine message.

The storage encoding is explicit versioned JSON through the existing serde ecosystem,
outside the turn. There is one schema in `journal`, separate from `contracts::Envelope` and
Rust memory layout. Timestamps encode signed nanoseconds; exact amounts use the base types'
documented text forms. Ordered arrays and fixed field encodings make comparisons stable; no
hash-map iteration decides order. A single encoded message is limited to 16 KiB, a conservative
wire bound checked before append; manifest and snapshot blobs have separate startup-validated
limits. Unknown fields, tags and versions are refused, not defaulted. Use the JSON parser,
not a hand-written decoder. There is [no binary encoding or custom disk framing](#not-built-yet).

The `journal` crate owns the storage port and durable record schema. Its operations are:

- **Append:** expected previous end position plus one or more complete turns and their source
  delivery receipts. Atomically store records, footer, new end position, receipts and delivery
  obligations. Return success only when durable. The outcomes distinguish a newly committed
  append, an identical retry at the same positions (return the existing commit result), and
  **already recorded**: an identical source receipt from an earlier turn, even when submitted
  at a new position. For already recorded, return the original result for acknowledgement;
  append nothing, install no candidate state and emit nothing again. Check receipt identity
  before treating that redelivery as a position conflict. Different contents at an occupied
  position or for an existing receipt are a conflict. The expected-end comparison and exclusive
  stream ownership prevent two writers from committing divergent histories. A batch containing
  an already-recorded receipt installs none of its candidates; the caller acknowledges the
  original result and restages the remaining inputs from committed state.
- **Read from a position:** return bounded pages in ascending sequence order, with complete
  framing and the committed end position; never expose a partial turn as committed. This also
  resolves an unknown append result. Gaps or conflicting records stop recovery.
- **Snapshot:** read the latest valid snapshot, or store one at an exact committed turn end,
  atomically publishing its manifest/version, position and complete state blob. A failed
  snapshot leaves the previous one usable. Versioned decode validates state before use.
- **Delivery progress:** read pending obligations and mark acknowledged or explicitly suppressed
  destinations by record identity. Progress is durable and never edits the historical payload.
  A suppression must reference a committed disposition turn; transport acknowledgements alone
  are not venue execution facts.

The durable implementation is `journal-postgres`: one transaction owns the append,
inbox receipt and outbox insertions, and requires synchronous durable commit. No transaction
stays open across publication or a venue call. The same port has an in-memory implementation
for contract tests; it models commit visibility and unknown outcomes, not physical durability.
A [local-disk store](#not-built-yet) would have to sync the complete frame before acknowledging
it. Snapshots accelerate restore but do not authorise deletion of an input, pending delivery or
required audit history. **The journal is never compacted.**

**Snapshots are not taken automatically.** The runner stores one when you call
`Runner::store_snapshot`, and at a shutdown whose drain finishes in time. After a crash, restore
replays every turn after the last one stored, or the whole stream if there is none. Call it as
often as your restart time requires.

**Running `journal-postgres`.** It refuses a server without `fsync` and `full_page_writes`, and a
database schema other than the one it was built for. One writer holds a stream, through one
dedicated database session (never a transaction-pooled connection). It does not reconnect: after a
lost connection, open the journal again and restore. A stream has at most one published
destination, fixed in the database when the stream is first opened. Migrations and database roles
are in the [crate's guide](../rust/crates/journal-postgres/README.md).

**Reuse of `outbox`.** The journal output is the logical outbox record; it is never independently
written after commit. `journal-postgres` converts a publishable record to `contracts::Envelope`
and calls the existing `outbox::insert` on the **same transaction**. The resulting row is a
delivery projection, with its identity derived from `(stream_id, seq)`, not another decision.
You choose which records are owed to the published destination, and each has one row, protected by
a unique id; record that choice in the manifest's configuration. The store can publish an input
record too, but [the runner owes only outputs](#not-built-yet). Never run two publishers for the
same obligation (for example a journal scanner and the outbox relay). Reuse `outbox::Relay` for
ordered broker publication, its retry/parking behaviour and alert hook. One node stream uses
serial appends and its own ordered projection; the relay's insertion order does not promise global
order across unrelated concurrent writers.

**Publishing once means one logical identity and one applied effect**, not exactly one network
attempt. A crash after broker acknowledgement but before the sent marker can republish the same
record. The existing outbox's broker duplicate window is not a permanent guarantee. Receivers
deduplicate by stable event id in their effect transaction; replay never creates new delivery
rows. A stuck publication is parked and holds back every later row of the outbox table. The relay
calls your alert hook, and that is all: **the node gets no fault and places no hold**. Notice
delivery uses the same durable identity where its destination supports it.

Order delivery is a separate destination, also driven solely by committed journal obligations,
by the runtime's `Dispatcher`. It preserves order for commands and uses the same command id on any
safe retry. At actual send it applies a read-only dispatch guard against current holds, session
state and deadline, with no intervening turn before initiating the call. This guard can only
restrict an already committed command; it cannot authorise a new command or mutate decision state.
A command that is not sent as committed returns to the node by one of three paths:

- **Withheld by a shadow port:** `ShadowOrders` sends nothing. A placement returns as a
  `DeliveryCheck` with `shadow_withheld`, and the production chain closes it as never sent, as for
  a command the guard held. The proof of it is made only by that crate, for one record; one
  attached to another record is an unknown outcome. A cancel committed while its placement waits
  reaches the port after the placement is withheld, is answered `NotSent` and changes nothing.
- **Held by the guard:** the process still holds the command and has not sent it, and its
  clearance is stale. It returns as a `DeliveryCheck` input, and the production chain closes it as
  never sent.
- **Not held:** an earlier process left it, or it did not fit the dispatcher's send queue. It may
  have been sent, so the guard is never asked. It returns as `DeliveryFailed` with
  `delivery_unknown`: execution records the outcome as unknown, keeps the reservation, asks the
  venue and halts the account.

The dispatcher's `capacity` bounds the commands waiting to be sent and, separately, those waiting
for a result. A command committed while the send queue is full is **never sent**; allow for at
least one turn's commands. An unknown send is reconciled by id; without an idempotent or queryable
venue operation it stays halted for operator reconciliation, not a blind retry. Destinations retain
the journal order they consume but do not share an acknowledgement cursor: an order awaiting
reconciliation cannot prevent audit/hold notices from being published.

**Inbox integration ([#10](https://github.com/white07S/portfolio-core/issues/10)).** The durable
unique key is `(source, delivery_id)`, with the original payload compared on a duplicate.
`journal-postgres` checks and records that receipt in the turn-append transaction, alongside the
decision and its outbox rows. A duplicate with identical contents acknowledges the original
result without installing candidate state or emitting outputs again; conflicting contents
stop processing and request reconciliation. The adapter keeps variable-length external ids
outside the turn and supplies a fixed receipt reference; the original identity and payload
remain durable. The broker acknowledgement follows commit, never enqueue or `step`.
For `NotApplied`, acknowledgement means the input is durably retained for reconciliation, not
that its business effect occurred. `node_runtime::Bridge` parks undecodable and
unknown-version inputs, and conflicting ones, before admission, through the inbox; the node gets a
coded fault input and hold request. Do not copy the inbox's deduplication into the bus or portfolio. Inbox receipt
deduplication and the venue's execution-id ledger protect different identities and both remain.

### Timers, calendars and replay

Timers are a bounded min-heap in kernel state, ordered by `(deadline, timer_id, generation)`.
Scheduling and cancellation are deterministic state changes with corresponding output facts.
They become eligible only after their turn commits. Timers are one-shot; a recurring timer
explicitly schedules its next deadline, so missed periods are not silently collapsed. A timer
deadline must be later than the scheduling turn's `now`; checked arithmetic refuses overflow.

The runner picks each turn's input in this order and samples the time once, which is the turn's
`now`:

1. `Start`, once. While stopping, only a waiting gap and then `Stop`.
2. A waiting gap, then a lifecycle input given to `Runner::request`.
3. The release port's report, such as a send result or a command returned by the dispatcher.
4. Work the engines have waiting in the committed state (a kill's sweep, the next part of a
   report's comparison), taking turns with the next item. After such a turn that is not applied,
   it is **held back** until another turn has been applied.
5. One due timer, in heap order, or the oldest admitted external input.

At most `timer_burst_limit` consecutive timer turns may precede an already queued external input;
the next turn selects that input and resets the burst counter. This positive startup setting
defaults to 64 and prevents a rapidly rearmed timer from starving venue facts or operator
commands. The burst counter is part of snapshot state; record the limit in the manifest's
configuration, which the node does not do for you. A firing is its own journalled input, carrying
its original deadline and generation, and is consumed only when that turn commits.
Cancellation/rearming increments the generation so an old firing cannot trigger new work. Equal
deadlines therefore have a deterministic order. External inputs keep their relative FIFO order;
deadlines take priority within the burst bound. A firing later after its deadline than
`NodeConfig::timer_late_after` (required, no default) gives a `timer_late` warning notice, not a
finding, and rewrites no history.

During replay, `SimulatedClock` advances to each recorded input's `now`. The same timer heap
checks a recorded firing's id, generation, deadline and due status, then consumes it through
the same turn. Do not also inject live firings: the journal already records whether an external
arrival or a timer was selected. A backtest drives the same runner, scheduler and journal port,
moving a simulated clock to the next event or deadline. After restore, overdue timers are processed
in the same order while the start-up hold remains active. Before live admission, the runner checks
that its clock has reached the last committed `now`; a backwards reading stops admission until the
clock recovers. It never rewrites historical times or silently clamps a clock failure.

The core holds a validated, immutable calendar of UTC half-open intervals `[open, close)`,
session ids, instrument/venue associations and an explicit coverage range. It provides lookup
and next-boundary operations; no locale, time-zone database or holiday service is read in a
turn. A deployment supplies versioned sessions, holidays, breaks and early closes, resolving
local time and daylight-saving ambiguity before loading. Persist the resolved intervals and
their version in the manifest so replay uses the same calendar. Intervals must be ordered,
non-overlapping within a session stream and within coverage. Outside coverage is **unknown**,
not open or closed: controls asks for the halt and applies it through its hold transition.
The kernel arms a timer at the end of each calendar's coverage. Its `TimerFired` turn is the
journalled input that reports coverage exhaustion, even when no market data arrives; there is
no separate runner-generated calendar-exhaustion input.

**Changing configuration, calendars or instruments.** There is no supported state migration. A
change, including a new calendar before the old one's coverage ends, needs a new journal stream
with its own manifest. Positions, lots, orders and the execution ledger do not carry over: the
new stream starts from the configured opening cash, and its start-up hold is released only when
its books agree with the venue's report. The account need not be flat: the new stream
[adopts](#adopting-positions-the-account-already-holds) the holdings from a record your program
keeps, one or more adoptions per instrument, before its start-up hold is released. Orders working at the
venue still do not carry over, so have none working, and set the opening cash to what the account
holds. Plan this before a calendar's coverage ends: at the end the node halts.

Replay uses the same `step`, bus and bounded state; it feeds only recorded inputs with their
recorded times. It compares every regenerated output, its order, identity and disposition with
the journal, and compares final logical state, including timers, holds, reservations and ledger
entries. It does not feed recorded outputs back as fresh inputs or perform external I/O.
Comparison is field-for-field, not memory bytes or unstable hash-map order. A mismatch fails at
the first position. No migration exists for a different strategy or build version: replay such a
journal with the build that recorded it. Divergence is never silently accepted.

The replay tests (`node-runtime/tests/replay/mod.rs`) run made-up traces with market data, an
order, fills, a duplicate and a conflicting execution, a timer, a hold and its approval, replayed
from genesis and from a mid-trace snapshot, with stops before append, after commit before release
and after publish before its progress mark. `node-runtime/tests/acceptance.rs` restarts the
production chain from a snapshot and from genesis, without those interrupted stops. Both use fake
ports and the in-memory journal, so they do not prove physical durability.

### Errors and holds

Turn errors are a closed code (`node::Code`) plus fixed-size scope and correlation fields. The codes
include
`InvalidInput`, `UnknownInstrument`, `StaleData`, `IngressGap`, `CapacityReached`,
`ArithmeticOverflow`, `DuplicateConflict`, `ExecutionTooOld`, `CalendarUnavailable`,
`DeliveryUnknown` and `InvariantViolation`. Persisted codes have explicit stable wire names;
new meanings get new codes. Rendering text, attaching vendor diagnostics and logging occur
outside the turn. Existing order rejection and ledger error codes are reused or explicitly
mapped; no text matching decides recovery.

An ordinary invalid request produces a rejection fact, not a global halt. Missing trusted data,
an unbookable fill, a sequence gap, exhausted safety state, a duplicate conflict, arithmetic
failure in state accounting, an unknown delivery outcome or an invariant violation requests a
hold. The fallback is a node-scoped halt; engines may request a narrower scope only
when they can prove the affected scope. Only controls places/releases holds, and no setting
disables the kernel fault hold. Cancels remain eligible subject to transport availability and
durability. While the journal is unavailable or full, no turn commits and nothing that adds
exposure may be sent; the runner returns the error and retries the same turn when called again. It
cannot claim a hold or notice was committed. A panic is a process failure requiring restore, not a
recoverable coded rejection.

A runner that **stops** runs no more turns. Build a new one: open the journal again and restore.

| `Stop` reason | What happened, and what to do first |
|---|---|
| `Diverged` | other contents or another end are at the turn's position: check that nothing else writes the stream |
| `Unreadable` | the outcome of an append is unknown and the journal could not be read: make the store readable |
| `ReceiptConflict` | a delivery identity was reused with other bytes: reconcile with its source. A new `Bridge` commits the fault of the parked input |
| `Refused` | the store refused the turn in a way that repeating cannot mend: act on the error it returned |
| `Record` | the turn could not be made into records: the same input would fail again until the cause is fixed |
| `LifecycleNotApplied` | the `Start` or `Stop` turn was not applied, so the node holds its fault halt and no external input is admitted: resolve the fault |
| `Exhausted` | no journal positions are left for a whole turn: a new stream is needed |

### Crates and migration

The pure kernel and engines have three layers, with dependencies pointing down:

1. **Components:** `bus` owns the fixed-capacity cursor queue and frozen subscription sets,
   generic over its message type. `cache` owns state banks and the split of read and write
   handles, generic over the state it holds. `timers` owns the heap, generations and calendars,
   beside `clock`. `journal` owns the versioned durable schema and storage/delivery ports used
   by the runner, replay tools and stores. None depends on `node` or an engine crate. These
   separate crates keep composition and trading policy out of reusable kernel mechanisms.
2. **Engines:** `data-engine`, `strategy-engine`, `risk-engine`, `controls-engine`,
   `execution-engine` and `portfolio-engine`. Each owns its state partition type and any proof
   it produces, with a private constructor. An engine is synchronous functions over its
   partition's write handle, read views, an input and the supplied time. It emits through a
   small output trait defined in that same engine crate. It names neither `bus` nor the closed
   message sets in `node`. A downstream engine may depend on the upstream engine's proof type;
   the upstream engine never depends on its consumer. Existing `orders` and `portfolio` remain
   the owners of order lifecycle, execution deduplication and accounting rules.
3. **Composition:** `node` defines the closed message sets from engine-owned types, composes
   state from their partitions, implements each output trait over the bus, and wires the chain
   and both barriers. It alone hands out write handles. It also maps engine values to the
   journal's durable records and back to validated replay inputs outside `step`; the lower
   `journal` crate does not import `node` to encode its enums or reconstruct proofs.

A proof can be built only inside its owning engine crate after its checks; `node` can wrap and
route it but cannot forge it. A write handle remains exclusive because an engine receives only
what `node` passes it, with Rust's borrow rules preventing overlapping writes. Owning a
partition's type gives an engine no access to the node's stored instance or other partitions.
Neither guarantee requires public proof constructors or an upward dependency. The tests of
`node` also run small test engines against these contracts.

`journal` may encode/decode outside the turn but performs no I/O. Its durable records contain
plain data, never engine capabilities; its versioned snapshot blob holds the composed state.
**`node-runtime`** drives admission, clocks, commits and delivery through ports; it contains no
trading decisions. **`journal-postgres`** implements the journal with SQL and reuses the
outbox and the inbox. **`node-app`** constructs the adapters for data-only runs and for
the full profile in shadow and hands them to the runner. For trading, the caller assembles the
adapters. Strategies receive only
the node's restricted context.

The sketch lists each library crate's normal dependencies on other crates of this workspace, not
third-party libraries or dev-dependencies; the members `rust/tests` and `rust/benches` are test
tooling. No engine receives another engine's mutable state. The engines and the four component
crates are free of I/O and async runtimes.

```text
  # values
  money                -> (no project dependencies)
  ids                  -> (no project dependencies)
  clock                -> (no project dependencies)
  contracts            -> ids
  instruments          -> ids, money
  market-data          -> clock, ids, money
  orders               -> clock, contracts, ids, instruments, money
  portfolio            -> clock, contracts, ids, instruments, money, orders
  venue-access         -> (no project dependencies)
  # kernel
  bus                  -> (no project dependencies)
  cache                -> (no project dependencies)
  timers               -> clock, ids
  journal              -> clock, ids, market-data
  # engines
  data-engine          -> cache, clock, ids, instruments, market-data, money, timers
  strategy-engine      -> cache, clock, contracts, data-engine, ids, money, orders,
                          portfolio
  risk-engine          -> cache, clock, contracts, ids, instruments, money, orders,
                          portfolio, strategy-engine
  controls-engine      -> cache, clock, contracts, data-engine, ids, market-data, money,
                          orders, portfolio-engine, risk-engine, strategy-engine, timers
  execution-engine     -> cache, clock, contracts, controls-engine, ids, money, orders,
                          risk-engine, strategy-engine
  portfolio-engine     -> cache, clock, contracts, ids, instruments, market-data, money,
                          orders, portfolio
  # composition
  node                 -> bus, cache, clock, contracts, controls-engine, data-engine,
                          execution-engine, ids, instruments, journal, market-data, money,
                          orders, portfolio, portfolio-engine, risk-engine, strategy-engine,
                          timers
  node-runtime         -> clock, contracts, ids, inbox, journal, node, orders
  # transport and storage
  session              -> clock
  session-uds          -> clock, session
  outbox               -> contracts
  inbox                -> contracts
  journal-postgres     -> contracts, inbox, journal, outbox
  projections-postgres -> contracts, ids, journal, node, node-runtime, orders, portfolio
  facts-nats           -> contracts, inbox, node, node-runtime
  # edge adapters
  connector-wire       -> contracts
  connector-client     -> clock, connector-wire, contracts, data-engine, ids, inbox,
                          instruments, journal, market-data, money, node, node-runtime, orders,
                          portfolio, session, session-uds, timers, venue-access,
                          venue-contract
  ibkr-mapping         -> connector-wire, money
  closes-file          -> clock, data-engine, ids, market-data, money, node, node-runtime,
                          timers
  accounting-file      -> clock, ids, instruments, money, node, node-runtime, orders,
                          portfolio, portfolio-engine
  notify-http          -> ids, journal, node
  signed-http          -> clock, contracts, facts-nats, risk-engine
  approval-http        -> clock, contracts, ids, inbox, node, orders, risk-engine,
                          signed-http
  operator-http        -> clock, contracts, ids, inbox, node, orders, risk-engine,
                          signed-http
  # application
  node-app             -> accounting-file, approval-http, cache, clock, closes-file,
                          connector-client, contracts, controls-engine, data-engine,
                          execution-engine, facts-nats, ids, inbox, instruments, journal,
                          journal-postgres, market-data, money, node, node-runtime,
                          notify-http, operator-http, orders, outbox, portfolio,
                          portfolio-engine, projections-postgres, risk-engine, session,
                          signed-http, strategy-engine, timers
  # proof
  venue-contract       -> clock, contracts, ids, money, orders
  sim-venue            -> clock, contracts, ids, instruments, journal, market-data, money,
                          node, node-runtime, orders, portfolio
  backtest             -> accounting-file, clock, contracts, controls-engine, data-engine, ids, instruments,
                          journal, market-data, money, node, node-runtime, orders,
                          portfolio, portfolio-engine, risk-engine, sim-venue,
                          strategy-engine, timers
  example-strategies   -> clock, contracts, data-engine, ids, market-data, money, orders,
                          strategy-engine
                          + backtest, journal, node, node-runtime, sim-venue  [feature tool, default]
```

The `orders -> contracts` edge brings serialization into the graph. It does not permit calling a
codec in a turn: allocation tests and API review still apply. This is one durable state owner
(with transactional delivery to external peers), not a distributed engine or shared mutable
cache.

CI requires every workspace member to be classified in `rust/dependency-policy.json` and checks
each pure crate's dependency graph against the allow-list in `rust/deny.toml`. Its `dependents`
rules refuse a pure crate other than `node` that depends on `bus`, and any pure crate that
depends on `node` or `inbox`. They do not cover everything:

- Nothing refuses a component that depends on an engine (`journal` on `risk-engine`, say). No
  such edge exists.
- `session` and `venue-access` are classified as pure and allowed, with no `dependents` rule, so
  nothing stops a kernel crate from depending on them. None does: they keep their transport,
  liveness and access roles.

For changes since v0.4.0, see the changelog entries for [v0.5.0](../CHANGELOG.md#050),
[v0.5.1](../CHANGELOG.md#051), [v0.6.0](../CHANGELOG.md#060),
[v0.7.0](../CHANGELOG.md#070) and [v0.8.0](../CHANGELOG.md#080).
A later break in a public interface requires its own migration note.

### Open kernel questions

The choices above are what this release does. These stay open:

- Which measured state sizes justify copying only partitions whose write handles were taken,
  or replacing the two banks with an undo log or page overlay? The instruction-count gate
  measures one state copy by itself (`STATE_COPY` in `rust/benches/baseline.rs`), for the test
  engines; engines remain unaware of the rollback mechanism.
- Could a fast profile record the input durably first and then run the turn against one state?
  This alternative needs a separate recovery and output-commit contract before adoption; v0.8.0
  retains atomic complete-turn append and private state banks.
- What binary encoding and local-disk store, if any, improve the measured bottleneck? The port
  contract is fixed; a custom file format needs a separate crash-recovery design.
- How should a live node load new instrument definitions, calendars or configuration without
  invalidating replay? Today it cannot: see
  [changing configuration](#timers-calendars-and-replay).
- How should journal archival/compaction preserve audit obligations, inbox deduplication and
  old strategy replay implementations? No deletion policy is selected here.
- What per-venue resend/reconciliation guarantees can adapters offer for unknown commands?
  Until their contract tests prove them, unknown means halt and reconcile.

### Implementation slices

Where each part of the node lives. Test paths are relative to `rust/crates`. The
`journal-postgres` tests need a database and are ignored by default.

| Crate | What it does | A test that holds it |
|---|---|---|
| `bus` | fixed-capacity cursor queue and frozen subscription sets | `bus/tests/bus.rs` |
| `cache` | state banks and the split of read and write handles | `cache/tests/banks.rs` |
| `portfolio` | bounded accounting storage | `portfolio/tests/accounting.rs` |
| `orders` | the execution ledger and its horizon | `orders/tests/ledger.rs` |
| `timers` | bounded timer heap, generations and suspension | `timers/tests/timers.rs` |
| `timers` | trading calendars and coverage | `timers/tests/calendar.rs` |
| `journal` | versioned records, manifest, snapshot and codec | `journal/tests/schema.rs` |
| `journal` | storage and delivery ports, in-memory store | `journal/tests/store.rs` |
| `node` | message sets, state composition, emitters and proofs | `node/tests/composition.rs` |
| `node` | the turn and the two controls barriers | `node/tests/turn.rs` |
| `node` | rollback and the fault reserve | `node/tests/rollback.rs` |
| `node` | timer selection, burst bound and coverage end | `node/tests/schedule.rs` |
| `node` | durable records, snapshot and restore of the state | `node/tests/durable.rs` |
| `node-runtime` | the commit runner | `node-runtime/tests/runner.rs` |
| `node-runtime` | replay against recorded history | `node-runtime/tests/replay/mod.rs` |
| `node-runtime` | restore, start halted and shutdown | `node-runtime/tests/lifecycle/mod.rs` |
| `node-runtime` | admission from the inbox | `node-runtime/tests/bridge/mod.rs` |
| `node-runtime` | the dispatch boundary | `node-runtime/tests/dispatch.rs` |
| `journal-postgres` | atomic append, receipts, one writer, snapshots | `journal-postgres/tests/postgres.rs` |
| `journal-postgres` | delivery projection into the outbox and progress | `journal-postgres/tests/postgres/delivery.rs` |
| `node` | a whole turn of the production chain allocates nothing | `node/tests/production.rs` |

## Engines

The six engines are crates of this repository, composed into a node by `node`'s production
chain. The chain trades at one venue (`TooManyVenues` otherwise) and holds at most 16 books
(`MAX_PRODUCTION_BOOKS`, `TooManyBooks` otherwise). This section states the engines' contracts;
each leaves the [Node](#node) turn, commit, message budget and rollback rules intact. Adding a
type or code to the node's closed messages and the journal takes an explicit versioned mapping,
not an arbitrary payload field.

The engine crates keep authority separate: their private proof constructors and partition
writes must not be available to a strategy or adapter. They are synchronous decision code in
one process with one durable state owner. The application binary constructs adapters; only
`node-runtime` performs clock reads, storage calls and external delivery. No engine imports
`node`, a transport, a store or an async runtime. Dependencies on upstream proofs follow the
[existing sketch](#crates-and-migration); reverse communication uses engine-owned output
traits implemented by `node`, not cyclic dependencies between engines.
Cross-engine read contracts are declared by their consumer using base values; `node` implements
them over the owning partition's read view. Thus, for example, risk can inspect booked exposure
without importing execution, and a strategy can read accounting facts without depending on its
own downstream engines. These views do not keep another mutable copy of the owner's state. One
edge differs: `controls-engine` depends on `portfolio-engine` for its `PortfolioChange` type,
which a detector reads.

### Ownership and shared contracts

| Crate | Sole writable partition | Receives | Emits through its own output trait | Proof |
|---|---|---|---|---|
| `data-engine` | Instrument revisions, latest observations, stream cursors and quality | Typed feed observations, continuity/recovery facts, freshness timers | Accepted/refused data, quality changes, hold/notice requests | None; an observation is not order authority |
| `strategy-engine` | Bounded strategy state and pending disposition callbacks | Accepted data, owned timer firings, its order/accounting facts | Order intents, timer requests, hold/notice requests | None |
| `risk-engine` | Reservations, scoped usage counters, attributed position totals | Intents, accounting and resolved-order facts, read views of market/book/order state | Passed orders, rule refusals and breaches, returned to `node` as values; it has no output trait | Move-only `PassedOrder` |
| `controls-engine` | Register status, findings, holds, approvals and reconciliation status | Passed orders, status changes, detector events/timers, authenticated decisions | Cleared orders, approval requests/dispositions, findings/evidence, hold/state changes | Move-only `ClearedOrder` |
| `execution-engine` | Orders, execution ledger, command identities/outcomes, reconciliation progress | Cleared orders, cancels, approval-wait bookkeeping, venue facts | Staged opaque commands, order/fill dispositions, reconciliation facts | Opaque command; never an unrestricted `orders::Command` on an output |
| `portfolio-engine` | Books including accounting-input identities/totals, adoptions and waiting fees, fee-deadline timers, bounded report staging and reconciliation status | Borrowed booking witness, evidenced fees/cash movements, owned timers, report rows/end, read-only ledger | Position/cash/accounting and reconciliation facts | Uses `orders::Booking`; creates no second fill proof |

All partitions implement the existing `cache::State` bounded copy contract, including removal
of entries absent from the source bank. Configuration and immutable tables are shared read-only;
mutable state is never shared between banks. Constructors preallocate and validate capacities.
Snapshots encode logical state outside the turn and restore into that same layout. Exhaustion,
arithmetic failure in stored state or a broken invariant follows `NotApplied`, not partial
success. The existing bounded `portfolio::Book::copy_from` is reused; it does not need another
accounting implementation. A turn
compares with its bounded, resumable comparison, not with the allocating reconciliation call.

Every refusal has a stable engine or rule code, scope and relevant ids. Codes in the sections
below are specific reasons carried alongside the kernel's coarse fault category. No decision depends on text. Ordinary refusals
commit with facts; a structural failure rolls back the entire turn, including earlier
reservations and outputs. Each engine has a construction-bound source for hold/notice requests.
Only controls can change holds; a request is never permission to trade.

### Data: one admission path

`data-engine` owns the pure admission contract. The runtime-facing data port accepts one bounded
record or continuity-status input at a time and returns backpressure until the node can admit
it. A receipt is acknowledged only after the journal commits. The record contains the existing
`market-data` value, instrument revision and stream metadata: configured source tag, stream
generation and sequence. A stream is `(source, instrument, event kind)`; bars additionally name
their configured interval. Revision inputs select a preloaded `InstrumentSet` definition.
These are named additions to the Node input vocabulary, not changes to market-data constructors.

The source tag is bound by the ingress handle, not trusted from a freely supplied payload.
The adapter supplies source event time and stamps receive time using the runner's clock
boundary; `now` remains the turn time. Continuity is a declared stream property, `Native` or
`IngressCounter`, not a quality defect. Native sequences are preserved. For an unsequenced
source the adapter assigns an ingress counter before enqueueing each observation; it proves
no loss only between that adapter boundary and the node. It cannot prove delivery of every
upstream observation, detect upstream loss, or establish upstream ordering beyond the supplied
event times. Both modes can supply eligible references: losing an earlier quote does not make
the latest quote wrong. The mode, sequence/generation metadata and quality are journalled and
visible to strategies, so a stored-data reader does not invent a different continuity claim.

Validators run in the following fixed order. They do not sort, repair, round or interpolate
observations: those operations would hide a feed defect and make live and replay differ.

| Check | Concrete disposition and reason |
|---|---|
| Source, stream, instrument, revision | Refuse `UnknownSource`, `WrongSource`, `UnknownStream`, `UnknownInstrument` or `UnknownRevision`; request a halt for the affected instruments, or the node if the scope cannot be established |
| Representation and bounds | Check the instrument's price sign and the stream's grid (by default `InstrumentSpec` and `TickTable`), valid quantities and configured inclusive price/size bounds. Refuse `DataBounds` or `InvalidShape` for violations. Bar open time must precede close, low ≤ open/close ≤ high, bid ≤ ask when both sides exist. Zero bar volume and absent quote sides are valid. An absent side carries `OneSided` |
| Sequence and duplicates | Same generation/sequence and identical contents as the last accepted record is `DuplicateData`, with no cache update or strategy callback. Changed contents at that identity is `DuplicateConflict` and a halt. A lower sequence is `OutOfOrder`, refused with a continuity hold. A higher-than-next sequence is accepted with `Gap`, records the missing range and requests a hold |
| Event-time order | Within a stream, event time cannot decrease even with an increasing sequence (`TimeRegression`, refused with a hold). Equal time with a new sequence is allowed, since trades can share a timestamp. Repeated bar close time is refused as `BarRevisionUnsupported`; corrections need a later explicit design |
| Time bounds | Receive time cannot exceed `now`; event time beyond receive time plus configured skew is refused as `FutureData`. Both request a quality hold. Event time slightly ahead within the skew is accepted with `ClockSkew`, never used as a trusted reference |
| Calendar freshness | During an open quote/trade session, event-time age **at or above** `max_age` is accepted with `Stale` and requests a freshness hold. Outside the session it is `Closed`, not stale; closure alone produces no hold or finding. Bars follow expected closes and grace deadlines below, not wall-time age |

For a computed series such as dividend-adjusted bars, `data.streams[].bar_price_step` replaces
both instrument tick checks with one constant step. Only bars may declare it. The step must
be positive and fit a `Price` exactly, down to 10⁻⁹. Open, high, low and close must each be
exact multiples, including for instruments that allow negative prices. Strategies receive these
bars as usual. Configuration rejects them in `data.references` because the computed prices
need not be tradable. Order prices and the connector's contract tick check are unchanged.

Refused observations never advance the accepted cursor or overwrite the last accepted value.
Duplicates also never refresh its timestamp. The last accepted contents are retained for exact
duplicate comparison; older identities are refused as out of order, not silently deduplicated
from an unbounded history. A new generation is accepted only through an explicit recovery input, which is one complete
baseline record: it passes the checks of any record except its sequence number, and must name a
later generation (`StaleGeneration` otherwise). A recovery leaves `MISSING_BAR` when an expected
close later than its baseline's has reached its grace deadline: an open miss stays open, and
otherwise the recovery records one with its hold request. Where the calendar cannot judge at that
time, as after its coverage has ended, an open miss stays open and the baseline is judged for no new
one. A record of any other generation is `OutOfOrder`: it leaves that defect and requests a hold. A
subsequent good tick cannot by itself clear `Gap` or a conflict. Recovery is relative to the declared
continuity mode:
an ingress baseline establishes adapter-to-node continuity without claiming upstream coverage.
Known gaps, conflicts and out-of-order data remain defects with holds in either mode.

Each cache entry keeps event time, receive time, continuity mode/sequence, revision, defects,
session status and last quality change. Reference eligibility is separate from continuity:
the observation must come from the bound source, be well formed, in order, complete in the
fields/sides the reference uses, fresh under its calendar rule, and free of unresolved defects
such as gaps, conflicts or clock skew. `IngressCounter` alone never disqualifies it. One-sided
quotes remain visible to strategies but cannot supply the two-sided midpoint. That midpoint
must be exactly representable in `Price`; it need not lie on the instrument's tick grid.
Order limit prices still obey the tick grid. Source selection is explicit, without fallback.

The calendar is `timers::Calendar` (`rust/crates/timers/src/calendar.rs`; there is no separate
`calendars` crate). Its validated UTC intervals, versioned coverage, `Open`/`Closed`/`Unknown`
status, boundary lookups, expected bar intervals and previous and next expected-close lookup are
authoritative: no engine infers a weekday or a holiday. A bar schedule binds a stream interval to
its session calendar, including short sessions.
Missing calendar coverage is unknown and holds; it is never interpreted as a closed holiday.

Quotes/trades use `now - event_time < max_age` only while their configured session is open.
At closure the age condition is inactive, so closure alone neither creates nor retains an
ordinary freshness hold; the session control blocks orders in a closed phase. At reopening recompute age before
any proposal can pass. A closed quote/trade stream supplies no current trading reference.
For bars, the latest expected close whose grace deadline has been reached must have arrived;
a newer completed expected bar can become the reference during its grace window. Until that
deadline the preceding expected bar remains current. No expected bar yet means unknown, not
an invented reference. At `now >= close + bar_grace`, an absent bar is the defect `MISSING_BAR`, a
gap with a hold, even if it arrives later. Two rules follow from this, and under either the
instrument stays halted until an operator releases the hold. A stream owes every expected bar of
its schedule, also those before its first one, so a stream that starts part-way through the
calendar's coverage reports a miss at its first check; start it with a recovery. A bar that a
later one overtakes can no longer be admitted, and is missed at its deadline. A bar whose open
and close time are not an expected bar is refused as `UnexpectedBar`. That refusal requests no
hold and the preceding bar stays current; a hold follows only if the expected bar misses its
deadline. Eligibility uses admitted observations; at an
equal timestamp the Node's recorded input/timer ordering decides whether the bar is present.
A late arrival can support explicit gap recovery but cannot erase the recorded miss. Bar freshness does not
age through a night, weekend or holiday: the previous session's daily close remains current
on the next morning until the next expected close/grace deadline. A closed bar stream may
therefore retain an eligible completed-bar reference for an open order phase; session permission
is checked separately. Closure alone has no finding, but a missing expected bar remains a defect.

Owned kernel timers cover session boundaries, open-session age expiry and expected-bar grace
deadlines. Data updates quality even in silence; controls' checks and the dispatch guard recompute the
session, and risk and controls the reference, from the supplied time. This also handles a late timer without
allowing a stale reference through.

An accepted observation requests a hold only for a sequence gap, a missed bar, a stale quote or
trade, or a calendar that does not cover the time. A reference that is merely unusable, because a
quote is one-sided, an observation carries `ClockSkew` or the instrument was never observed,
requests none; risk and controls still refuse what needs the reference.

History, simulation and live input use exactly this admission path. A simulation supplies
historical processing times through `SimulatedClock`; importing history into a live node uses
live `now` and can therefore produce stale flags. Journal replay uses recorded inputs and
times and verifies outputs, rather than injecting recorded accepted-data facts as new inputs.

**Tests:** table-driven boundary tests for every row, exact duplicates versus conflicts, equal
timestamps with distinct sequences, source spoofing, a gap followed by a good tick, silence
past expiry, unsequenced-source reference eligibility, recovery generations, open/close/reopen,
weekends/holidays/short sessions, grace equality, a missing/late bar, coverage exhaustion,
off-tick representable midpoints and identical history/live traces at identical times. Pin
record sizes; test zero allocations, full stream capacity and complete partition copying.

### Strategy: restricted, deterministic callbacks

`strategy-engine` defines a statically composed strategy trait. The application's composition
root supplies implementations as `(tag, strategy)` pairs, and the `strategy` settings hold the
immutable registration records (tag, implementation and version, accounts, instruments,
parameters and capacities); the core names no particular implementation.
There is no dynamic code loading or plugin discovery in a turn. The settings have no
subscriptions: a strategy gets observations of its instruments, fees, movements and conversions of its
accounts, and its own timers and order facts. When you assemble `Production` directly, it checks tag order but does not compare the
implementation name or version with your code. A registration without a pair never
runs. The `node-app` builder checks the complete list against the registrations,
including name, version and state schema version. The full profile runs registered strategies in shadow. The data-only profile
requires an empty list. Registration order is ascending
strategy tag, fixed in the manifest, so two listeners cannot race for the same limit.

A callback receives a borrowed context: `now`, its tag and immutable parameters; read-only
accepted market data with quality flags and declared continuity mode; its own order facts and risk attribution; and the
account book read view for its permitted scopes. It receives only its own mutable state and
its restricted emitter. It has no clock, storage, network, random generator, other strategy's
state, bank operations or engine proof constructors. Book data can inform a decision without
giving the strategy authority to amend the book or reserve funds.

Inputs are accepted observations, its own timer generation, fee, movement and conversion facts after the
book changed, and facts about its orders. An order fact carries the client order id and the
status, no filled quantity or price, and arrives in a later turn on the strategy's notification
timer. Raw executions are never callbacks. Facts still reach a strategy while trading is held so
it can maintain state and request cancellation. The trading permission a callback gets reflects
the holds on the node and on that strategy only. Under such a halt, new and modify intents are
refused before risk. A hold on an account or an instrument is not visible to the strategy: risk
reserves the order and charges its rate and period windows, and controls then refuses it at
clearance. Under reduce-only, risk classifies the order and controls enforces that
classification. Cancels use a separate intent variant and require no exposure proof.

The emitter accepts place/modify/cancel intents, one-shot timer schedule/cancel requests,
requests for a hold, coded notices and decision records. A place proposal identifies the client order id, account, instrument, side, quantity,
required limit price, execution phase and deadline; ownership is the registered strategy tag,
not a tag supplied by the strategy. The strategy chooses the client order id and must make it
unique: risk keys the reservation by it, and an id that still has a reservation is refused as
`order_contradiction`. The production chain admits no modification: it refuses every modify
intent as `unsupported_intent`. Only limit orders exist, because
an unbounded market price cannot satisfy the reservation and collar contract. The closed
`ExecutionPhase` field is `Continuous` or `ClosingAuction`; a closing-auction limit order may
execute only in that auction. The proposal also identifies the calendar session occurrence so
an approval/retry cannot slip into a later day's auction. Phase/session identity travels unchanged
through `PassedOrder`, `ClearedOrder` and the command. Timer ids are allocated within a
strategy's namespace; it cannot cancel another owner's timer. Timer validation reuses `timers`
(future deadlines, generations and checked arithmetic). A strategy may request a stricter
hold, never release one or approve itself.

**Decision records.** With `strategy.registrations[].record` enabled, a callback can use
[`Emitter::record`](../rust/crates/strategy-engine/README.md#recording-a-decision) even when
it places no order. The strategy defines a `u16` code and up to four signed `i64` values.
It may include a client order id and an instrument id. Each call spends one emission.
The setting defaults to false. A disabled call returns `RecordDisabled` only to the
callback and produces no output. Other requests keep their usual checks.

The node commits the registered tag and decision as a `strategy_record` output with the
turn's time. The payload has its own `message_version` (1) inside the existing journal
envelope. It has no subscribers, delivery destination or effect on the books. Shadow
and live runs take the same path. Compare codes and values after a run with
[`Config::open_reader`](../rust/crates/node-app/README.md#read-a-stopped-nodes-journal).
Replay revision 4 requires a new stream. Recording a decision adds no strategy snapshot fields.

State has a startup capacity and a versioned logical snapshot, with fallible construction,
bounded `copy_from` and deterministic restore. Copying must include counters and pending
decisions, not only visible indicators. Callbacks depend only on context, state and manifest;
no wall time, environment, floating-point arithmetic, nondeterministic iteration or ambient
randomness is permitted. A strategy needing randomness needs an explicitly versioned, recorded deterministic state
contract; none is provided. Third-party
Rust code is not sandboxed: contract tests and dependency/lint review are required, not a
claim that a trait can prevent arbitrary I/O inside its implementation.

**Refusals:** `StrategyScope`, `UnsupportedIntent`, `TradingHalted`, `InvalidTimer` and
`IntentExpired` leave a coded disposition. A callback returning `StrategyFault` aborts the
turn through the kernel fault path; a panic requires process recovery. Emitter/capacity failure
cannot be ignored and converted to success. **Tests:** valid callbacks plus compile-fail tests
for forged proofs and forbidden handles; timer ownership; held-state fact delivery; repeat
execution and copy/restore equivalence; full-capacity and allocation checks for each supplied
strategy. `strategy_engine::testing` has a deterministic `Probe` strategy and a `Recorder` output; run
your strategies through the same checks.

### Risk: check and reserve atomically

`risk-engine` evaluates one intent against read-only instrument, market, order and book views,
then updates its own partition in one successful operation. The result is either one
`PassedOrder` (no reservation-change fact is published), or a refusal with **no** reservation/counter
mutation. Risk does not call a venue, decide whether a session is open or grant approval.

Limits are records with a stable rule id and one scope: node, venue/account, strategy or
instrument. All matching records apply, in scope order then rule-id order; a narrower record
cannot override a broader one. The `risk` settings also require a `policy_version`, and each
period and rate window must be retained by a usage window of the rule's exact scope in
`risk.capacity.windows`, or start-up refuses the rule. An amount in a currency a rule does not
list has no capacity. Every enabled account/instrument, which is every account and
instrument a strategy registration may trade, needs an explicit baseline policy: a node record or
a record of that account that covers the instrument. Missing coverage prevents startup, and a
strategy or instrument record alone admits no order (`InstrumentNotAllowed`). The chain enforces
the policies the control register was checked against. Scope records must agree on units. Quantities are
per instrument; cash/notional aggregates are per currency, with no implicit FX conversion.
The first model uses unit-multiplier instruments supported by the book. Derivative margin,
cross-currency netting and portfolio offsets require a separate valuation design.

Checks run in this order; the first failure returns its code and, where a record or a number
decided it, the rule id, scope, measured value, cap and unit. For a quantity or
price change, evaluate the complete proposed order, not just its delta.

| Rule | Calculation | Refusal |
|---|---|---|
| Instrument and order kind | Configured membership, limit-order kind and allowed execution phase; definition/revision matches; reuse instrument price, lot, tick and minimum-notional validation | `InstrumentNotAllowed`, `OrderTypeNotAllowed`, `PhaseNotAllowed`, `InstrumentRule` |
| Position policy | `LongOnly` requires the worst possible position after all open sells to remain nonnegative; every rule also caps the absolute position at `max_position` | `PositionRule` |
| No borrowing | Book cash per currency minus known waiting-fee amounts and reserved worst-case cash debits must cover this order's debit. Only [booked fills](#when-sale-proceeds-may-be-spent) contribute sale proceeds. | `CashLimit` |
| Per-order quantity and notional | Quantity and absolute price-times-quantity are at most each applicable cap | `OrderSize` |
| Per-period size | Exact rolling window `(now - window, now]` of previously risk-admitted quantities per instrument and absolute notionals per currency, plus this admission | `PeriodSize` |
| Price collar | Required reference satisfies data's eligibility predicate, independently of continuity mode. Limit price must lie in `[reference - distance, reference + distance]`, with checked arithmetic; absolute distance works for zero or negative prices | `ReferenceUnavailable`, `PriceCollar` |
| Order rate | Count risk admissions in the same explicitly configured rolling-window convention, including modifications | `OrderRate` |
| Exposure | Include filled positions and all outstanding reservations, including pending approval, unsent, unknown and cancel-pending orders; compare the worst case with every applicable cap | `ExposureLimit` |

The cash check lets a later buy spend sale proceeds from the turn that books the fill.
It never credits the part of a sell that is still working. The book records cash at each
fill and matches the venue's ledger cash when the report agrees. Operators must apply any
venue restrictions on spending unsettled proceeds separately.

For each instrument, let `p` be the signed booked position, `b` outstanding buy quantity and
`s` outstanding sell quantity. The possible filled-position interval is `[p - s, p + b]`;
opposite working orders do not net. Position exposure is the larger absolute endpoint.
Currency gross exposure sums each instrument's worst absolute endpoint times a conservative
valuation price: the largest absolute reference or outstanding limit price for that instrument.
It does not add mutually exclusive fills together or credit another instrument's offset. Every
held or working instrument in an aggregate needs an eligible reference to compute the total,
not just the new order's instrument. A missing mark makes that aggregate unknown and refuses
new exposure. Admission requests a halt of the unmarked instrument only; the request for
**reduce-only** on affected aggregate scopes comes from the breach evaluation, which runs after
data, fill, fee, movement and conversion facts. A proven reduction in a different, freshly marked instrument can still pass: its own
worst-case contribution cannot increase, and all unknown contributions must remain unchanged.
Do not substitute zero or a stale mark, or claim a known total. If the proposal changes an
unknown contribution or cannot prove non-increase, refuse `ReferenceUnavailable`. Unknown
positions, reservations or corrupt accounting state still halt; they cannot support a proof
of reduction. A stream that reports itself closed is not a missing-mark defect and does not itself trigger
these holds. An instrument not yet observed, or observed only under an older revision, does count
as unmarked even while its session is closed, and is halted if it is held or working. If another instrument is still trading while that closed stream's
quote/trade reference is unavailable, risk refuses aggregate increases and permits only the
same proven non-increasing reductions, without inventing a closure finding or using an old
quote as a current reference. Cash debit is
`max(0, signed price × quantity)`, positive for buys and negative for sells, so negative prices
do not incorrectly create spending capacity. All operations use checked `money` arithmetic.

Strategy-scoped usage is attributed from the immutable owner of an order, accepted fills and
accepted adoptions that name an owner; it is a risk projection, not a second accounting book.
An accepted adoption with an owner adds the signed quantity it added to the book to that
strategy's own position of the instrument, as its fills would have built it, and it counts
against the strategy's caps like any holding. A strategy's attributed position has no account:
it is kept for the strategy and the instrument over all its accounts, so adoptions of several
accounts, or of several steps of one, add up. Unattributed holdings (an adoption without an owner, a
reconciled holding) count at account/node/instrument scopes and cannot be claimed by a
strategy to gain headroom. Nothing else attributes: not a reconciliation, a command or a
later input.
Book positions remain authoritative for account-wide rules. Restoring attribution requires
the same accepted fill and adoption history and owner records.

`reduces_exposure` is a computed result, never an intent flag. It is true only if the order
moves an existing position toward zero, cannot cross zero after **any subset** of other
outstanding orders fills, and increases none of the applicable worst-case exposure measures.
For a sell, its quantity must not exceed the lowest positive position remaining after all
other sells; for a buy, it must not exceed the absolute highest negative position after all
other buys. The rule must hold for both the account's position and the strategy's own, whether or not a
strategy rule exists. A strategy can therefore reduce only what its own fills built up or an adoption
named it owner of: under reduce-only, reconciled or unattributed holdings cannot be reduced by
a strategy. Attribution has no account, so an order of another strategy that has an attributed
position of the same instrument from another account (built by fills or by an adoption) proves a
reduction on this account too; attribution for each account is [not built](#not-built-yet).
Flat, unknown or ambiguous cases are false. This conservatism prevents two individually
reducing orders from jointly opening the opposite position. Reduction does not waive size,
price, cash or rate checks. When already above an exposure/position cap, only a proven reduction
that does not worsen that breached measure may pass that cap; other rules still apply. The
same non-increase proof permits reduction of a known contribution in an unknown aggregate
as described above; the order's own reference and all position quantities must be known.

`PassedOrder` privately owns the normalized proposal, reservation id/generation, matched rule
version, reference revision, execution phase/session, decision time and reduction result. It is
move-only, not deserializable and not a permanent approval. A reservation is made before it
exists. Rechecking an existing reservation is a distinct operation: exclude its previous contribution, verify the
replacement atomically and issue a new proof without double charging that admission's rate.
An approval's recheck is not a new admission. The reservation operations for a modification
exist in `risk-engine`, but the production chain does not call them, as it admits no
modification.

| Reservation transition | Rule and evidence |
|---|---|
| Made | Record owner, order/proposal identity, remaining quantity, cash/exposure amounts and generation in the same turn as risk acceptance |
| Waiting for approval / staged / committed but unsent | Keep the entire reservation; holding approval or delivery does not create free capacity |
| Partial fill | Only after `NewExecution::apply` succeeds, transfer filled quantity into booked exposure and reduce the working remainder atomically; duplicates do neither |
| Modify | Retain the component-wise worst of old and proposed remaining exposure until the venue confirms. Only one unresolved modification is allowed. Not reached: the production chain refuses modify intents |
| Cancel requested or send unknown | Retain remaining exposure; requesting cancellation or timing out proves nothing about the venue |
| Definitive rejection/cancellation/full fill | Release unused remainder once execution provides the correlated terminal fact. Late fills still book and may raise a breach; released exposure is never used to reject a real fill |
| Local denial, approval expiry or unsent suppression | Release only after execution commits a terminal, definitely-never-sent disposition; uncertainty keeps the reservation |

Rolling-window usage charges successful risk admissions, even if controls later denies them;
it is not refunded by cancellation or rejection. A modification, once admitted, charges its complete proposed
size, a deliberately conservative policy that cannot be evaded by repeated replacement.
Window entries expire by recorded `now`, never by an unrecorded timer or early eviction. New
market marks, fills, fees (including waiting fees), cash movements and conversions also refresh exposure
and available cash; an existing breach emits a report and requests reduce-only. Unknown valuation
uses the scoped restriction above; unknown accounting/order state halts. A recorded waiting fee
is a known liability with a bounded association wait, not unknown accounting state.
Book actual fees and withdrawals even
when they breach a limit, then restrict trading; never refuse an evidenced cash debit to keep
the risk projection within a cap. A breach report names
rule id, scope, measured value, cap, unit, reference and cause. An ordinary refused proposal
emits the same evidence without imposing a hold on otherwise valid trading, as does an approved
order that fails its recheck. At that recheck a refusal by a rule is a decision, so the turn
commits, withdraws the waiting request and records the refusal with its limit: a limit that no
longer holds is an outcome to keep on record, and rolling it back would leave the approval waiting
with no trace of why. A failure of risk's state, capacity or arithmetic is not a refusal:
it rolls the turn back, also in a recheck, as `risk_state`, `capacity_reached` or
`arithmetic_overflow`.

**Tests:** each boundary at/above/below its cap; all matching scopes; no mutation on refusal;
two intents competing for the last capacity; opposite orders and two reducing orders; signed
prices; missing currency/reference; a held instrument without a mark alongside a proven
reduction in another instrument; refusal to increase an unknown aggregate; fee/withdrawal
cash breaches; waiting-fee cash deductions and atomic replacement by booked debits without
double charging or freeing cash; rolling-window endpoints; partial/duplicate/late fills;
modify uncertainty and reservation retention; approval recheck without double charging;
copy/restore and compile-fail proof construction. Arithmetic, capacity and unpriced exposure
fail closed, with zero venue calls and whole-turn rollback where required.

### Controls: permission, procedure and evidence

`controls-engine` owns trading permission. It consumes risk's proof but does not recalculate
risk's numeric rules. It keeps a monotonic permission epoch; restrictive changes invalidate pending clearance.

The immutable **control register** contains, for every rule/control: stable id, covered risk,
type (`Preventative` or `Detective`), accountable owner tag, enforcing engine, trigger/cadence,
evidence schema/version, and last-test record (test identity, version, result and time, or
explicit `NotTested`). The partition holds a last run, result and finding id per control; in
the production chain only detectors and the release of a stale data hold record one, so mandatory
controls and risk rules have none. Test evidence is what your manifest declares: start-up checks
that it says passed, for the configured version, and verifies nothing else. Startup
rejects duplicate ids, missing ownership or unsupported enforcers; a required control whose
configured implementation version lacks passing test evidence prevents activation. Risk's pre-trade rules have register
entries whose evidence is the risk decision record.

Mandatory preventative controls cover startup reconciliation, current session/calendar,
eligible reference data, effective holds, approval validity and command deadline. They run when
an order is cleared, at the final barrier before the commit, and in the dispatch guard; nothing
checks them before the strategy runs. A proven reduction needs no reference price at clearance or
the final barrier; the dispatch guard skips the reference only under a reduce-only hold. Detective
controls are the registered detectors, which consume data, quality, accounting, order and control
facts within the turn and their own timers; no polling thread reads mutable engine state.
Findings come from detectors, from a late control timer and from contradicting approval
decisions. A finding records its id, control and version, scope, severity, reason, observed
values and limit, then requests a hold. Conditions that data, execution and portfolio raise
(engine faults, cash and overdue fees among them) and risk's breaches become holds directly,
with no finding record. Repeated findings update
the same active `(control, scope, reason)` hold while retaining every occurrence in the journal.

**Detector interface.** `controls-engine` defines a statically composed detector trait; the
application registers implementations by stable id/version, permitted scopes, fact subscriptions,
timer cadence, immutable parameters and state schema version. Calls occur in ascending detector
id order. Detectors see a fact after the strategy has: delivery order is data, strategy, risk,
controls, and a detector's hold still applies before the order leaves. Inputs are a closed set of typed data, accounting, order and control facts and that
detector's own timer firings. Context contains `now`, parameters and borrowed read-only views
within its scopes; it has no engine write handle, proof constructor, port, clock or strategy
emitter. Its only output is a bounded **finding**, including the requested restriction and
evidence. Controls validates its registered scope/restriction/release policy and owns the hold;
a detector cannot place/release a hold or submit an order itself. A finding's reevaluation
outcome may be `ConditionCleared`, providing evidence for controls' release rule rather than
permission to release an operator hold. Controls schedules the registered owned timers.

Detector state is preallocated, bounded, versioned and supports allocation-free `copy_from`
and deterministic restore, including pending comparison keys and last evaluation. The same
determinism, dependency review and contract tests as strategies apply; a trait is not a Rust
sandbox. Callback/state/output failure follows `NotApplied`, never a silently skipped control.

The built-in **cross-source price comparison** detector binds two distinct configured sources
for the same instrument, price field and calendar bar interval. Both streams must use the
instrument grid or both declare the same numeric step. Mixing grids faults the detector when
armed, even if an explicit step equals the current instrument tick. Choose the same adjustment
basis on both sources. The detector compares, for example,
their bar closes at the same expected close time, not two unrelated latest values. On either
arrival and at `expected_close + comparison_grace`, it evaluates the pair. Two usable values
with absolute difference **greater than** the configured threshold produce `SourceDivergence`;
equality passes. If either usable value is missing at the deadline, produce `SourceMissing`.
Evidence records both source ids, comparison key, both values (explicit `Missing` where absent),
quality, threshold and deadline, and requests the configured `ReduceOnly` or `Halted` hold.
No bar is expected on a calendar holiday, so that alone cannot produce a missing-source finding.
Successful reevaluation emits condition-cleared evidence; the configured release rule still
applies. Pending pairs have a fixed capacity, and overflow faults instead of dropping a comparison.

**Phase-aware sessions.** The calendar holds per-listing and per-session
occurrence phase records: execution interval, order-entry interval and venue submission cut-off.
Both intervals are half-open UTC intervals. A closing auction's order-entry interval includes
its collection period before auction execution; a continuous phase uses its continuous session.
Controls checks the proposal's `ExecutionPhase` and exact session occurrence against this
record, requiring `now` in its order-entry interval and strictly before the cut-off. The
command deadline is the earliest of intent deadline, the time of risk's decision plus the
command TTL, entry-interval end and venue cut-off. An approval's recheck is a new risk decision,
so under `EachOrder` the TTL starts again there, and only the intent's own deadline bounds the
time from proposal to send. Execution eligibility remains confined to the named phase's execution interval;
the entry deadline is not a request to cancel a resting auction order at the cut-off.
Unknown phase coverage or an unsupported venue phase refuses, without falling back to continuous.
Clearance judges the order's own phase; the final barrier and dispatch repeat the check,
including after approval waits. One closed phase must not hide an open auction-entry phase.
Calendar construction validates interval ordering, occurrence identity and
`entry_start < cut_off <= entry_end`, and records the version for replay. Order proposals, order state and commands carry the phase and session with versioned wire
mappings. The production chain modifies no order. Cancels have their separate path.

| Hold property | Contract |
|---|---|
| Identity/source | Stable id and source fixed as control, risk limit, operator, strategy request or kernel fault; a caller cannot impersonate another source |
| Scope | Node, account, strategy or instrument; all matching holds intersect for an order |
| Restriction | `ReduceOnly` or `Halted`; no holds means `Active`, reduce-only permits only a currently reducing proof, halted permits no place/modify. Cancels remain eligible |
| Release | `ConditionClears` requires evidence from that control's successful reevaluation; `OperatorRelease` requires an authorized, journalled release decision and whatever the hold's reason requires, listed below |
| Lifetime | No implicit expiry, restart clearing or approval side effect. An operator's `ReleaseHold` names source, scope and reason, not a hold id: it releases whatever hold has that key when it is processed, also a newer one than the operator saw. It cannot clear holds of another key |

Session closure is a permission check, not by itself a finding or hold. The stale data hold
clears on its condition; closing does not clear any gap or conflict hold. A strategy's hold is
an operator's to release. The start-up hold is node-scoped, halted and operator-released only
after complete order, position and cash reconciliation, usable data and session state, a healthy
audit log where it is enabled, and the configured activation approval. Usable data means that
every instrument with a data stream has a usable reference or reports itself closed: an
instrument with a stream and no `data.references` entry is never usable, and the start-up hold
then cannot be released.

What an operator's release is checked against depends on the hold's reason. Every one needs the
release role in the hold's scope.

| Hold's reason | Also required |
|---|---|
| Start-up, fault | The prerequisites above and below |
| Lost session, ingress gap | A later reconciliation, below |
| Breach | Nothing of its rule, or for cash the account's cash, is broken or unknown at its scope; a value unknown because a stream is closed counts |
| Overdue fee | No fee of the account is overdue, and the account has reconciled since the hold was last asked for |
| Kill | The orders of its scope are resolved |
| Audit log | Not an operator's: controls removes it on a healthy reading of the log |
| Operator, strategy, late timer, and a finding, which includes every data gap or conflict hold and engine fault request | Nothing else: no recovery evidence is checked |

Each cause for which the data engine asks for a hold has one release rule. A hold released by
condition cannot be released by an operator.

| Data cause | Hold's code | Release |
|---|---|---|
| A quote or trade is stale | `StaleData` | By condition: every quote and trade stream of the instrument has a current observation without a defect, or its session is closed, or it has no observation |
| A bar stream missed an expected bar: a gap | `IngressGap` | Operator |
| A sequence gap, or a lower sequence or other generation | `IngressGap` | Operator |
| The same sequence with other contents | `DuplicateConflict` | Operator |
| A time defect: an event time before the latest, or beyond the allowed skew | `InvalidInput` | Operator |
| The calendar does not cover the time | `CalendarUnavailable` | Operator |
| An unknown source, stream, instrument or revision | `InvalidInput`, `UnknownInstrument` | Operator |

A release by condition is decided when controls hears of an admitted observation or of a change
of a stream's quality, from the data as that turn leaves it. It is a journalled release in the
turn of that observation or reevaluation, with its evidence. It needs a reading of the clock
strictly after the hold was last asked for: an observation at the same reading releases nothing,
and the next observation, quality change or close does.

The stale data hold belongs to the register's reference data control. Risk's halt of an
instrument it cannot value also carries `StaleData`, belongs to the holds control and is an
operator's to release. They are two holds: each ends by its own rule while the other stands.

For the start-up hold and the fault hold, reconciliation means, for every account: the books
agree with a report whose cutoff is after the hold was last placed, execution's own comparison
of its latest order report ended complete and agreeing with such a cutoff, both on the same report
(by its request id), and no order's outcome is unknown. A comparison that has not ended, one that ended incomplete (dropped rows included)
and one that differs are evidence for nothing, whatever the books say; the refusal is
`release_order_report_not_agreed`. Execution compares one report at a time, and a new request
ends the pending one incomplete.

A lost venue session (`SessionStatus { connected: false }` of the node's venue) and an
`IngressGap` each place a node-scoped, halted, operator-released hold of their own, in a
reserved slot; it advances the permission epoch, so a place cleared before it does not leave.
Releasing the session's hold needs the session reported up since the last loss (and since the
last `Start`), then a reconciliation of every account asked for after that report which agrees,
and no order of unknown outcome. The gap's hold needs the same of a reconciliation asked for
after the last gap. "After" is strict, by the clock's readings: a reconciliation asked for at the
same reading as the reconnect or the gap does not count, even in a later turn, and the operator
asks again at a later reading. A further loss or gap moves that point forward. Neither time, a restart,
another venue's or the audit log's status, nor a reconnect alone releases either hold, and
nothing is resent or cancelled because of one.

The sticky kernel fault hold occupies its
reserved slot and additionally requires that no timer is still suspended and that the inputs not
applied are made good. No failed input is tracked one by one: they count as resolved once the books and
the order report of every account agree with a report asked for after the failed turn (strictly
after, by the clock's readings), with no order of unknown outcome. An operator cannot approve away an
unresolved fault.

#### Rearming a suspended timer

A reconciliation rearms the suspended timers when, for every account, the books agree with a
report asked for after the fault hold was last placed and execution's own comparison of that
report ended complete and agreeing. An order of unknown outcome does not hold this back; it
still holds the release back. Controls asks for it when either comparison ends, and the node
arms each suspended timer at the next instant after that turn's time, with a new generation, so
it fires once however many deadlines it missed. Each is published as a `TimerRearmed` fact, from
which its owner takes the deadline to expect. The turn publishes one such fact for each
suspended timer, so the queue and the output list need that room. A strategy that tried to move or cancel the timer
while it was suspended was refused, and gets this firing.

Approval policy is one explicit choice for each trading scope: `EachOrder`, `EachActivation`
or `None`; overlapping policies use the stricter order in that list. An order no entry of `approval_policy`
covers is approved each time. `None` removes discretionary
approval only, never mandatory holds or checks. `EachActivation` authorizes a permission epoch
until its configured expiry; restart or a new restrictive hold invalidates it. `EachOrder`
binds approval to request id, immutable order/proposal revision, scope, permission epoch and
expiry. Principal tags are authenticated at the port and checked against configured role/scope
permissions here. An approval of one revision cannot authorize a price/size modification.
Activation may be approved for the current held epoch before release; it grants no permission
while that hold remains. Release preserves that epoch; another restrictive change increments it
and invalidates the grant. This avoids requiring active trading in order to approve activation.

Each operator command needs a role of its principal in the command's scope. A principal scoped to
the node is in every scope.

| Operator command | Role | Scope it must be held in |
|---|---|---|
| `Halt` | halt and cancel | the scope it names |
| `Kill` | halt and cancel | the scope it names |
| `ReleaseHold` | release hold | the scope of the hold it names |
| `Cancel` | halt and cancel | the order's account, strategy or instrument; the node for an order that is not known |
| `Reconcile` | release hold, or halt and cancel | the account it names |

A command without its role changes nothing and sends nothing. The refusal is journalled as
`OperatorRefused` with the command id, the principal's tag, the command and the reason: the
missing role (`release_hold_or_halt_cancel` for a reconciliation), and the audit log holds it as a
control decision.

A reconcile or a release is also carried out only while its request is valid, and at most once
while it is valid. The command carries the expiry its request was signed with (`expires_at`),
from the operator endpoint into the node's operator input. Controls refuses a reconcile or a
release whose expiry is not after the turn's time, and records it as `OperatorRefused` with the
reason `expired`; so a release that the broker delivers late releases nothing. It also refuses one
whose expiry lies further ahead of the turn's time than `controls.command_lifetime_ms` (one hour
by default), with the reason `lifetime_too_long`, and does not remember it: no signer can keep an
id, or fill the memory, for longer. A halt, a kill and a cancel are judged by their role alone and
are carried out whenever they arrive: the endpoint has already answered that they were published,
a halt that takes effect late is seen and can be released, and a kill the node dropped would be
recorded as a fact nobody is sent.

Controls remembers each reconcile and release it admits, with its id, its content and its expiry,
until that expiry. The same id with the same content and expiry changes nothing and is recorded as
`duplicate`; the same id with another content or another expiry is refused as a `conflict`, with
the code `duplicate_conflict`. So sending the same signed request again cannot release a hold of
the same key placed in between, or start a second report. Signing it again under the same id is a
conflict until the first has expired, and after that it is a new command, which is taken: look at
the node's holds before signing again. A command is remembered when it is admitted, not when it
has had an effect: a release that its own conditions then refuse, or that names no hold, stays
remembered, and the same command again is a duplicate that judges nothing, so a late copy never
releases at a time its signer did not choose; to try again, send a new command id. The memory is
bounded by `controls.capacity.commands` (positive): when it is full a reconcile or a release is
refused with `capacity_reached`, and no other command is. The memory is part of the controls
state: it is copied, saved and restored with it, and replays the same from genesis and from a
snapshot.

Approval decisions need the approve order role, or the activate role for an activation.
There is no role for attesting accounting evidence: nothing attests it, as accounting inputs are
accepted by their source's permission and carry no principal.

For `EachOrder`, risk reserves first, controls stores an approval request and consumes the
ephemeral passed proof; execution records `WaitingForApproval` as a local lifecycle state.
There is no cleared order and no outbound order command. `orders` has the status `WaitingForApproval` for this; waiting metadata is not a second
order state machine in controls. Controls owns the decision, execution owns the order state. Approval requests are
durable external obligations released after commit, like notices.

An approval input checks principal, identity, epoch and expiry, then sends the stored proposal
back through risk against **current** state using its existing reservation. Only a fresh pass
can reach final controls clearance. Denial, expiry, a failed recheck or an intervening hold
terminates an unsent waiting proposal and releases its reservation through execution's local
disposition; a new request is
needed to try again. Timers make expiry observable without another market event. Duplicate
identical decisions are idempotent; conflicting decisions produce a finding and hold. Approval
waits never persist a usable `PassedOrder` or `ClearedOrder` across turns.

The **kill switch** atomically places an operator-release halt and starts a deterministic sweep
of matching open orders. Local unsent proposals are suppressed; working and unknown orders get
cancels/reconciliation, not an assumption of closure. The halt is committed before any cancel
leaves. A bounded cursor over the order table and continuation inputs split a large sweep into
turns, each using existing output budgets and stable cancel ids. The hold stays until all orders
are resolved and the operator releases it. Unavailable transport, read-only connections or
unknown cancel outcomes produce evidence of incomplete cancellation; the kill switch never
claims success from merely enqueueing cancels. This retains `venue-access`'s construction rule:
a read-only connection has no write or cancel operation.

At finalization, controls alone creates `ClearedOrder` by consuming a fresh `PassedOrder`,
checking current holds, phase/session and cut-off, calendar freshness, approval and deadline.
It binds the immutable proposal and reservation generation to the permission epoch and the
reference revision. Execution can stage an opaque command from it; a final barrier rejection creates a disposition instead.
Only the runtime can later create a committed dispatch capability. Evidence records for pass,
refusal, finding, approval and release contain control id and version, phase, scope, cause,
permission epoch, rule version, reference revision and decision code. They name no order and no
approval request, and a pass or refusal at clearance or at the final barrier is published without
the hold's reason: read the other records of the turn for those. A refusal by the final barrier
is reported to the node as `command_expired` or, for every other cause, `trading_halted`. They
use bounded typed fields; rendering and
external audit publication happen after commit.

**Decision codes** are the stable names of `DecisionCode`
(`rust/crates/controls-engine/src/evidence.rs`): `permitted`, `held`, `reduce_only_held`,
`unreconciled`, `stale_proof`, `calendar_unavailable`, `phase_unavailable`,
`session_unavailable`, `auction_cutoff`, `data_unusable`, `command_expired`; `approval_required`
(waiting, not a terminal rejection), `approval_granted`, `approval_denied`, `approval_expired`,
`approval_stale`, `principal_not_allowed`, `activation_required`; `finding_raised`,
`condition_cleared`, `killed`, `hold_released`; and for a refused release `release_unknown_hold`,
`release_not_owner`, `release_wrong_rule`, `release_not_authorised`,
`release_startup_not_reconciled`, `release_fault_not_reconciled`,
`release_startup_data_unusable`, `release_startup_session_unusable`,
`release_startup_not_approved`, `release_startup_audit_log`, `release_fault_inputs_unresolved`,
`release_fault_timers_suspended`, `release_condition_not_cleared`, `release_sweep_incomplete`,
`release_fees_unresolved`, `release_account_not_reconciled`, `release_limit_broken`,
`release_session_not_restored`, `release_interruption_not_reconciled` and
`release_order_report_not_agreed`. A required control without passing evidence is a start-up
error (`NoPassingTest`), and a detector's source difference or missing source is a finding, not
a code. **Tests:** strictest overlapping hold; both barriers; late detector finding
invalidates earlier staging; exact hold release; start/restart/fault recovery; all approval
policies, duplicates, conflicts, changed proposals and expiry; kill sweeps beyond one turn;
cancel during halt; continuous versus auction entry, exact cut-off and approval past cut-off;
detector read-only/emitter compile-fail contracts, timer ownership, missing/mismatched source
pairs, threshold equality, condition-cleared evidence and bounded copy/restore; evidence replay equivalence.

### Execution: lifecycle and dispatch

`execution-engine` wraps `orders::Order`, `OrderEvent`, `CommandOutcome` and `ExecutionLedger`.
It owns ids and transitions, not risk or cash calculations. An order that needs approval is
recorded as `WaitingForApproval` with no command, and an order that was definitely not sent
closes as `NeverSent`; the others are `PendingNew`, `Working`, `PartiallyFilled`, `Filled`,
`Cancelled` and `Rejected`. A cancel of a waiting order closes it locally; a cancel of a working
order leaves it working until the venue confirms. **An order cannot be modified**: a strategy's
modify is refused ([not built](#not-built-yet)).

```mermaid
flowchart TB
  new(("a new order")) --> pending["PendingNew"]
  new -- "needs approval" --> waiting["WaitingForApproval"]
  waiting -- approved --> pending
  waiting -- "not approved, or cancelled" --> never["NeverSent"]
  pending -- "certainly never left" --> never
  pending -- acknowledged --> working["Working"]
  pending -- rejected --> rejected["Rejected"]
  working -- "a fill" --> partial["PartiallyFilled"]
  working -- "the last fill" --> filled["Filled"]
  partial -- "the last fill" --> filled
  working -- cancelled --> cancelled["Cancelled"]
  partial -- cancelled --> cancelled
```

A waiting order is not approved after a denial, an expiry, a failed recheck or a new hold. The
venue may also fill or cancel an order before it acknowledges it. A fill that arrives after a
cancel is booked, and the order stays `Cancelled`.

An order is for one instrument on one venue account. A place command carries both, the scope
(venue and account) and the instrument; the order records them from its place and no event
changes them. The staged place command takes them from the order that passed risk. A cancel
names neither and is tied to its order by client order id. A venue adapter takes the account and
the instrument from the place, never from its configuration alone: configuration may say which
ones it serves, and it refuses a place for any other. A fill reaches an order only if its scope
and instrument are the order's; otherwise it is refused and nothing changes.

The client order id is the strategy's, and risk keys the reservation by it. An approval resumes
the same order under the same id and reservation. Command ids are deterministic
(`<execution.id_namespace>-<number>`), fixed before staging, included in the turn and never
regenerated. The partition keeps the proof a place was cleared with and, for each command, its
id, deadline and delivery state. Venue acceptance of delivery does not prove acceptance of the
order or execution of a fill.

**Delivery results.** `Success` records delivery and awaits order facts. `Refused` is
definitive. `Unknown` keeps the order and its reservation, asks for a halt of the account and
emits a read-only query under the original command and client order ids; your program drives the
query port. A timeout is never turned into a rejection. A command the port reports as **not
sent** (`NotSent`) ends the same way as `Unknown`, with a halt of the account: the node never
takes the report as proof. The node does not know that a connector client is read-only, so with
`read_only` access it still stages orders, and each one ends this way.

**An unseen command is not sent again.** Sending a command a second time
[is not built](#not-built-yet). What a "not found" answer does depends on what
`execution.venues` declares for the venue:

- `absence_is_final`: the command is settled. A place closes as `NeverSent` and releases its
  reservation; a cancel counts as refused, so that a later one may be staged. An observation
  older than the unknown outcome settles nothing.
- `duplicate_send: "idempotent"` alone: nothing changes, and before the command's deadline
  nothing is reported either.
- neither: nothing changes and the answer is refused as `delivery_unknown`.

A command that is not settled stays unknown until a venue fact settles it.

Cancels need no exposure proof, but do need the right owner and a stable command identity, a
durable commit and a port that can write. Trading holds, approvals and stale prices do not block
them. A strategy cancels its own orders; an operator's cancel needs the halt/cancel role in the
order's scope. One cancel is outstanding per order and a repeated request stages nothing. A new
one may be staged after a definitive refusal, or after the deadline when no unknown outcome is
recorded.

**Dispatch guard.** Immediately before sending, the runtime asks `node` a read-only question
about the committed command: `Eligible`, or `NeedsDisposition(code, command_id)`. A cancel only
has to be still staged and within its deadline. A place is held when any of these no longer
stands: no stop latch; the order exactly as staged; its deadline; the reservation's generation,
the risk rule version, the instrument definition revision and the book revision it was cleared
with; the calendar's coverage; a usable reference price (unless the scope is reducing only);
controls' permission, including reconciliation, holds and the phase's entry interval and cut-off;
no restriction since clearance; and its approval still in force.
[The `node` README](../rust/crates/node/README.md#dispatch-guard) gives the code of each. A new
price does not by itself make a place stale, and risk's checks, such as the price collar, are
**not run again**. A held command is **not rechecked and sent later**: it returns as an input,
execution records it as never sent, the order closes and its reservation is released (a held
cancel is forgotten and its order stays as it was). The guard writes no state. The runtime sends
an eligible command without an intervening turn and alone makes the dispatch capability the
orders port accepts. Transport results return as inputs.

**Reconciliation** starts only when an operator asks for it, with a release-hold or halt/cancel
role on the account. The node asks for none at start-up or periodically, and a report has no
timeout ([not built](#not-built-yet)): one that never ends stays staged until another is asked
for. Its rows are of four kinds (open orders, executions of the window asked for, positions and
cash balances) with an end marker for one request, scope and cutoff. The marker asserts
completeness of each kind separately: execution takes orders and executions, the books take
executions, positions and cash. A kind that was not read, whose read failed or that left a row
out is not complete, and in it a missing row means nothing, not zero. Execution compares both
ways: an unexpected venue order or execution, a different quantity, filled amount or phase, a
working order missing from a complete report, and every unresolved command are refused, with one
halt of the account. It asks again about missing and unknown commands. A report changes no order:
absence from a list is not a cancel. A report with more order and execution rows than
`execution.capacity.report_rows` ends `Incomplete`. A large report is compared over several
turns, and it counts as agreement only once everything is compared.

A **start-up** or **fault** hold is released only if, for every account, execution's own order
report and the books agree **with the same report**, late enough for the hold, and no order's
outcome is unknown. A failed turn's hold also needs a report asked for after the failure
([the controls rules](#controls-permission-procedure-and-evidence)).

**Fills** follow exactly one path: `ExecutionLedger::admit`, then, for `Admission::New`,
`NewExecution::apply(&mut order, &mut book)`. `node` supplies the booking bridge `node::Books`,
which delegates to `portfolio-engine` and its `Book`; the borrowed witness never enters the bus.
Order, ledger and book change before any accounting fact is published or risk is adjusted.
Duplicate fills change none of them. Conflicting or too old executions halt for reconciliation.
Late fills after a cancel and overfills are accounted in full and reported, never clamped. A
booking or capacity failure discards the whole turn (`NotApplied`).

**Refusals** carry the codes `order_contradiction`, `unknown_order`, `delivery_unknown` (also for
too many unresolved commands), `command_expired`, `shadow_withheld`, `stale_clearance`, `duplicate_conflict`,
`execution_too_old`, `overfill`, `cancel_incomplete` and the kernel's arithmetic and capacity
codes.

### Portfolio: accounting and venue truth

`portfolio-engine` owns one bounded `portfolio::Book` per configured venue/account
scope, inside the node banks. The book remains the sole owner of FIFO lots, signed quantities,
cash and realized profit. Opening cash and initial holdings are explicit manifest/replayed
accounting inputs, never inferred from an absent report. The book takes fees, cash movements, conversions
and adoptions of positions the account already holds. Corporate actions, multipliers and
settlement conventions are not silently approximated.

A strategy reads `Position::lots()` through `context.accounts.book(&scope)`. Each item gives
the unsigned quantity, price and opening time in booking order. A fill opens a lot at its
execution time, even if it arrives out of order or its time lies ahead of the node clock.
An adopted lot carries the stated opening time or `None` if unknown.
A partial close preserves the remaining lot's time.
A reversal consumes the oldest lots first and opens the excess at the reversing fill's time.

Snapshots save `opened_at` on every lot, including in the frozen book used for reconciliation.
The value is Unix nanoseconds or an explicit `null` for an unknown time. A missing field
prevents restore. Replay revision 4 reads no earlier stream, so start a new stream when upgrading.

#### When sale proceeds may be spent

The book updates cash at each fill. When the report agrees, book cash equals the venue's
ledger cash. From the turn that books a sell fill, the cash check lets a later buy spend
that fill's proceeds. A buy can never spend the expected proceeds of the part of a sell
that is still working. The node does not enforce venue restrictions on spending unsettled
proceeds. The operator must follow the venue's rules separately.

For example, start with no cash and sell two units at a limit of 10.50 USD with no fees.
While both units are working, a buy for 21 USD fails with `cash_limit`. If both fill at
10.50 USD, the same buy passes on the very next turn. If only one fills, a buy for
10.50 USD passes on that turn and a buy for 21 USD still fails. The simulator test
`a_buy_can_spend_only_the_booked_part_of_a_sell` runs this example.

#### Adopting positions the account already holds

A new stream starts from its opening cash with no positions. An account that already holds
positions starts the stream with an **adoption**, an accounting input recorded in the journal like
a fee or a cash movement. It names the book's scope, one instrument, the lots held (a signed
quantity, a unit cost and an opening time each, oldest first, at most seven so that the input keeps its fixed
size), an evidence id for the record that shows the
holding, and optionally the strategy that owns it. It changes the position and its lots only: no
cash, no realized profit, no order and no execution. Cash stays the opening cash of the
configuration; a book that has no balance in the instrument's currency gets one with zero in it.

The [adoptions file](../rust/crates/accounting-file/README.md#adoptions) accepts an optional
`opened_at` column of RFC 3339 instants with offsets, exact to nanoseconds. An empty cell or
absent column means unknown. The node respects file order and accepts future instants.
Each journal adoption lot requires `opened_at` as signed Unix nanoseconds or `null`.
A change to this value alone conflicts on redelivery and changes the opening digest
(`adoptions_sha256`), requiring a new stream.

An instrument held in more than seven lots is adopted lot for lot by several adoptions, each with
its own evidence id: merging lots cannot always keep the cost basis exact (1 at 10 and 2 at 11
have no exact unit cost) and nothing here rounds. Each further adoption of an instrument, in the
opening, appends its lots after those already adopted, oldest first. All the adoptions of one
instrument have one sign and one owner, and the position's lots stay within
`lots_per_position`.

An adoption is accepted only:

- from a source bound to the book for the kind `adoption` in `accounting_sources`;
- in the opening of the stream: while the node's start-up hold has never been released in this
  stream. Controls remembers that the hold was released, in its saved state, so it survives a
  snapshot and a restart, and a restart does not open the stream again. Later, an adoption is
  refused with `adoption_outside_opening`;
- for an instrument of the data engine's selected revision, with every quantity on its lot grid
  and not zero, all lots of one sign, at most `portfolio.books[].limits.lots_per_position` of
  them, and a valid price for each cost. A book refuses (`adoption_position_held`) an adoption of
  an instrument whose position was not made by adoptions alone: one a fill opened, and one that
  was opened and closed again, though it is flat. A position carries a mark that a fill has been
  booked on it, and an adoption is refused by that mark, not by a profit realized. Too many lots
  fail the turn with the capacity code, and nothing changes. An adoption is all or nothing;
- with an owner, if one is named, that is a strategy registered for the account and the
  instrument. Otherwise it is refused before anything changes.

The book's record of an adoption remembers which lots of the position are its own. An identical
redelivery, while the position still holds those lots where they were put, is a duplicate, also
after a later adoption of the same instrument, and other contents under the same evidence id are
a conflict that asks for a halt, as for a fee. A wrong adoption is not corrected in its stream:
it takes a new stream.
An accepted adoption publishes one bounded fact with the position's signed quantity, the number
of its open lots and its cost basis, so the reports, the projections and risk's account-wide view,
which read the book, follow it.

Quantities are not taken on the record's word: the start-up hold is released, as always, only
when the books agree with the venue's report, so an adoption that does not match what the venue
holds is a position mismatch and the node stays halted. Unit costs are the record's own and are
checked against nothing: they set the cost basis and the profit a later fill realizes against
them. An execution the venue lists from before the adoption is `Foreign` unless a classification
recorded it as `PreAdopted`. An adoption that names an owner is that strategy's own position in
risk, as [Risk: check and reserve atomically](#risk-check-and-reserve-atomically) says; one without
an owner is attributed to none.

#### Reclaiming closed orders

`execution.capacity.orders` bounds the orders the partition holds. A closed order stays while
anything may still need it and may leave once all of this holds:

1. it is closed (`Filled`, `Cancelled`, `Rejected` or `NeverSent`) and has no command of unknown
   outcome;
2. no cancel of a kill's sweep is still due for it; and
3. the partition has taken nothing about it for longer than `execution.closed_order_retention`:
   no change of the order, no venue report or result of a command that it accepted, even a
   repeated one, no row of the report being taken that names it, and no new fill, counted from a fill's execution time where that is later than
   the time it was taken.

The retention is at least `execution.ledger.retention`, which is its default. So the turn that
closed the order has committed and its outcome is durable, every execution of the order is past
the ledger's horizon, and a report no longer asks for any of them.

**When.** Only a new order that finds the partition full reclaims: every order that may leave
does, in that turn, before the new one is recorded. Until then a closed order stays and is read
as before. If none may leave, the turn fails as for any full partition. The same turn drops the
ledger entries its horizon has passed. The work is one pass over the order table and the expired
ledger entries, both bounded by their capacities, and allocates nothing. Time is the turn's
recorded `now`, so a replay and a restored snapshot reclaim the same orders. An order whose
saved form predates the rule has no time to count from and stays.

A sweep keeps its count of due orders, which no reclaimed order is part of, and its place, which
is a client order id and not a position in the table.

**Afterwards** the partition does not know the order:

- A venue's order event, a result of sending or an answer that a command was not seen changes
  nothing. It is reported as for any unknown order. A venue's order event also asks for a halt of
  the account it names; a result of sending names none and asks for no halt, and neither does a
  "not seen" answer.
- A report row changes nothing either, and the report's comparison halts the account over it: an
  order row as `UnknownOrder`, a row of an execution the ledger no longer holds as
  `OrderContradiction`.
- A command of the order that the dispatcher still has, such as a cancel overtaken by the last
  fill, is held back or given back, and the report of either changes nothing.
- A fill is refused as `UnknownOrder` with a halt of the account and is not booked. A repeat of a
  booked execution is therefore never booked again. A first report of one that was never booked
  is not booked either: reconciliation shows the difference.

**Fees.** A fee for an execution of the order may be confirmed, and reaches the order's strategy,
for as long as the partition holds the order, which is at least the retention. Once the order
has left, neither the ledger nor execution confirms the execution: a fee that arrives then waits
and falls overdue like any fee without a confirmable execution, unless a bound source
[confirms it](#portfolio-accounting-and-venue-truth), and no strategy is told of it as
applied. A confirmation made while the order was held still applies its waiting fee, and
reaches no strategy either, as the owner is no longer known. A redelivered fee that was applied is still a duplicate, which the book's own identity
table decides. Set the retention to cover the latest fee a venue may report.

**Client order ids** must not be used again. The partition refuses an id it holds, and cannot
tell that a new order has the id of one that has left.

**One accounting path.** `portfolio` owns typed fee, cash-movement and conversion application alongside
its fill booking, and all four share one checked cash primitive. `portfolio-engine` validates evidence/scope and calls
the book, never calculates a second balance.
The closed node input vocabulary and versioned journal mappings carry:

- `ExecutionFee`: bound venue/account, its own canonical fee id, execution id, currency,
  nonnegative exact fee amount, effective time and bounded evidence reference. A fill's fee
  may be a separate later input; more than one distinct fee may name the same execution.
  Verify the execution association through the execution ledger's read view, in the same scope.
  For an execution the ledger no longer holds, a **`Confirmation`** input applies the waiting
  fees: it names the execution, its order and the retained record that shows the booking, books
  no fill and resets no deduplication. Any source bound to the book for `confirmation` is
  **trusted**: neither execution nor the ledger is consulted, even for an order execution has
  let go. Bind only a source that holds that record (`ExecutionState::association` answers for
  an order the partition still holds); such a source may be bound for no other kind of that
  book. The production chain makes no confirmation itself. One with no waiting fee is refused as
  `accounting_nothing_waiting` and not remembered.
  The fee never reapplies the fill or changes its quantity, FIFO lots or gross trading profit.
  An unavailable execution commits `FeeWaitingForExecution`, an ordinary outcome described
  below. Delivery order alone is neither a broken invariant nor a reason for a kernel halt.
- `CashMovement`: bound venue/account, canonical movement id, kind (`Deposit`, `Withdrawal`,
  `Interest`, `Dividend`, `Charge`), signed exact amount, currency, effective time and bounded
  evidence reference. Deposits/dividends credit, withdrawals/charges debit; interest may have
  either sign. Zero or a sign inconsistent with the kind is refused. Evidence is a source
  transaction/report reference or an authorized recorded adjustment, never a cash difference
  used as authority. A transfer across accounts requires an evidenced movement in each book;
  it cannot mutate two account books implicitly. A movement comes from a source bound to its
  book for its kind; `accounting-file` reads them from a file, each with its evidence. It also
  reads the positions an account already holds (adoptions) and the decisions about executions the
  node does not know (classifications).
- `CashConversion`: cash of one currency turned into cash of another, as one input with two legs:
  bound venue/account, canonical movement id, the amount sold (a currency and a negative exact
  amount), the amount bought (another currency and a positive exact amount), effective time and
  evidence reference. The book holds cash in both currencies already, applies both legs or
  neither, and refuses one dated after its time. It is neither a withdrawal and a deposit nor
  profit: each currency keeps a signed total of what conversions added or took. Its accounting
  kind is `conversion`, which a source must be bound for, and it is published as a fact of its own
  with both legs. It comes from the same sources as a movement: in an `accounting-file` movements
  file, a row of the kind `conversion`. It books what an evidenced record says the account did; the
  node places no conversion as an order, takes no rate and values nothing in a base currency. A
  fee of a conversion is a `Charge` movement. A book holds a currency once it has a cash balance
  in it: from its opening cash, where an amount of zero is enough, or from an earlier fill, fee,
  movement or adoption in that currency. A conversion of any other currency is refused.

Deduplication keys are `(venue, account, Fee | Movement, own id)`, independent of execution ids
and movement category; a conversion's id is a movement id. Changing a deposit into a withdrawal
or a conversion at the same id is a conflict.
Check this table before resolving a fee's execution association, so a duplicate remains a
duplicate even after the execution ledger prunes its fill. Identical repeated fees/movements
commit a duplicate disposition and change no balance or
totals. Different contents at the same identity produce `AccountingConflict` and a halt,
without applying either a second debit or a replacement. `portfolio::Book` retains the accepted
identities and canonical contents in a bounded table, atomically with cash and category totals.
It does not evict entries to admit new ones: a full table discards the turn (`NotApplied`), and
there is [no capacity migration](#not-built-yet). This avoids applying an old redelivery twice. Snapshot/copy/restore
includes the table; fill deduplication remains solely in `ExecutionLedger`.

**Fees waiting for execution.** The book owns a fixed-capacity waiting table whose entries
reference its canonical fee identity records. Each entry retains the execution association
key, first admitted `now`, checked deadline `now + fee_execution_grace`, and waiting/overdue
status. Canonical fee contents provide the amount, currency, effective time and evidence.
Admission records the identity and waiting entry atomically, emits `FeeWaitingForExecution`,
and acknowledges the input only after commit. Book cash and applied fee totals are unchanged;
the book exposes exact outstanding waiting amounts per currency, including overdue entries.
Risk deducts these amounts from book cash before subtracting order reservations, at every
applicable cash scope. This is a conservative availability projection, not a second cash
posting. An actual cash-limit breach follows the normal risk rule; waiting alone raises no hold.

| Fee state and event | Committed transition |
|---|---|
| New fee, execution already booked with matching scope/evidence | Apply through the shared book cash primitive; record `Applied` and emit its fee fact |
| New fee, execution not yet established as booked | Record `Waiting` and its deadline; emit `FeeWaitingForExecution` and the waiting amount for risk |
| Waiting or overdue, matching execution becomes booked or a bound source confirms prior booking | Apply the fee once through the same primitive, set `Applied`, remove its waiting entry and deduction atomically; preserve its canonical identity |
| Waiting, deadline reached with no booked execution | Set `Overdue`; emit `FeeExecutionOverdue` once and request an account-scoped halt through controls; retain the fee and deduction |
| Any retained identity, identical redelivery | `DuplicateAccounting`; no second debit/deduction, new deadline or timer extension |
| Any retained identity, conflicting redelivery | `AccountingConflict`; retain original contents/state and request the existing conflict halt |

The fill-booking bridge applies all matching waiting fees in canonical fee-id order in the
same candidate turn as the fill, before accounting facts reach risk or strategy. A
`Confirmation` uses that same book operation; ledger admission without a successful booking is
insufficient for a fee to apply on its own. Applied cash/category totals change only through this
path. A failed fill or fee update rolls back the fill, fees, identities and waiting state
together. The waiting table bounds how many fees one fill or confirmation can apply; there is no
unbounded scan or deferred free cash. Nothing checks at start-up that the turn's `messages` and
`outputs` hold that many fee facts: [a turn that does not fit fails and
halts](#engine-configuration-reference).

`portfolio-engine` owns one timer per book for its earliest waiting deadline. It commits the
timer generation with the book; due entries are visited in deadline then fee-id order, bounded
by the configured capacity. Admission, application and expiry rearm it for the next waiting
deadline or cancel it if none remains; stale generations cannot expire a resolved fee.
Equality expires the grace; Node's timer-first tie ordering means
a fill at that same time may resolve the fee after the overdue finding has been committed.
Duplicates and reconnects never restart the grace. Overdue entries do not rearm the same
deadline or repeat its finding. Snapshot/copy/restore includes canonical identities, waiting
entries and amounts, deadlines/statuses and the engine's timer state; replay uses recorded
`now` and the same transitions. Expiry is an ordinary committed finding, not `NotApplied`.
Only structural failures such as checked arithmetic, exhausted capacity or broken state use
that kernel path. The waiting table, and the list of the fee ids one step publishes, are
reserved at start-up. The books' timers, messages and outputs have no slots of their own: they
come from the node's `timers`, `messages` and `outputs`.

A late fill still applies an overdue fee, but does not release its account hold. Release
requires all fees named by that hold to be resolved, a fresh complete aligned reconciliation,
and the existing authorized controls release procedure. A matching cash total alone is not
proof of an execution association. No timeout discards a fee, invents a fill or repairs cash.

Every input, duplicate/conflict disposition and resulting accounting fact is journalled in the
same turn as its state. Arithmetic, currency, identity or capacity failure leaves cash, totals
and deduplication unchanged; structural booking failures follow `NotApplied` and recovery.
An unknown fee execution instead follows the ordinary waiting transition above.
Future-effective inputs are refused as `AccountingNotEffective`; they cannot credit cash
before their effective time and must be submitted again when effective.
There is no rounding in the book and no rejection of a real fee/withdrawal merely because it
makes cash negative. Risk responds to that new fact. In each currency the extended identity is:

```text
cash - opening_cash = gross_realized_trading_profit - signed_open_cost_basis
                      + adopted_cost_basis - execution_fees + net_cash_movements
adopted_cost_basis = the sum over adoptions of each lot's signed quantity times its cost:
                     an adoption adds cost basis and no cash, so the term is fixed once
                     adopted and zero for a book that adopted nothing
net_cash_movements = deposits - withdrawals + interest + dividends - other_charges + conversions
conversions        = the sum of the signed legs of the currency: what conversions bought of it,
                     less what they sold
net_realized_income = gross_realized_trading_profit - execution_fees
                      + interest + dividends - other_charges
```

Deposits/withdrawals are capital flows, not profit. Fees are separate from gross FIFO profit,
including when their fill still has an open lot, so later delivery changes net income/cash
without rewriting fill history. In these identities deposits, withdrawals, fees, dividends and
charges are nonnegative category totals; interest, conversions and net movements are signed. Currency totals
are exact; no implicit FX conversion. `execution_fees` counts applied fees only; waiting fees
remain separately visible and reduce risk-available cash until the atomic application removes
that deduction and posts the real debit. The same amount is never deducted twice.

After a successful booking the node publishes bounded accounting facts for the affected order,
instrument and currency: execution identity, filled quantity and price, resulting position, cash,
realized profit and book revision. Values come from the book, not a duplicate calculation. These
facts update risk's projection before any dependent intent is evaluated. **A strategy is told of
no fill.** It learns of its order's status [in a later turn](#exact-turn-order-and-failure-propagation),
with no fill price or quantity in that fact, and reads the filled quantity from its own orders
and the position and cash from the books. Reconciliation emits row differences plus a summary,
never a vector of arbitrary length on the bus.
Fee/movement facts additionally carry their own id, kind, execution association when present,
evidence, cash delta, resulting cash/category totals, net income and book revision. Risk sees
every relevant cash change before the next intent; the execution's owning strategy receives
its fee fact and strategies subscribed to the permitted account receive cash-movement and
conversion facts. A conversion fact carries its id and evidence, both legs, each currency's
resulting cash and conversion total, and the book revision. Risk judges its limits again after it,
as after a movement.
No synthetic fill or invented strategy ownership is needed for an account deposit.
Waiting/overdue fee facts expose identity, evidence, amount/currency, deadline, status, waiting
totals and book revision with zero booked cash delta. Account subscribers and risk receive
them before intents; strategy attribution waits for a verified execution owner.

The venue report is authoritative evidence of external positions and cash; disagreement means
the local book is not reconciled, not that the report should be overwritten with local values.
It also does not authorize an unexplained write to the book. Keep a halt, obtain missing order,
execution, fee or cash-movement history and replay it through the single accounting path.
Cash comparison includes all applied fees, movements and conversions at the aligned cutoff. An unresolved
waiting fee effective at or before that cutoff makes accounting history incomplete: report
`ReportUnaligned` until the execution and fee are booked, without treating risk's conservative
deduction as a booked debit. During the fee grace, this condition alone cannot create a
reconciliation halt or release an existing hold; the waiting-fee deadline governs escalation.
Independent report defects and mismatches still follow their normal hold rules, with one
exclusion: a cash difference where the venue holds less than the book by no more than the sum of
the fees waiting in that currency, effective by the cutoff, is **not listed**. A late fee
can therefore resolve a cash difference through normal accounting and a new comparison,
without a migration. If current accounting cannot represent the difference, the hold stays: no
fill or cash adjustment is invented, and there is [no accounting migration](#not-built-yet). A successful
comparison never mutates balances.

A report session has a request id, exact scope, as-of cutoff, revision, bounded rows and separate
completion of positions, cash and execution window. Missing is unknown; omission means zero
**only** in a complete report. Both directions are compared, including venue-only holdings and
currencies; duplicate rows, inconsistent currency scales and foreign scopes are refused.
The report is aligned to the book and ledger revision at the cutoff, including the effective
times of fees, movements and conversions. A late input effective at or before that cutoff invalidates the
comparison, never by editing a committed turn. If the facts make alignment unprovable, the report
ends `Unaligned`; nothing asks for a new one by itself. An agreement expires at
`portfolio.report_max_age` after the cutoff and its timer requests a hold.

`portfolio` holds the comparison rules once, as a bounded, resumable cursor (`Comparison`), and
the allocating `Book::reconcile` collects the same output. The engine preallocates report rows
and a frozen view of the book, and each turn compares a bounded number of steps. The venue's
execution window is not all history: unknown executions are foreign, while absent historical ids
are not themselves differences. An unknown execution is `Foreign` unless a `Classification`
input from a source bound for `foreign_evidence` recorded it as `Excluded` or `PreAdopted`. That
cannot suppress position or cash differences or conflicting ids, and applies no fill.

**Holdings outside the book.** In the full profile, `orders_client.left_out` names contracts an
account holds but the node never trades. Each must be absent from the instrument mapping and all
data streams. For that book the query client sends these observations first in configuration
order. The portfolio checks each contract id, currency code and exact signed quantity as the
rows arrive. The session's row count tracks progress and its defect code records pending
differences across a snapshot. No observation enters a book, strategy position, reduce-only
check or risk cap. The account's cash is still compared in full.

A complete report must include one matching position per entry. A missing, repeated or changed
holding gives `left_out_mismatch`. An execution in that contract gives `left_out_traded` even
if it has an instrument or its id has a classification. It books nothing. Either finding blocks
agreement and asks for an account halt. An unknown holding outside both lists still makes
positions incomplete.

An operator can release a `position_mismatch` hold while the report still differs.
Releasing `left_out_mismatch` requires a later agreeing report for the book because the
stream has no command to acknowledge a changed quantity for a left-out holding.

The node refuses to release a `left_out_traded` hold with `release_account_not_reconciled`.
No later report can reconcile that account in the same stream. The saved hold blocks
agreement even after the execution leaves the window, without counting the old trade again.
Every book must agree before the node can release its start-up hold or a fault hold.
With a standing trade hold, restarting in the same stream leaves the whole node halted
until a new stream opens. Reconcile a trade or a lasting quantity change outside the node
and open a new stream with the corrected list.

A mid-report snapshot can carry `left_out_mismatch`, `left_out_traded`,
`left_out_mismatch_and_traded`, `duplicate_row_and_traded`, `foreign_scope_and_traded` or
`currency_and_traded` in the session's existing defect field. These preserve the pending
defect and whether the trade was already reported. A build lacking a value cannot read a
snapshot containing it. The snapshot shape and replay revision 4 are unchanged.

`node_app::Status::left_out` shows configured and reported quantities and currencies per
book and contract. Each process starts with nothing reported yet and updates a book at the
committed report end. A missing or repeated row never agrees. The line compares the holding
alone, independently of any account hold. Contract ids and amounts stay out of the finding
codes and notices.

**What a trade made by hand needs.** An execution of the account that the connector does not tie
to a place command (it gives no `instrument`: a trade made by hand, a conversion of currency,
another program's order) is a row of its own, `unattributed_execution`, whatever its client order
id, except for a left-out contract. It carries the venue's execution id and the time, and nothing else. Without it the execution
kind could not be complete, and an account that is also traded by hand or converts currency would
never reconcile. The books look the id up in the ledger first. An id the ledger holds is the
node's own execution, already booked: the report differs as `Foreign` and halts the account, and
no `Classification` excuses it. Any other id is `Foreign` and halts unless a `Classification`
names it, and then it is listed without a fault. The row books nothing: what the execution did to
the account shows in the positions and cash of the same report, which must still agree with the
books (a conversion of cash is booked by its own input: the venue's execution of it is not the
node's, so classify it as `excluded`, outside the accounting scope of the node). Execution refuses a listed order or
execution it does not know, but this row it only counts and does not look up. An execution that
lacks its id or its time is left out with the fault, and the execution kind is then not complete.

No input books a trade made by hand in one of the node's own instruments, so after one the
account differs until the position is flat again (and the cash the round trip made or cost is
booked). See [Not built yet](#not-built-yet).

**Refusals and findings** carry codes for report results and differences (`report_missing`,
`report_incomplete`, `report_unaligned`, `report_stale`, `report_duplicate_row`,
`report_foreign_scope`, `report_currency`, `position_mismatch`, `left_out_mismatch`, `left_out_traded`, `cash_mismatch`,
`foreign_execution`) and for accounting inputs (`accounting_not_effective`,
`accounting_conflict`, `accounting_evidence_missing`, `duplicate_accounting`,
`accounting_nothing_waiting`, `fee_execution_overdue`). A waiting fee is a fee fact, not a
refusal, and a cash movement with a wrong sign cannot be built. **A limit:** an error that fails
the turn of a fee, movement, conversion, confirmation, classification or fee timer, a full table included, is
reported as `invariant_violation`, not as a capacity or arithmetic code. A fill's booking does
report `capacity_reached` or `arithmetic_overflow`. An adoption is the one accounting input that
does too: one whose book is full fails its turn with `capacity_reached`, and one whose arithmetic
fails with `invariant_violation`, like the others. An adoption with an owner can also fail its
turn in risk, when risk's table of attributed positions is full or the strategy's total does not
fit: `capacity_reached` or `arithmetic_overflow`, as for a fill.

### Exact turn order and failure propagation

A turn follows the [node's rules](#bus-order-and-authority): one queue, delivered breadth-first,
each message to its subscribers in the order data, strategy, risk, controls, execution,
portfolio. The booking of a fill and the two controls barriers are direct kernel calls, not
callbacks registered by an adapter. The steps below are the order things happen in, not separate
phases that each drain first.

The path of one order through those steps:

```mermaid
flowchart TB
  intent["a strategy emits an intent"] --> risk{{"risk: check and reserve"}}
  risk -- passed --> clearance{{"controls: clearance"}}
  clearance -- cleared --> staged["execution stages the command"]
  staged --> barrier{{"controls: final barrier,<br/>before the turn commits"}}
  barrier -- permitted --> committed["the turn commits to the journal"]
  committed --> guard{{"dispatch guard,<br/>immediately before the send"}}
  guard -- eligible --> sent["the orders port sends it to the venue"]
  risk -- "fails a rule" --> refused["refused, with the rule named:<br/>nothing is reserved"]
  clearance -- "needs approval" --> waiting["waits for approval,<br/>with no command"]
  clearance -- refused --> unplaced["refused: no order is recorded,<br/>its reservation is released"]
  barrier -- refused --> never["closed as never sent:<br/>its reservation is released"]
  guard -- held --> never
```

An approval sends the waiting order through risk again, against the current state; a denial, an
expiry, a failed recheck or a new hold closes it as never sent. Risk is not asked again at the
final barrier or at the dispatch guard.

1. **Admit and reset:** record one input and `now`, reset the working bank, and check and consume
   a firing timer. For a venue execution the node calls execution's booking first, whatever is
   subscribed: the order, ledger and book change, with matching waiting fees, before anyone hears
   of the input.
2. **Deliver the input and its facts.** Data validates and updates its cache; execution applies
   venue facts; portfolio applies evidenced fees, cash movements and conversions or records waiting fees and
   processes report rows; controls processes operator commands and approval decisions. Data
   timers reevaluate calendar status, session age and expected bars; portfolio timers mark due
   waiting fees overdue; detector timers go only to their registered owner. Risk takes order and
   accounting facts into its reservations. Because of the subscriber order, **a strategy sees a
   data fact before controls' detectors do**: a hold a detector raises from this input is
   applied before any order leaves, but after the strategy has run.
3. **Broken limits.** After an accepted mark, a booked fill, a fee, a cash movement or a conversion, risk
   judges the standing limits before the next intent, or once the queue is empty, and the holds
   it asks for are applied at once.
4. **Strategies.** Before each strategy call the pending holds are applied. There is no first
   controls check of session, calendar or approval; controls only arms its detectors' timers.
   A strategy receives accepted observations, fee, movement and conversion facts and its own timers, with the
   permission of the node's and its own holds and current views. An accepted observation need not
   be current: a stream that starts with history, or is repaired, hands the strategy earlier bars
   with the freshness they have, and then a current one. A strategy that keeps a window takes
   every admitted bar into it and decides on a current one; a repaired bar and the live bar after
   it are both admitted current, so a strategy that must act once for each bar compares the bar's
   close with the one it expects. A held strategy may update its
   state, request holds and notices and cancel, but cannot obtain exposure by emitting an intent.
5. **Intent chain:** intents are processed in emission order. Risk checks and reserves; controls
   refuses, creates an approval wait, or clears the order to execution for staging, with its limit
   price and execution phase/session, and bounds the command deadline by phase entry and venue
   cut-off. Execution generates stable ids and staged commands; nothing is externally deliverable
   yet.
6. **Final controls barrier:** once the queue is empty and every pending hold is applied,
   controls is asked about each staged command other than a cancel. A refused command is dropped
   and recorded as never sent. **Risk does not check the order again** here: it is not asked,
   its reservations are not rechecked and the proofs are not replaced; only a broken limit
   (step 3) restricts through a hold. If anything was delivered meanwhile, every staged command is
   judged again. The turn's message budget bounds this; a turn that exceeds it fails and releases
   nothing. This step does not call a strategy.
7. **Commit, install, release:** build the complete turn with facts, evidence and only the
   permitted commands. Append and resolve the commit as [Node](#node) specifies, swap banks,
   acknowledge the input, then allow delivery. [The dispatch guard](#execution-lifecycle-and-dispatch)
   is asked immediately before each send.

**Order facts reach a strategy in a later turn.** Every change of an order, venue-driven ones
included, is queued as its client order id and status.
The notification queue belongs to the strategy partition and is written only through
`strategy-engine`'s disposition-recording interface, without invoking user code. Each strategy
has at most one armed notification timer, scheduled for the earliest representable time after
`now`, using the existing kernel timer ordering and burst bound. Each firing delivers one
pending fact in order and rearms if needed. The queue's slots are reserved at start-up; the
timer is not, and is armed in the node's shared timer table. A full queue or timer table, or
deadline overflow, follows the normal fault path. The queue and timer
generation commit together and replay normally, so a failed turn cannot lose a notification.
This is the only deferred callback path: accepted data, fees, movements and conversions reach the strategy
in their own turn.

| Failure owner | Ordinary committed outcome | When to hold or roll back |
|---|---|---|
| Data | Refusal/duplicate or flagged acceptance; continuity mode is separate from eligibility | Known gaps, conflicts, time defects and stale or uncovered quotes request a hold; a merely unusable reference and closure alone do not; storage exhaustion uses `NotApplied` |
| Strategy | Invalid intent/timer disposition; no proof | Callback fault or exhausted output/state budget rolls back and raises kernel halt |
| Risk | Rule-named refusal with no new reservation | Existing breach requests reduce-only; defective or missing mark halts its instrument, and the breach evaluation makes aggregates reduce-only; closure alone raises no hold/finding; state, arithmetic and capacity failures roll the turn back as `risk_state`, `arithmetic_overflow` or `capacity_reached`, which halts |
| Controls | Wait/refusal/finding/release refusal with evidence | Holds are applied before final clearance; inability to record safety state uses reserved kernel halt |
| Execution | Definitive command rejection or idempotent duplicate | Unknown/contradictory outcome holds with reservations retained; failed fill uses `NotApplied` |
| Portfolio | Idempotent accounting disposition, waiting fee, overdue finding or reconciliation result without balance repair | Waiting alone does not hold; overdue fee holds its account until reconciliation/release; independent report defects and conflicting accounting ids hold; structural booking/storage faults roll back |
| Runtime | Durable delivery disposition becomes a new input | Unknown commit stops admission/sending; unavailable journal cannot claim a committed hold |

### Engine configuration reference

Each engine's settings, with their types, defaults, bounds and meanings, are in its
configuration schema: [`data-engine`](../rust/crates/data-engine/config-schema.json),
[`strategy-engine`](../rust/crates/strategy-engine/config-schema.json),
[`risk-engine`](../rust/crates/risk-engine/config-schema.json),
[`controls-engine`](../rust/crates/controls-engine/config-schema.json),
[`execution-engine`](../rust/crates/execution-engine/config-schema.json),
[`portfolio-engine`](../rust/crates/portfolio-engine/config-schema.json). All are in the
immutable node manifest. Startup rejects unknown keys, duplicate ids, invalid scopes, missing
coverage, nonpositive capacities/durations and contradictory settings. Amounts use exact base
types, durations integer nanoseconds, tags fixed-size validated ids. An empty list does not
bypass a mandatory control. No trading limits are guessed.

The configuration also supplies the existing Node capacities, calendar coverage and scheduler
settings; this section does not introduce alternatives to them. The node does
**not** check at start-up that `messages`, `outputs` and the timer capacity are large enough for
the engines' worst case: a turn that does not fit fails and halts. Size them as the crate READMEs
say. Policy sets may deny all activity with zero limits, but cannot remove required checks.
Reference fields and allowed order kinds are closed enums, not expressions evaluated at runtime.
Phase calendars extend the same immutable calendar manifest, not an engine-owned alternative
calendar. Accounting source permissions cannot waive evidence or idempotence.

**Not configurable:** check-and-reserve atomicity; inclusion of pending/unknown working orders;
checked arithmetic; exclusive partition writes; proof construction; both controls barriers;
source binding; refusal of unknown freshness/completeness; startup and kernel fault holds;
record-before-send; id-preserving recovery; single ledger/book fill path and exact fee/movement
accounting with own-id deduplication, conservative waiting-fee deductions and account-scoped
expiry/reconciliation; unknown-mark reduction proofs; and cancellation's
separate safety path. Deployments choose values, additional detectors, owners and approvers;
they cannot disable these rules. Behavior hooks supply strategies, read-only finding detectors
or evidenced classifications, never direct cache mutation or an alternative route to the orders port.

### Open engine questions

These extensions remain open; the choices above define behavior until a later design settles
them. None is permission for an implementation to guess an accounting or safety policy.

- How should settlement timing, corporate actions and contract multipliers enter the book and
  valuation? Fees and evidenced cash movements are included above; other unsupported differences
  halt, with no synthetic adjustments. Safe archival of fee/movement identities also needs a
  later replay/deduplication contract; initially retain them and halt on capacity exhaustion.
  Fee-before-fill ordering is settled by the bounded waiting/grace path above, not a kernel
  fault or an open question; overdue fees stay retained until their association is resolved.
- Which margin models, FX sources and offsets can safely support cross-currency or derivative
  risk? Initially no borrowing, cross-currency netting or offsets.
- What bounded price guarantee makes market/stop/pegged orders and non-atomic cancel/replace
  reservable? Only continuous and closing-auction limit orders exist, and no modification: change an order by
  cancelling it and placing a new one.
- How should corrected historical bars/trades and genuine source sequence resets be represented
  without rewriting accepted history? Initially refuse corrections and require explicit recovery.
  Unsequenced sources already work through declared ingress continuity; this is not an open
  question or a claim that upstream loss is detectable.
- Which venue report cutoffs and query guarantees can establish completeness during concurrent
  trading? Initially unprovable alignment/absence stays unknown and held.
- How should dynamic strategy/detector/configuration changes and richer approval delegation
  work? Initially registrations and roles are fixed, and there is no
  [state migration](#not-built-yet). Calendar-based freshness and static finding-only detectors are settled above;
  further detector algorithms need their own bounded input/evidence contracts.

### Where data, strategy, risk and controls live

| Part | Crate | What it does | Held by |
|---|---|---|---|
| Admission | `data-engine`; input mapping in `node` | Checks and keeps observations, declared continuity, reference prices | `rust/crates/data-engine/tests/admission.rs`, `rust/crates/node/tests/data.rs` |
| Quality over time | `data-engine`, `node` | Quote and trade age, closed sessions, expected bars, recovery | `rust/crates/data-engine/tests/quality.rs`, `rust/crates/node-runtime/tests/freshness.rs` |
| Strategy interface | `strategy-engine`; emitter wired by `node` | Restricted callbacks, bounded state, own timers, deferred order facts | `rust/crates/strategy-engine/tests/strategy.rs`, `rust/crates/node/tests/strategy.rs` |
| Reservations | `risk-engine` | Scoped reservations and rolling windows | `rust/crates/risk-engine/tests/storage.rs` |
| Checks and proof | `risk-engine` | Ordered checks, `PassedOrder`, reduction proof, breaches | `rust/crates/risk-engine/tests/checks.rs` |
| Register and holds | `controls-engine` | Register validation, holds, release prerequisites, evidence | `rust/crates/controls-engine/tests/register.rs`, `holds.rs` and `barriers.rs` |
| Approvals | `controls-engine`; the chain in `node` | Three policies, expiry, recheck against current state | `rust/crates/controls-engine/tests/approvals.rs`, `rust/crates/node/tests/approvals.rs` |
| Detectors | `controls-engine`, `node` | Read-only detectors, their state and timers, findings | `rust/crates/controls-engine/tests/detectors.rs`, `rust/crates/node/tests/controls.rs` |
| Price comparison | `controls-engine` | Divergence and missing source between two bar streams | `rust/crates/controls-engine/tests/comparison.rs` |
| Calendar | `timers` | Sessions, expected bars, execution phases and cut-offs | `rust/crates/timers/tests/calendar.rs` |
| Composition | `node` | The production chain, its start-up checks and what is journalled of a refusal | `rust/crates/node/tests/production.rs`, `rust/crates/node-runtime/tests/production.rs` |

### Engine implementation slices

Where execution, accounting and the turn live, in addition to
[the table above](#where-data-strategy-risk-and-controls-live). Test paths are relative to
`rust/crates`.

| Part | Crate | What it does | Held by |
|---|---|---|---|
| Order states | `orders` | Lifecycle, waiting and never-sent states, ledger | `orders/tests/lifecycle.rs`, `orders/tests/ledger.rs` |
| Staging and fills | `execution-engine`; booking bridge in `node` | Commands, cancels, the one fill path | `execution-engine/tests/execution.rs`, `node/tests/fills.rs` |
| Recovery and reports | `execution-engine`, `node` | Delivery results, queries, "not found", order reports | `execution-engine/tests/execution/recovery.rs`, `node/tests/execution.rs` |
| Kill sweep | `execution-engine` | Bounded cancels after a kill | `execution-engine/tests/execution/sweep.rs` |
| Reclaiming | `execution-engine` | Closed orders leaving a full partition | `execution-engine/tests/execution/reclaim.rs` |
| Books | `portfolio-engine` | One book per account, booking and snapshots | `portfolio-engine/tests/books.rs` |
| Fees, movements and conversions | `portfolio`, `portfolio-engine`, `node` | Evidenced inputs, waiting and overdue fees | `portfolio/tests/fees.rs`, `portfolio/tests/movements.rs`, `node/tests/accounting.rs`, `node/tests/overdue.rs` |
| Book comparison | `portfolio` | The bounded, resumable comparison | `portfolio/tests/comparison.rs` |
| Book reports | `portfolio-engine`, `node` | Staging, alignment, differences, expiry | `portfolio-engine/tests/reports.rs`, `node/tests/reports.rs` |
| Turn order and barriers | `node` | Delivery order, holds, the final barrier | `node/tests/turn.rs`, `node/tests/rollback.rs` |
| Guarded delivery | `node`, `node-runtime` | The dispatch guard and the send | `node/tests/production.rs`, `node-runtime/tests/dispatch.rs` |
| Replay and restart | `node-runtime` | The production chain from a snapshot and from genesis | `node-runtime/tests/acceptance.rs`, `node-runtime/tests/production.rs` |

## Proof

The proof is the node and engines running end to end with no real venue. It adds nothing to the
node's rules. It reuses the [environments](#environments-and-profiles) statement that replay,
paper and live differ only in adapters and configuration, so a backtest is the ordinary node fed
by a different data adapter and a different orders adapter, never a second engine.

It has three parts, built against the [interfaces](#interfaces-the-proof-needs) named below:

1. a **simulated venue**, an adapter for the orders port, plus the **contract suite** every
   venue adapter must pass;
2. a **backtest runner**: a driver that feeds recorded history through the node and the
   simulated venue and reports the result;
3. two **example strategies**, plain and public.

### Crates and boundaries

| Crate | Owns | Depends on |
|---|---|---|
| `venue-contract` | The contract suite: a harness trait and a set of check functions generic over it. No venue logic. | `orders`, `contracts`, `ids`, `money`, `clock` |
| `sim-venue` | The simulated venue: matching rules, fees, scripted faults. A synchronous state machine plus a thin adapter for `OrdersPort`. No I/O, no async runtime. | `clock`, `contracts`, `ids`, `instruments`, `journal`, `market-data`, `money`, `node`, `node-runtime`, `orders`, `portfolio` |
| `backtest` | Reading recorded history, the deterministic driver, the report. | `node`, `node-runtime`, `journal`, `sim-venue`, `accounting-file`, the engines it composes and their value crates ([sketch](#crates-and-migration)) |
| `example-strategies` | The two strategies of [below](#the-example-strategies), with a small tool that backtests them. | `strategy-engine`, `data-engine`, `contracts`, `market-data`, `orders`, `money`, `ids`, `clock`; with the default feature `tool` also `backtest`, `journal`, `node`, `node-runtime`, `sim-venue` |

**Why separate crates.** `sim-venue` must be usable by a test of the node (no files, no driver),
and a real adapter's tests must be able to depend on `venue-contract` without pulling in the
simulator. `backtest` is the only place that decides how recorded data is read and how time is
sequenced, so changing a file format touches one crate. Without its `tool` feature
`example-strategies` needs no node, which keeps it a proof that a user's strategy needs nothing
more than the strategy interface and the values it reads. None of the four is a dependency of
`node` or of an engine; the dependency-policy file classifies `venue-contract` as pure and the
other three as adapters.

### The simulated venue

**Port it implements.** `SimOrders` wraps a `SimVenue` and implements
`node_runtime::OrdersPort<orders::Command>` (`send`, `poll_result`) and
`node_runtime::VenueQueries`. What the venue reports it queues, each for the time it becomes
visible: order events, executions and the session's state as `node::VenueFact` values, fees as
`node::AccountingInput::Fee`, and the answers to questions. The outcome of a command comes back
from `poll_result`; the simulator emits no `CommandDelivery` fact. It adds no message type and
has no access to engine state. The simulator learns the market only from the recorded quotes and
bars the driver hands it, the same events the node reads, never from the node's cache.

**Why a pure core.** `SimVenue` is a synchronous state machine: `on_command(now, command)`,
`on_quote`, `on_bar`, `on_query` and `poll(now)` return what the venue reports, each report with
the simulated time at which it becomes visible. The orders port only queues them. A pure core is
testable without the runner, deterministic by construction, and can sit behind the contract
suite's harness like any other venue.

**How it fills.** It accepts limit orders only. The rules are few and written so that a result
can be checked by hand:

- *Ticks (quotes).* A buy limit order that is marketable (limit at or above the ask) fills
  at the **ask**, a sell at the **bid**, for at most the quoted size on that side, which the
  orders filling against it share, oldest first. The remainder rests. A resting order is checked
  against every later quote and fills at that quote's price when it has become marketable, never
  at its own limit, so a favourable gap is not lost and a limit is never exceeded. A new or
  modified order also fills against the last quote the venue holds, however old it is. A side
  with no quote cannot fill. No price improvement inside the spread, no queue position and no
  market impact: they cannot be known from a quote stream, and pretending to would only look
  precise. Trades are not used to fill.
- *Bars.* An order is eligible for bars that opened at or after it was placed, so it never
  trades on information from before it existed. A buy limit fills when the bar's low reaches the
  limit: at the open if the open is at or below the limit, otherwise at the limit. A sell is
  symmetric on the high. Together the orders filled this way take at most a configured fraction
  of the bar's volume (`participation`), oldest first, so large orders fill across bars. When
  both an order's limit and a bar's range allow it, the open is used; the simulator makes no
  claim about the order of prices inside a bar.
- *Phases.* A closing-auction order (the `ExecutionPhase` of
  [Strategy](#strategy-restricted-deterministic-callbacks)) is not filled by quotes or ordinary
  bars. It fills only on the bar the caller names as its session's closing bar, at the close,
  when the close satisfies its limit (a buy at or below it, a sell at or above it), and then
  **in full, whatever the bar's volume**, zero included: `participation` does not apply.
  Otherwise it waits and is cancelled at its deadline, as every working order is.
- *Sessions.* The simulator has no calendar. `set_session` names the session it takes new
  orders for, and a place for another is refused; with none named every session is accepted.
  **The backtest names none**, so a backtest does not hold orders to their session. A
  closing-auction order is matched to a closing bar by session alone: its occurrence is ignored.
- *Grids.* A place off the instrument's tick or lot grid, or below its minimum notional, is
  refused, using the same `instruments` rules as risk. It cannot hide a bug in the node's own
  rounding.

**Several instruments.** One venue trades several instruments of its one account; it is not a
composite of one venue for each, because order ids, execution and fee numbering, script counters,
the link and the reports belong to the venue and would collide. Each instrument has its own grids,
participation, last quote and bar budget, and a quote or bar reaches only the orders for its
instrument. An order names its instrument. Fees follow one schedule, in each instrument's
settlement currency. A venue of one instrument behaves, and writes a journal, as it always did.

**Other refusals and failure.** A market order, a place for another account and a place for a
session other than the one named are `NotPermitted`; an instrument the venue does not trade is `UnknownInstrument`; a
repeated client order id is `Other`. A command at or after its deadline is `TooLate`. If the
simulator's own arithmetic fails (`SimError`), `SimOrders` stops: that command and every later
one is answered as not sent with `invariant_violation`, no question is answered, and a backtest
ends with the error.

**Fees.** One `FeeSchedule` for the venue: an amount per unit, a
fraction of notional in exact decimal, and a minimum per order. Its `timing` is `WithFill`,
`After(d)` or `Before(d)` the execution's report. A fee is its own evidenced record with its own
id, associated with the execution, as the accounting input of
[Portfolio](#portfolio-accounting-and-venue-truth) expects, not folded into the fill's price.
**Why:** the portfolio engine keeps fees separate and has a bounded path for a fee that arrives
before or after its fill; the simulator must be able to exercise that path.

**What it produces on purpose.** Faults come from an explicit **script**, a list of
`(match, action)` pairs such as "the third place command" or "the first command for this client
order id", evaluated in command order. There is no random fault injection: a script is
reviewable, and a failing contract test names its trigger. A script is given in code
(`SimVenue::script`, `SimOrders::script`, `Backtest::script`); the run settings of a backtest
have none. The actions are:

| Action | What the venue does |
|---|---|
| `Reject(code)` | Refuses the command at delivery with that `RejectCode`; nothing is taken. It never rejects an order later |
| `Unknown { applied }` | Answers `Unknown`; the command took effect or not, which a query tells |
| `Late(d)` | Answers `Unknown`; the command reaches the venue `d` later and is judged then. Until then a query answers "not found" |
| `Delay(d)` | Makes the reports the command causes visible `d` later, so later facts overtake them. The command's outcome is not delayed |
| `PartialFills(sizes)` | Cuts the order's fills into these sizes |
| `Duplicate(d)` | Repeats an execution identically, `d` later |
| `Conflict(d)` | Repeats an execution id `d` later with different contents |
| `FeeBeforeFill(d)` | Makes the execution visible `d` after its fee |
| `Disconnect(d)` | Loses the session and recovers it `d` later, with the reports in between lost to the node and left to a query's answer; the loss halts the node until its hold is released |
| `CancelRace` | The order fills in full as a cancel is on its way, and the cancel is `TooLate` |

**Queries.** Unknown outcomes need a read-only question to the venue. The node records it
([Execution](#execution-lifecycle-and-dispatch)), and the
[query port](#interfaces-the-proof-needs) carries it. The simulator answers from everything it
holds, lost and not yet visible facts included: a command it received with the order's facts, one
it has not with `CommandNotFound` and the time of the question, and an order report with a row
for each open order and for each execution since the cutoff, then the row count.

**Contract suite.** `venue-contract` defines `trait VenueHarness`: `start` a venue with a given
instrument and market, `send` a command, `advance` simulated time, `drain` facts, `ask` a query,
declare its `behaviour` and, for fault tests, `inject` a fault (a simulator implements it; a real
adapter's harness keeps the default, "unsupported", and the check is skipped, with the skip named
in the output). The suite has three entry points, and `run_all` alone runs no fault or recovery
check:

- `run_all`: a place is acknowledged once and a duplicate send of its command id is not a second
  order; ids come back unchanged; fills never exceed the order's quantity and sum to it for an
  order that ends filled; limit prices are never exceeded; a cancel of a working order is
  acknowledged; a refusal is definitive and leaves nothing working; a place for another venue,
  account or instrument is refused.
- `run_faults`: one check per fault, among them that a lost reply is `Unknown`, never a refusal,
  and that a cancel racing a fill ends in exactly one of the two states.
- `run_recovery`: a query about an unknown command agrees with the facts, a command still on its
  way is only "not found", a report lists exactly the open orders and the executions with a
  correct row count, also after a dropped link, and questions beyond the port's bound are
  answered.

**Why a suite and a declared-behaviour record.** Venues differ legitimately. Each implementation
publishes a `Behaviour` value naming what it guarantees: how a repeated send of a command id is
answered, and whether "not found" proves a command can never take effect. The suite tests the
claimed guarantees and the node's recovery rules rely only on them. This is the "per-venue
guarantees" question the [kernel questions](#open-kernel-questions) leave open, answered with a
test rather than a promise.

### The backtest runner

```mermaid
flowchart TB
  recording["recorded data:<br/>quotes, trades, bars"] --> driver["driver: simulated clock,<br/>one merge rule"]
  driver -- "market data and<br/>the venue's reports" --> node["the same node and engines,<br/>with your strategies"]
  node -- "commands and questions" --> venue["simulated venue"]
  driver -- "the recorded quotes and bars" --> venue
  venue -- "fills, order events,<br/>fees, answers" --> driver
  files["accounting files:<br/>movements, adoptions"] -- "read by accounting-file" --> driver
  node --> journal[("journal")]
  journal --> report["report files"]
  journal --> check["self-check: replay from genesis<br/>and from a snapshot"]
```

**Inputs.**

1. **Recorded data:** `read_recording` reads a directory with a header (`recording.json`) naming
   the instruments, the sources and a declared continuity mode per source (sequenced or not), as
   [Data](#data-one-admission-path) requires, and up to one CSV file each for quotes, trades and
   bars with fixed, documented columns, read with the maintained `csv` crate. An optional
   `sources[].bar_price_step` must match the node manifest for each bar from that source.
   The manifest governs admission and replay. Bars with their own step never reach the
   simulated venue for matching. A recording may also hold
   `movements.csv` and `adoptions.csv`, in the formats of `accounting-file` and read by its
   readers, not by a second parser, against the node's book when the run starts, so a file
   changed after `read_recording` changes the run. Everything the
   reader cannot place unambiguously (a missing column, an unparseable price, a time going
   backwards within a stream) is a refusal before the run starts, with the row number.
2. **Configuration:** the node's setup as a live node would have it (`NodeSetup`: engine
   settings, instrument definitions and calendar) and the run's own settings (`RunSettings`:
   start, the instruments the venue trades, participation, fees, latency, operator and source
   tags). Neither has a default value, and only the run's `accounting` may be left out. The venue's account and the opening cash are those of the node's
   one book. The fault script is not among them: it is an argument of the run.
3. **Strategies:** supplied by the caller's composition root, as for a live node
   (`strategy-engine`'s registration). The runner never names or loads one.

**Determinism.** The same recording, setup, settings, script, strategies and build produce the
same journal, byte for byte. There is nothing else in the run: time comes from `SimulatedClock`,
the order of inputs from one merge rule, the venue is a pure state machine, and the node forbids
wall time, ambient randomness and floating point in a turn. The merge rule: the driver advances
simulated time to the earliest of the next recorded event, the next due timer, the next thing
the venue does and the next cash movement or conversion of the recording; at one time, timers go first (as
[Timers](#timers-calendars-and-replay) fixes), then the venue's reports, then cash movements,
then recorded events in the recording's order. That order is by event
time; **events of equal time go by file (quotes, then trades, then bars) and then by row. The
source tag plays no part.** A cash movement or a conversion goes before the data of its instant, so that an order
sent in answer to that data is judged against the cash the account has. The run is not parallel.
Every sampled time is the turn's `now`.

**Latency.** `latency` delays what comes back from the venue: its facts, fees and answers. It
**does not delay order entry**: the venue takes a command at the simulated time it was committed
and answers its outcome at once, so a marketable order fills against the stored quote at any
latency.

**What the driver does as operator, and the run's limits.**

- It starts the node and reports the venue session connected. After the first event with which
  every instrument's reference is usable (or closed), it delivers the recording's adoptions,
  sends `Reconcile` for the account, completes the report from the book (its cash and positions,
  which the venue does not hold) and releases the start-up hold, as the configured `operator`.
  The adoptions go at that moment because the book takes them only while the hold is unreleased,
  and a position adopted before its instrument has a reference would be a risk breach for want of
  a value. A movement booked while the report is awaited is after its cutoff, so the release is
  refused and tried again at the next input.
- The accounting files are accounting inputs of a source bound to the book, delivered under the
  run's `accounting.source`: each cash movement when simulated time reaches its effective time.
  A recording's movements lie between `start` and its last event: one outside refuses the run
  before its first turn. A run also fails, rather than give results without them, when the book
  does not take a movement or an adoption, and when adoptions are undelivered at its end. The
  summary counts an
  adopted instrument as booked, so a figure that spans an adopted and a traded instrument names
  its positions.
- One book and one account; the instruments traded at the venue are those the run's settings name.
- A strategy that asks for an approval is never answered. With the audit log enabled the
  start-up hold stays, as a run has neither an approver nor a monitor.
- `portfolio.report_max_age` must be longer than the recording, or the report agreement expires.
- Every event must be later than `start`.
- After the last event the run goes on until the venue has nothing left to report and no order
  of it is working.
- `run` succeeds even when a turn was not applied, which leaves the node in its fault halt:
  check `Finished::not_applied`.

**How it reuses the node's replay.** A backtest is a **live-mode run against a simulated clock
that writes a real journal** (the caller's store) through the ordinary `Runner`. It does not call
a second step function and does not re-implement any engine rule. The existing `Replay` driver is
the self-check: `Finished::verify`, a library call, replays the journal the run just wrote, from
genesis and from a snapshot, and requires identical outputs and state. The backtest differs from
replay in what it feeds: replay feeds recorded *inputs* including recorded venue facts and
verifies outputs; a backtest feeds recorded *market data* and lets the simulated venue generate
the venue facts.

**Output.** The journal is the source of truth: it holds every input, order, fill and decision.
`backtest::report` reads only that, replaying nothing, and `Report::write` writes into a
directory the caller names:

- `orders.csv`: one row per order with its ids, terms, filled quantity, first and last status,
  refusal code if any and the turn that made each change;
- `fills.csv`: one row per execution, with its fee;
- `book.csv`: the position, cash and equity (valued at a reference price from the data engine's
  eligibility rules, with the valuation basis named) after each turn that changed the book;
- `summary.json`: with a schema version: counts of orders by final status and refusals by
  code, filled quantity and notional, total fees, realised and unrealised profit, ending equity,
  maximum drawdown and turnover, all in exact money values, as decimal strings.

`backtest` is a library. The command-line tool is `example-backtest` of `example-strategies`
(`run`, with `--verify` for the self-check, and `report`), which runs only the two example
strategies. The [`backtest` README](../rust/crates/backtest/README.md) states the file formats
and settings.

The summary has no ratio that needs floating point (no Sharpe figure).
**Why:** an inexact figure in an otherwise exact system invites comparisons of
last-digit noise; a user who wants one can compute it from `book.csv`.

### The example strategies

Both are plain textbook strategies, use only integers and the node's fixed-size types, keep a
bounded rolling window in their own state, trade one instrument and are long or flat (never
short), so they show the interfaces and not an edge. Neither is tuned and nothing in them comes
from any user's strategy; parameters are round made-up numbers in an `examples/` configuration.
Their tests check that a copied and restored full window behaves the same without allocating
(`rust/crates/example-strategies/tests/strategy.rs`); there is no
[reusable contract suite for strategies](#not-built-yet). One registration trades one session
occurrence, because a strategy is not told the calendar.

**Candidates.** The maintainer agreed on 9 December 2026 to two simple public examples, A1 and
B1; A2 and B2 stay here as alternatives that are [not built](#not-built-yet) (see
[decisions](#maintainer-decisions)):

| | Strategy | Why |
|---|---|---|
| Bars | **A1: moving-average crossover.** Buy when the mean of the last `fast` closes rises above the mean of the last `slow`, exit when it falls below. Compared by cross-multiplying sums, so no division. *(recommended)* | The most familiar textbook rule; uses closed bars, one timer-free callback and a bounded window, and its trades are easy to check by hand. |
| Bars | A2: channel breakout. Buy a close above the highest high of the last `n` bars, exit below the lowest low of the last `m`. | Equally standard; shows a different state shape (two extremes) and trades less often. |
| Ticks at the quote | **B1: mean reversion on the quote midpoint.** Keep the mean of the last `n` midpoints; buy when the ask is more than `k` ticks below it, exit when the bid is at or above it. *(recommended)* | Shows quote-driven decisions and a marketable limit at the quoted price, exercising partial fills against quoted size and the use of the bid and ask separately. |
| Ticks at the quote | B2: top-of-book imbalance. Buy when bid size exceeds ask size by a ratio for `n` consecutive quotes; exit when it reverses. | A standard microstructure signal; its use of quote sizes exercises partial fills harder, but its meaning is easier to over-read. |

Both place **limit** orders with a configured deadline: the bar strategy at the close of the bar
it answers, the quote strategy at the quote it acts on.

### Interfaces the proof needs

The Node and Engines sections carry nearly everything. Four things serve the proof, each the
smallest that closes a gap; none is a new bus or state bank.

1. **A read-only query port** in `node-runtime` (`VenueQueries`: `ask(Query)`, `poll_answer` and
   `waiting`), with `Query` closed to *a command by its ids* and *an order report since a
   cutoff*. Answers are ordinary venue facts (`Order`, `Execution`, `CommandNotFound`,
   `ReconciliationRow` and `ReconciliationEnd`), each with its question and observation cutoff
   [Execution](#execution-lifecycle-and-dispatch) requires. At most a bounded number are
   outstanding and the others wait. The engine side asks and takes the answer as facts; the
   runner does not call the port.
2. **A fact source with a timed queue**, `TimedFacts`, in `sim-venue`, and the driver's
   implementation of `Arrivals` in `backtest`, both ordinary adapters of existing traits:
   `Arrivals::poll_input` returns `Pending` until the driver has an input at the simulated time.
3. **A `Behaviour` record** in `venue-contract`, the declared guarantees of a venue: duplicate
   send handling and whether "not found" proves absence. The execution engine's retry decision
   reads them only from the `execution.venues` setting, copied into the manifest; no engine
   reads a live adapter, so replay does not depend on one.
4. **A fee input**, `node::AccountingInput::Fee`, which the simulator's fees use; there is no
   second one.

### Proof slices

Where each part of the proof lives. Test paths are relative to `rust/crates`.

| Part | Crate | What it does | Held by |
|---|---|---|---|
| Contract suite | `venue-contract` | Harness, `Behaviour`, contract, fault and recovery checks | `venue-contract/tests/fake_venue.rs`, `sim-venue/src/orders_port/tests.rs` |
| Matching | `sim-venue` | Quote and bar fills, phases, deadlines | `sim-venue/tests/fills.rs` |
| Orders and query ports | `sim-venue` | `SimOrders`, timed fact queues, answers | `sim-venue/src/orders_port/tests.rs`, `sim-venue/tests/orders_port_send.rs` |
| Fees | `sim-venue` | Fee schedule and fee timing | `sim-venue/tests/fees.rs` |
| Scripted faults | `sim-venue` | The script and its actions | `sim-venue/tests/faults.rs` |
| Query port | `node-runtime` | `VenueQueries` and the bound on outstanding questions | `sim-venue/src/orders_port/tests.rs`, `connector-client/tests/query_client.rs` |
| Declared behaviour | `execution-engine` | The `execution.venues` setting the retry decision reads | `execution-engine/tests/execution/recovery.rs` |
| Data reader | `backtest` | The recording format and its refusals | `backtest/tests/read.rs` |
| Driver | `backtest` | Merge rule, simulated clock, operator steps, journal | `backtest/tests/run.rs` |
| Accounting files | `backtest`, `accounting-file` | Movements, conversions and adoptions of a recording, and the refusals that fail a run | `backtest/tests/accounting.rs`, `accounting-file/tests/source.rs`, `accounting-file/tests/adoptions.rs` |
| Self-check and faults | `backtest` | Replay from genesis and a snapshot, restarts under scripted faults | `backtest/tests/run.rs`, `backtest/src/run/tests/faults.rs` |
| Report | `backtest` | The four report files from a journal | `backtest/tests/run.rs` |
| Examples | `example-strategies` | The two strategies and `example-backtest` | `example-strategies/tests/strategy.rs`, `example-strategies/tests/run.rs` |
| Quick start | `example-strategies` | The README's backtest commands | `example-strategies/tests/quick_start.rs` |

### Maintainer decisions

These are the maintainer's, not an implementer's; each has a stated default so work can start.

1. Which two example strategies: A1 and B1 of the table above, as agreed on 9 December 2026
   (A2 and B2 are alternatives that are not built).
2. The recorded-data format: CSV first (default), or a columnar format such as Parquet later.
3. The bar fill rule: next-bar open-or-limit with a participation cap (default), or a
   close-of-signal-bar fill, which is simpler but trades on information the order did not have.
4. Whether fault injection stays a script (default) or gains seeded random faults, which needs
   a versioned deterministic generator inside the simulator.
5. `venue-contract` is a public crate of this repository with a documented interface, so
   adapters can run its suite. Publishing any crate to a registry is not decided by this design.
6. Whether summary figures include a ratio such as a Sharpe figure, which needs a defined
   exact or fixed-point method (default: none).
7. Whether `backtest` ships as a library with a small command-line tool (default) or a library
   only. The tool is `example-backtest`, in `example-strategies`, so that `backtest` names no
   strategy.
8. The simulator's default settings (participation, latency, fee schedule): made-up round
   numbers in the examples, with no default in the library: the settings are required.
9. Whether the simulator fills closing-auction orders on bars (default: at the closing bar's
   close only when that close satisfies the limit, in full whatever its volume, otherwise
   cancelled at the deadline) or refuses them until a better rule exists.

### Open questions

- What latency model is honest enough? There is a fixed, configured delay on what the venue
  reports and [none on order entry](#the-backtest-runner); a distribution would need a
  deterministic generator (decision 4).
- How should multi-instrument backtests order simultaneous events? The rule for equal times
  (file kind, then row) is arbitrary but fixed; the manifest does not record it. Whether a user
  can supply a different rule is not decided.
- Should the simulator model margin, short selling and borrowing? Initially no: the engines
  do not yet support them (see [open engine questions](#open-engine-questions)).
- Which real-venue behaviours (declared in `Behaviour`) are common enough to name before the
  first real adapter exists? Only those the first adapter needs are added.

## Adapters

The adapters are the code that connects the node's ports
(see [Ports and adapters](#ports-and-adapters)) to real services. [`node-app`](../rust/crates/node-app/README.md)
connects a data-only node to a connector and PostgreSQL, and the full profile in shadow also to
its publishers' broker, its signed endpoints and the connector's read path. To send orders, the
caller still wires the [trading adapters](#the-adapters-and-their-ports).

Two rules shape everything below.

1. **An adapter implements a port that already exists, or one the
   [Proof](#interfaces-the-proof-needs) names.** No adapter adds a message type or a bus. An adapter
   that needs one is a design error to be raised, not worked around.
2. **An adapter holds no decision.** Whether an order may go out, whether a fill is real, whether
   a hold may be released are decided by the engines from journalled facts. An adapter
   translates, authenticates, bounds and reports failure; it never retries a mutating call
   on its own authority and never turns an unknown outcome into a known one.

### The adapters and their ports

| Adapter | Port it implements | Direction | Crate |
|---|---|---|---|
| Broker data client | `Arrivals` source of daily bar observations | in | `connector-client` |
| Broker orders client | `OrdersPort` and the `VenueQueries` port of the proof | out, with an answer | `connector-client` |
| Connector link: facts back | `Inbound` of the node bridge (inbox admission), over a message broker | in | `facts-nats` |
| Connector link: liveness | the `session` crate's session, mapped to `SessionStatus` | in | `connector-client` |
| Postgres store | the journal ports; read-side projections | out and in | `journal-postgres`, `projections-postgres` |
| Notifier | a destination of the journal's delivery projection | out | `notify-http` |
| Approval | publishes signed approval decisions to the facts broker | in | `approval-http` |
| Operator | publishes signed operator commands to the facts broker | in | `operator-http` |
| Audit log | a projection of the journal; no port of its own | out | `projections-postgres` |
| Closing-price source | `Arrivals` source of daily bar observations under its own source tag | in | `closes-file` |
| Cash-movement source | `Arrivals` source of cash movements and conversions for one book under its own source tag | in | `accounting-file` |
| Adoption source | `Arrivals` source of the positions an account already holds, read once at start, under its own source tag | in | `accounting-file` |
| Classification source | `Arrivals` source of decisions about foreign executions for one book under its own source tag | in | `accounting-file` |

Shared wire types of the connector's three HTTP interfaces (data, execution and orders) live in
`connector-wire`, which has no I/O, so a connector and its clients cannot drift apart.
`connector-client` depends on it, on `node`, `node-runtime` and the other crates its manifest
lists. None of the adapter crates is a dependency of `node` or an engine, and the
dependency-policy file classifies them as adapters.

**Data only.** `node-app` merges daily bars, history, optional file closes, session status
and audit health into one stream of arrivals. It runs both projectors, verifies the full
audit chain, delivers notices and supervises shutdown. Dispatch uses `ShadowOrders`.
The [PostgreSQL example](guides/data-only.md) and `rust/tests/data_only.rs` exercise
restart and recovery with a fake connector.

**Trading.** `node-app`'s full profile, in shadow, combines local arrivals with broker
deliveries, translates envelopes into node inputs, serves the signed endpoints and drives
`QueryClient`, and sends no order command. A program that sends orders still assembles these
itself and wires order delivery. `rust/tests/adapters.rs` uses a stand-in chain and
`rust/tests/production.rs` runs the production chain with an orders client against a
fake connector. See the [node library design](design/node-library.md) for what remains.

**Why a connector at all.** A broker's gateway is a long-lived, stateful, often interactive
program with its own login, pacing and session rules. Keeping its connection in a separate
process means a node restart does not log in again, a replay never touches a broker, and the
node's crates carry no broker SDK. The node speaks a small, versioned interface of its own
(`connector-wire`); a different broker means a different connector behind the same interface.

### Broker data client

**Port.** An `Arrivals` source of daily bars. For each expected bar of a stream's schedule it
asks the connector's data interface for the contract details, trading hours and the bar of that
date, and turns the answer into a market-data observation under the configured source tag. It
asks for no intraday bar, quote or trade, and refuses a schedule with two bars on one date. The
broker's contract details are not trusted as instrument definitions: they are compared with the
preloaded `InstrumentSet`, and a difference is reported as a fault, never applied.

**History.** A stream with `history` above zero also fetches the expected bars it lacks, up to
that many before its next one, when the client starts and again before the next expected bar after
a bar could not be delivered. Their dates are asked for in ranges of at most 100 expected bars
each, under one deadline for all of them. Every expected date
must be in the answers and every bar must pass the checks of a live bar, or the whole catch-up is
one fault and nothing is sent. The bars enter oldest first: all but the newest as ordinary
observations with their expected open and close, the newest as a recovery of the stream's next
generation, because only a recovery clears a stream's lasting defects and it must be the last and
newest record. The hold a missed bar placed stays until an operator releases it, and so does the
hold of a stream that starts after expected bars have closed. A restart in the middle of a
catch-up asks only for what the node does not yet have. A date the connector never answers holds
back every later bar for up to `history` expected bars, since nothing is sent around a hole. A
repair runs at the next bar's time to be asked and can delay that bar by up to one deadline; if the
node refuses the recovery, the client is one generation ahead of the node and every later bar is
out of order until it starts again.

**Continuity.** The connector answers requests; it does not stream with sequence numbers. So the
node's stream is configured `ingress_counter` and the client numbers the observations itself. A
bar that cannot be delivered takes no number, and the node's expected-bar schedule reports it
missing. The adapter never fabricates, repeats or interpolates a bar.

**Failure.** A failed read is tried again with a doubling, jittered backoff inside
`data_client.deadline`; the answer `busy` (the connector's pacing wait) carries the time to wait,
which is waited out. A bar that cannot be delivered gives one `DataFault` (a bad record or
answer, a contract or trading-hours mismatch, no bar, or an ended task) on the channel
`DataClient::start` returns, and is not asked for again unless the stream has a `history`. **A data
fault is not journalled:** it is not an input. `node-app` drains the channel and exposes the latest
fault through `Status::last_input_fault`. When using the client directly, drain the channel
to keep the stream from waiting on a full queue. The journal records observations that
the data engine's validators refuse.

**Configuration.** The `data_client` settings are in the
[`connector-client`](../rust/crates/connector-client/config-schema.json) schema; how the client
authenticates is under [Security](#security-of-each-link). The
[`connector-client` README](../rust/crates/connector-client/README.md) states the whole behaviour.

### Broker orders client

**Port.** `OrdersPort` (`send`, `poll_result`) and `VenueQueries` (`ask`, `poll_answer`,
`waiting`). A `send` carries a `Dispatch` whose command and client order ids were fixed before
staging; the client forwards them unchanged as the connector's idempotency key and as the
broker's order reference. A place names the venue, account and instrument the connector acts on,
taken from the command; a cancel names its order by the client order id. The node refuses a
strategy's modify.

**Result mapping.** This is the unknown-outcome rule, and the client decides it only here:

| What the client saw | `Transport` | Why |
|---|---|---|
| No connection was made | `NotSent(venue_unreachable)` | the client knows nothing left |
| Status 200 naming the command | `Called(Success)` | delivery only: acceptance of the order comes back as a fact |
| A 4xx whose body is `refused` and names the command | `Called(Refused(code))` | definite, correlated by command id |
| Anything else: a timeout, a reset, a 5xx, `conflict`, `unauthorised`, an answer that does not read or names another command | `Called(Unknown)` | the call may have happened; only a query or a fact settles it |

A client configured `read_only` sends nothing: a command given to it is `NotSent(invalid_input)`.
**The node does not use that `NotSent` as proof.** It records the command's outcome as unknown,
keeps the reservation, asks the venue and halts the account, and it still stages orders when the
orders client is `read_only`.

The client bounds each call by `orders_client.send_timeout`, because a hung call would otherwise
hold the single dispatch path. A command whose result has not returned by its own deadline is the
dispatcher's problem: its committed `Unknown` is what execution recovers from.

**No retry of a send.** A timed-out `send` is never repeated by the client, and the node sends no
unseen command again either (see [Not built yet](#not-built-yet)). The command id is passed as an
idempotency key that the connector must honour, so a resend with the same ids is safe to attempt.
**Why:** two layers that both retry cannot be reasoned about, and the engine is the one that
holds the reservation and the record.

**Queries.** `ask` is read-only; a failed read is tried again as `query_retry` says, a `busy`
answer is waited out, and `query_timeout` bounds all of it. It reads `query_endpoint`, or
`endpoint` if that is absent. Its two forms are one order by command id, and a report of open
orders, executions since a cutoff, positions and cash balances, ending with the observation
cutoff. A cash row is one currency's balance from the account's ledger in the connector's answer
(for each currency its cash and its rate to the base currency), never the total cash value,
which is one figure in the base currency. The ledger's amount is passed on exactly as the broker
states it, finer than the currency's unit or not; a difference from the books is then a cash
difference with both figures. Without a ledger, with more than one ledger of the account, or
with the connector's reason that it is missing or short, cash is not complete. The end states
[completeness for each kind](#execution-lifecycle-and-dispatch): a kind whose read fails, or
that leaves a record out, is not complete, and then a missing row does not
mean zero and the node does not agree.

What a query does not tell the node:

- A lookup reports no outcome of a cancel or modify command, and no rejection. Only the broker
  statuses that mean accepted, filled or cancelled conclude anything.
- A record that lacks what a fact needs is left out with a fault. Positions require a mapping in
  `orders_client.contracts` or an observation in `orders_client.left_out`. A currency's scale is taken from the instruments that
  settle in it or from the cash currencies the program gives the client; a balance other than
  zero in a currency of neither leaves cash incomplete, with a fault that names the code.
- A failed question gives no fact, only a `QueryFault`. The fault channel holds 64; further
  faults are counted and dropped. Keep your own time limit.
- A commission in an execution answer is dropped: a fee comes only as its own `order.fee` event
  (see the adapters below).

**Who declares the venue's behaviour.** The connector reports none. You declare it in the
manifest, twice: `orders_client.behaviour`, which the query client follows, and
`execution.venues[].behaviour`, which the execution engine reads. Each has `duplicate_send` and
`absence_is_final`, and `OrdersClient::connect` refuses a manifest where they differ. "Not found"
is reported as absence proof only with `absence_is_final`; set it only for a connector whose
lookup sees every order it ever accepted. Otherwise a lookup that finds nothing is a fault and the
command stays unknown.

**Bounded questions.** At most `orders_client.query_limit` questions (8 unless set) are
outstanding at the connector. The others wait, with their ids, and are asked when there is room;
`query_timeout` starts then. Every question ends in its answer or in a fault that names it, also
when the task asking it panics or is cancelled. The client's load says how many wait, how often
questions began to wait and how many faults did not fit in the fault channel. The second is the
signal of backpressure: it counts each time a question has to wait because every place is taken
and none was waiting yet, not the moment the last place is taken with nobody waiting. The client
raises no notice of the node itself: the composition, the program that wires the node, awaits the
load and turns it into one. A fault never means that the venue does not have the order. The
simulated venue's query port keeps the same bound.

**The connector's contract (what the connector must do).** The connector is not part of this
repository. To be used with the client it must:

- carry out a place for the venue, account and instrument it names;
- be idempotent on the command id: a second call with the same id and body returns the first
  answer; the same id with a different body is refused (`conflict`), never executed;
- answer a write only after it has durably recorded the command, or answer `unknown`;
- never change an order unless it was started with read-write access (`venue-access`): in
  read-only mode its write routes do not exist;
- answer the account with a `ledger` (for each account its base currency and, for each currency,
  the cash balance and the rate to the base currency) or say in `ledger_unavailable` why it
  cannot, in a text that names no account and no amount.

The [`connector-client` README](../rust/crates/connector-client/README.md#what-a-connector-must-do)
lists the rest, and its `contract` module (feature `test-support`) checks a connector against
it and against the venue contract suite. A check sees a durable record only as far as the
connector's `restart` reaches.

**Configuration.** The `orders_client` settings are in the
[`connector-client`](../rust/crates/connector-client/config-schema.json) schema. The expected
access is checked against what the connector reports at start-up and refused on mismatch.

### The connector link: facts and liveness

The connector is a separate process (see [The venue link in the slow
profile](#the-venue-link-in-the-slow-profile)). Three paths run between it and the node:

```mermaid
flowchart TB
  node["the node and its adapters"]
  connector["connector: a separate process<br/>that holds the venue connection"]
  node -- "HTTP: commands, questions,<br/>requests for daily bars" --> connector
  connector -- "facts, through<br/>a message broker" --> node
  node <-- "a session on one host:<br/>liveness only" --> connector
  connector <--> venue["venue"]
```

1. **Commands and questions: HTTP,** by the clients above.
2. **Facts: a message broker** (NATS JetStream). A connector publishes what the broker says as
   `contracts` envelopes, and `facts-nats` consumes them as the `Inbound` of the node bridge. The
   source tag is bound to the publisher's subject, never read from the payload, so the broker
   must permit each publisher its own subject and nothing else. A delivery is acknowledged only
   after the journal has committed it, and a redelivery returns the original turn's result. A
   message that cannot be decoded, or arrives on a subject no publisher has, is parked and
   committed as a fault, which halts the node.
3. **Liveness: the `session` crate,** over its Unix-socket transport, so only with the connector
   on the same host, mapped to `SessionStatus` facts for `session.venue`. A lost session, or a
   first attempt that fails, halts the node until the session is up again, a reconciliation
   started after that agrees with no order of unknown outcome, and an operator releases the hold
   ([holds](#controls-permission-procedure-and-evidence)). It is not itself a reason to resend or
   cancel.

**The translation is shipped for orders.** An order event says what it is about: version 2 of
`order.acknowledged`, `order.rejected`, `order.cancelled` and `order.modified` carries the `venue`
and `account`, and `order.filled` also the `instrument`, `side` and `currency` (the code of the
currency the execution settled in). `connector_client::order_event_input` is the function you give
`FactsInbound` for a connector's subject: given the connector's publisher tag, the scopes (venue and
account) it may name, the delivery's tag, the envelope and the instrument set, it returns the
node's fact or the reason the delivery is parked. It keeps no table of orders and decides nothing
about an order; the node judges a fact against its own. A delivery is refused when it comes from
another publisher, names a scope the connector may not, is any other kind of event, or is a fill
whose instrument is not in the set, whose currency is not the one its instrument settles in, or
whose quantity (not above zero) or price (not a valid price) cannot be represented; a refusal
carries no venue text, account or amount. A fill's amounts are read as the venue states them:
venues fill between ticks and in odd quantities, so nothing checks them against the instrument's
lot and tick grid, which is a rule for the orders the node sends. The same holds for an
`order.modified`: nothing judges its amounts, neither the order nor a grid. A fill's time is a
number and any value passes; a time that is not a number fails the envelope's decode. A reader
refuses version 1 of the other order events (`order.fee` has only version 1).
`approval_http::approval_input` and `operator_http::operator_input` do it for approvals and operator
commands. **A fee comes through `order_event_input` as `order.fee`** (version 1: venue, account, the
execution it belongs to, the charge's own id, the exact amount as decimal text of zero or more, the
currency's code, when it was charged and the id of the broker's record that shows it).
`order_event_input` turns it into `Input::Accounting` with the fee: the currency is looked up among
the currencies the instruments settle in and then among the program's cash currencies (the parameter
`cash_currencies`), the amount is passed on exactly, and a negative amount, an amount that is not
decimal text or has more digits than a decimal holds, or a currency in neither is parked as
`Undecodable`. An id that is not valid fails the envelope's decode. The book decides the rest: the
source must be bound to it for fees; the same fee again, every field equal, is a duplicate; the same
fee id under another time or another evidence id is a conflict, which halts the account; a fee
before its execution waits; and a fee dated after the time of its turn is refused as not effective,
a refusal that is committed and never retried, so the commission is missing from the book until a
report shows the difference. The query client drops commissions, so a connector must publish the
event for every commission report, also for executions it reads again after a reconnect. Two duties
follow: a fee it reads again is published field for field as before, its time and evidence id from
the broker's record and not from the moment of reading; and its time is not ahead of the node's
clock when it is delivered.

**What a connector owes about its link to the venue.** It brings the liveness session with the
node down once the venue has been out of reach for longer than a grace of its own, a gateway that
stays logged out included, so that the node halts rather than trades blind; a short interruption,
such as a gateway's restart, does not halt the node. After it reaches the venue again it publishes
the executions it missed, and one `order.fee` for every commission report (see the adapters
above). The gateway's login
event and the session events are not inputs of the node in this version.

**Which order events a connector publishes.** Only for orders the node placed. An execution of the
account that is not the node's (a trade made by hand) belongs in a report, where, tied to no
place command, it is a row with its id and time alone: published as an event it is refused by the
node, and one in an instrument the node does not have is parked and halts it.

**Why separate facts from the command response.** The HTTP answer says only whether *delivery*
succeeded; the broker's view of the order arrives asynchronously, may arrive before the HTTP
answer, and may arrive after a timed-out answer. One path for facts, whatever caused them, means
the portfolio and execution engines see a late fill the same way they see a normal one.

**Failure.** If the connection to the message broker drops, the bridge raises its gap latch
(`IngressGap`), whose hold halts the node; a reconciliation asked for afterwards and an
operator's release resume it. The adapter does not guess what was missed. While the broker is
down no facts can return, and commands already in flight remain `Unknown` until a query or a
fact resolves them.

An adapter's own task can end too, and no healthy reading outlives it. Nothing is restarted by
itself.

- The liveness client tells the session as down, once.
- `facts-nats` tells the bridge of one gap, reads nothing more, and says through `Broker` that it
  has ended, which is not an interruption. From then on the runner keeps its stop latch set: no
  place command leaves the node, whatever holds an operator releases, until the program has been
  started again with a new broker. Cancels are still sent. This is state of the running program,
  not a hold in the journal, so a restart with a working broker is not blocked by it. The node
  hears nothing from the venue meanwhile, so the gap's hold should stay until then.
- A data stream or closes file task is reported as a `TaskEnded` fault however it ends, also when
  a stream has asked for its last expected bar, beside the expected-bar and freshness timers that
  already restrict. Only dropping its client is not reported.

**What each liveness setting bounds.** `session.heartbeat` sets the interval: a connector that
is silent for 2.4 intervals is lost. `session.timeout` bounds only the logon of each connection.
The logout timeout and clock tolerance keep their defaults. `node.session_peer_uid`
selects the connector's Unix user for `LivenessClient::start_with_peer_uid`. The default
is the node's effective user.

**Configuration.** The `facts` settings are in the
[`facts-nats`](../rust/crates/facts-nats/config-schema.json) schema and the `session` settings
in the [`connector-client`](../rust/crates/connector-client/config-schema.json) schema.

### Postgres store and projections

The journal's durable storage is `journal-postgres` (append and read, exclusive writer,
snapshots, the transactional inbox receipt and the delivery projection). Its writer holds an
advisory lock per stream and never reconnects: a lost connection ends it. It refuses a server
with `fsync` or `full_page_writes` off.

**Read-side projections** (`projections-postgres`): tables of current positions, orders,
executions, fees, holds and strategy decisions for people and tools to query.
`projection_strategy_record` keeps each committed decision by stream and journal position,
including during a shadow run. Decisions add no audit entries. **Why separate:** the journal is the
single authority; a projection is a *derived, rebuildable* read model that a human or a report
reads, never something an engine reads back. The projector tails committed records by position,
applies whole turns in one transaction together with its own progress cursor, and can be dropped
and rebuilt from the journal at any time. `Projector::lag` counts unapplied journal
positions. `node-app` exposes this through `Status::projection_lag` and ends the run on
a current projector failure. Trading decisions never read the projection.

**Failure.** A projector crash resumes from its stored cursor; applying a record twice is
harmless because each row is keyed by what it describes, carries its journal position and keeps
the highest. A record it cannot decode stops the projector with a coded error rather than being
skipped.

**Configuration and setup.** The projector's settings are in the
[`projections-postgres`](../rust/crates/projections-postgres/config-schema.json) schema. The
store takes an open connection. `node-app` opens it with the writer role. Use
[`node-migrate` or `node_app::migrate`](../rust/crates/node-app/README.md#migrations)
with the schema owner to install or upgrade the tables, policies and grants. The
[`journal-postgres`](../rust/crates/journal-postgres/README.md) and
[`projections-postgres`](../rust/crates/projections-postgres/README.md) READMEs give the order
and the grants for roles without schema rights; creating the roles is the deployment's job. Both
adapters refuse a schema version they do not know. **Neither is built with TLS** (see
[Security](#security-of-each-link)).

### Notifier and approval ports

**Notices (out).** A notice is a committed output (severity, stable code, scope, correlation
ids). `notify-http` is a destination for it: `Notifier::post` posts one JSON document to a
configured URL, once. `node-app` looks up the oldest pending notice with
`PostgresJournal::turn_for_output` and posts it on a separate task through `notify-http`
or a custom `NoticePoster`. The writer acknowledges delivery or filtering below
`notify.min_severity`. Failed posts retry without blocking commits. Receivers must
deduplicate by the stable notice id across retries and restarts. The payload
carries codes and ids only, no venue text, account numbers, quantities or prices.
For `hold_placed` and `hold_released`, `hold_reason` uses the journal's reason format.
For example, `{"finding":{"control":4,"number":3}}` identifies finding 3 of control 4.
Replay checks these notices in output order along with the hold facts.

**Approvals (in).** `approval-http` is a small endpoint that verifies an operator's signature,
turns one request into an `approval.decided` envelope (decision, request id, scope, principal tag,
validity) and publishes it to the facts broker under its own publisher identity. It then reaches
the node by the same `Inbound` path as a fact, so the inbox admits it once and controls decides
validity against current state. The endpoint holds no approval state and decides nothing: it
cannot approve a stale, expired or already decided request, because controls refuses those. **Why
through the bridge:** a second input path with its own deduplication would be a second place where
an approval could be applied twice. **Whoever can publish on the endpoint's subject can approve,**
so give that right to its broker account alone.

**Operator commands (in).** `operator-http` is built the same way, on the rules the two endpoints
share in `signed-http`: the signature check, the age rule, the nonce memory, the loopback-only
listener and the limits on body, connections and nonces. One request carries one of the five
operator commands, written as the node's journal writes them (a reconcile names its account in a
`scope`, as the journal does), and becomes an `operator.command`
envelope (command id, principal tag, command) on its own subject under its own publisher name. The
principal's tag comes from the credential's settings, never from the request. The endpoint holds no
state of the node and decides nothing: the node's `controls.principals` gives or refuses the role,
and a command without its role changes nothing and is journalled as `OperatorRefused`. The
envelope carries the request's `expires_at_ms`, and the node refuses a command that arrives after
it, so a command the broker delivers late is not carried out. A reconcile or a release the node
has taken is not carried out again under the same id until it expires. A release of
a hold, a halt, a kill or a reconciliation that names a scope the credential's scopes do not cover
is refused at the endpoint. It is a second endpoint, not a second route of the first, so that the
right to publish approvals and the right to publish commands are given apart. **Whoever can
publish on its subject can halt, cancel and release holds,** so give that right to its broker
account alone. `operator_http::operator_input` reads the envelope back into the node's operator
input in your translation; a command from another publisher is refused. A public key of small
order and one key under two credentials are refused at start, and each endpoint and each node needs
keys of its own, since a signed body names no endpoint.

**Replay of a request.** A request is accepted while it has not expired and its signing time is at
most `approval.max_age` (`operator.max_age` for commands) old and 5 seconds ahead. Nonces are kept
in memory, so after a restart a young enough request is accepted again; it makes the same
envelope, which the inbox admits once. A decision that states no validity is valid for
`approval.validity` (300 s) after it was signed. Each endpoint takes bodies up to 4096 bytes, 32
connections and 4096 remembered nonces for each credential, so one credential cannot keep another
out. The envelope's id is a digest of the envelope, which holds the signing time but no nonce:
for a command, the same request sent again is the same delivery, but a command signed again at
another time (after a `not published`, say) is another delivery, and a command whose first envelope
did arrive reaches the node twice. The node judges that itself: a reconcile or a release is carried
out at most once while it is valid, and not after its expiry, however many envelopes arrive (see the
operator roles above); a halt, a kill and a cancel are carried out whenever they arrive.

**Failure.** An unreachable endpoint means approvals do not arrive and waiting orders expire
by their own deadline; nothing is released by default. With the operator endpoint or the broker
down, no halt or kill can be given through it: an operator who needs one must have another way to
the node. A request that cannot be published is answered with an error, never success.

**Configuration.** The `notify` settings are in the
[`notify-http`](../rust/crates/notify-http/config-schema.json) schema and the `approval`
settings in the [`approval-http`](../rust/crates/approval-http/config-schema.json) schema; the
`operator` settings are in the [`operator-http`](../rust/crates/operator-http/config-schema.json)
schema. The
node's `controls.principals` still decides an approver's rights.

### Audit log

**What it is.** An append-only, ordered record of every control-relevant event for review:
approvals and their dispositions, hold changes and releases, operator commands, control
findings, control decisions other than a pass, configuration manifests and notices committed for
delivery (not their sending), each with time, causal ids and, where the record has them, principal
and scope.

**Why a projection, not a second writer.** The journal already records every input and output
in order. A second log written beside it could disagree with it and could succeed when the
journal failed. The audit log is therefore derived from the journal by a projector of its own,
`AuditProjector`, restricted to a fixed list of record kinds, and stored in its own table with a
hash chain: each row stores the hash of the previous row and of its own content. **What this
gives:** a reader can detect an edited, removed or reordered row. **What it does not give:**
protection against someone who can rewrite the whole table; for that the chain head can be exported
(see decision 8) to a place the node cannot write.

**Failure.** Trading stops when the audit record cannot be written. How: nothing is released
(no order, cancel or notice) before its journal record is committed, and that journal record is
the audit log's only source; so a record that cannot be written is an order that is not sent. The
projection itself can stop, fail its chain check or fall behind. Each of these is a finding that
places a hold through controls: the projection has stopped, the chain check reports a bad row
(the command names the first one, and the projection stops writing), or the projection is behind
the journal by more than `audit.max_lag`. Whether this hold may be switched off is a maintainer
decision (decision 10); the default is no.

**How the finding reaches the node.** An `AuditMonitor`, an `Arrivals` source in
`projections-postgres`, steps the projector and reports whether there is a finding.

- **Input:** `VenueFact::SessionStatus`, the existing report that an outside part is connected,
  under the reserved venue id `audit-log` (`node::AUDIT_LOG_VENUE`): connected means there is
  no finding. No message type is added (rule 1), the reading is journalled like any input, and a
  replay decides the same without a database.
- **Source:** a source tag the composition binds to the monitor and to nothing else. The monitor
  runs in the node's process, so no network publisher can speak under it;
  `node::audit_log_health` ignores the venue id under any other tag.
- **Owner of the hold:** the register's mandatory holds control, which every register has.
  `ControlsState::audit_log` places a node-wide halt with `Reason::AuditLog` on an unhealthy
  reading and releases it on a healthy one. Neither an operator nor an emitter can place or
  release it, and no setting reaches it.

The three conditions share this one hold, which stays while any of them does. The monitor
reports unhealthy too when its task has ended or a step has not returned for 30 seconds. It
judges the log before and after each step, so a lag that one step catches up is still reported,
and it reports a failure that healed before the node asked, followed by the healthy reading.

**Running the monitor.** `node-app` merges the monitor's readings into arrivals under
`node.audit_source`. Production controls apply them to the audit hold. A healthy reading
is required for readiness and leaves the separate startup hold in force.

**Checking the whole chain.** Each projector step compares only the tail with the head.
To catch edits to older rows, `node-app` runs `verify_audit_log` before projection and
again after each `node.audit_interval_secs` interval on a separate audit connection.
A recorded break stops audit writes and reaches the monitor through the head.
A verification error or a break that cannot be recorded fails startup or ends the run.
Programs using the projector directly must schedule `audit-verify` or `verify_audit_log`.

**Configuration.** `audit.enabled` (`false`), `audit.kinds` (the fixed default list; narrowing
it is refused), `audit.export_head` (a destination or none; none by default),
`audit.max_lag` (positive; required when the audit log is enabled).

### Closing-price source

**Port.** An `Arrivals` source of daily bar observations under its **own** source tag, so the
cross-source detector can compare it with the broker's bar of the same instrument and day.
**The source is reference-only:** valuation, risk and order pricing read only an instrument's
reference stream, and the source refuses to start if one names its tag. **Strategy callbacks
still receive its bars,** so a strategy must pass over the ones that carry this tag. The adapter,
`closes-file`, reads a CSV file of daily closes (instrument, date, close, optionally volume) at a
configured path, which any provider's export or a scheduled download can produce. **Why a file:**
it needs no provider-specific code, no credentials in the core and no network from the node, and
it is replayable. A provider-specific adapter is yours, behind the same port.

**Failure.** A missing file, an unreadable one or one that is not that CSV is a coded fault, not
an empty answer; a bad row is left out with its line number. A missing close at its grace deadline
is `SourceMissing` from the data engine and a hold from controls, as for any other source. The
adapter never copies a close from another source. One price becomes the bar's open, high, low and
close. A later change to a close already sent is a conflict and the first is kept. At start nothing
older than the latest bar closed by then is sent.

**Configuration.** `closes.path`, `closes.source_tag`, `closes.instruments` (symbol →
instrument), `closes.field` (the column), `closes.poll_interval` (positive), `closes.max_rows`
(positive). All required except the interval's default (60 s).

### Cash-movement source

**Port.** An `Arrivals` source of cash movement and conversion inputs under its **own** source
tag, for one book. Deposits, withdrawals, interest, dividends, charges and conversions between two
currencies reach the book from a file that a program or a person keeps, each with the id of the
record that shows it, so that the book's cash follows an account that has such movements and the
reconciliation keeps agreeing. The adapter, `accounting-file`, reads a CSV file (`id`, `kind`,
`currency`, `amount`, `effective_at`, `evidence`, and `counter_currency` and `counter_amount`,
which only a file that holds a conversion needs) at a configured path. **Why a file:** as for the
closing prices, it needs no provider-specific code, no credentials in the core and no network from
the node, and it is replayable. Reading a broker's statement is yours, behind the same port.

**The source decides nothing about the book.** The portfolio engine takes a movement or a
conversion only from a source bound to the book for its kind, answers the same row again as a
duplicate and a different row under one id as a conflict. The adapter refuses to start for a book
that does not bind its tag for any cash kind, `conversion` included. Each row is sent once per
run, in the file's order, and rows added later when the file is next read; a new start sends every
row again, which the duplicate rule answers. A row dated after the node's time is held back, with
no fault, until it is effective, because the book refuses an input that is still ahead and the
source would not ask again. The source takes the node's clock for this. A row whose turn the node
does not apply is not sent again in the run.

**The currencies of a row** are ones of the book's `opening_cash`: the adapter leaves out a row in
any other. A conversion needs both, so to convert into a currency the account starts without,
give it an opening cash of zero.

**Failure.** A missing file, an unreadable one, one that is unfinished or is not that CSV is a
coded fault, not an empty answer. A file that changed while it was read is dropped without a
fault, and the rows of the read before stay in use. A row with an unknown kind, an amount or
`counter_amount` that is not exact decimal text, is zero or has the wrong sign for its kind, a
currency that is not one of the book's or a conversion that names one twice, a conversion that
lacks a counter column or another kind that has one, a time that cannot be read, or an id or
evidence that is missing or too long is left out with its line number. An amount is passed on
exactly, even finer than its currency's unit, as the books keep unrounded amounts; it is
normalized first, so that the journal, which writes a decimal normalized, replays what the turn
applied. Two rows of one id that differ, or one of which is left out, are both left out. The
source remembers what it sent only for the ids the file holds. No fault carries an amount or an
account.

**Configuration.** `movements.path`, `movements.source_tag`, `movements.venue`,
`movements.account`, `movements.poll_interval` (positive, default 60 s) and `movements.max_rows`
(positive). All required except the interval.

### Adoption source

**Port.** An `Arrivals` source of adoptions under its **own** source tag, for one book: the
positions an account already holds when the node's stream opens, read from a CSV file (`evidence`,
`instrument`, `quantity`, `cost`, `owner` and optional `opened_at`), one row per lot, oldest first. The adapter is
`accounting-file`. The rows of one `evidence` are one holding of one instrument; the source cuts a
holding into adoptions of at most seven lots, in order, and names them `<evidence>#<part>`.

**The source decides nothing about the book.** The book takes an adoption only from a source bound
for the kind `adoption`, only in the opening of the stream, answers a repeat as a duplicate and
other contents as a conflict. The file is read once, when the source starts, whole or not at all:
a holding is not adopted in part. At start the source refuses a file with a row that cannot be
read (with its line), a holding whose rows are not together or differ in instrument, sign or
owner, an evidence id that cannot take its part number, an instrument the node's instrument set
does not have, and a book that does not bind the tag for `adoption`. It also refuses every file
the book would not take whole, using the book's own rules: the adoptions are applied in order to a
scratch book of the same limits and opening cash, so a lot the book refuses, an instrument over
`lots_per_position` in all its holdings, holdings of one instrument that differ in sign or owner
and more instruments than `limits.positions` are refused with the line of the holding. A second
start sends the adoptions again: in the opening the book answers duplicates, after it refuses them
as outside the opening, which changes nothing.

**Configuration.** `adoptions.path`, `adoptions.source_tag`, `adoptions.venue`,
`adoptions.account` and `adoptions.max_rows`, all required.

### Classification source

**Port.** An `Arrivals` source of classifications under its **own** source tag, for one book: the
decisions about executions that a venue's report lists and the node does not know, as excluded or
from before the adoption, read from a CSV file (`execution`, `class`, `evidence`). The adapter is
`accounting-file`; it reads the file at every poll, as the cash-movement source does, and its
faults are reported the same way, with a line and with no account.

**The source decides nothing about the book.** The book takes a classification only from a source
bound for the kind `foreign_evidence`, answers a repeat as a duplicate and another decision about
the same execution as a conflict; the adapter refuses to start for a book that does not bind its
tag. A row with an unknown class or an id that is not valid is left out with its line, and so are
two rows of one execution that differ.

**Configuration.** `classifications.path`, `classifications.source_tag`,
`classifications.venue`, `classifications.account`, `classifications.poll_interval` (positive,
default 60 s) and `classifications.max_rows` (positive). All required except the interval.

### Security of each link

| Link | Who may call | Secrets (held outside the core) | What a failure reveals |
|---|---|---|---|
| Node → connector, reads | the node's client credential | a bearer token from a file path | a status and stable code; no broker text, no account ids |
| Node → connector, writes | the same, **and** only when the connector runs read-write | the same | the same; a read-only connector has no write routes (404, not a refusal) |
| Connector ↔ node, liveness | one expected Unix user at each end, checked on every connection | none: there is no token | the session ends and the node is told it is down |
| Connector → message broker | a publisher identity per connector | broker credential from a file path | the connector's own concern |
| Message broker → node | transport identity bound to a configured source tag | consumer credential from a file path | an unknown publisher is parked under a configured tag |
| Operator → approval endpoint | a configured key; requests are signed and carry an expiry and a nonce | public verification keys from a file path | `unauthorised` for every refused request: no hint which part failed |
| Operator → operator endpoint | as for approvals, with its own keys and its own broker account | public verification keys from a file path | `unauthorised` for every refused request: no hint which part failed |
| Node → Postgres | separate writer and projector roles without schema creation rights | the connection each role opens | statement errors carry a code |
| Node → notifier | whoever holds the destination's token | a token from a file path | a status code; payloads hold codes and ids only |

Rules of the HTTP and message-broker links: `http` and `nats` are accepted only to loopback, any
other address needs TLS, and a plaintext address elsewhere is refused at start-up. The connector's
HTTP links take no Unix socket and no client certificate. The approval and operator endpoints serve
plain HTTP on loopback only; reach them from elsewhere through a TLS proxy. The liveness link's
acceptor checks a private directory (0700) by default. For two users, configure the
[shared socket group](../rust/crates/session-uds/README.md#security-boundary) and a
02710 directory on the acceptor. The initiator checks the peer uid only at the socket layer.

Two limits to know:

- **The Postgres adapters are built without TLS** and check no database address. A connection is
  plaintext unless your program enables a TLS feature of `sqlx` and asks for TLS; `audit-verify`
  as built here cannot use it.
- **The notifier honours the proxy variables of the environment,** unlike the connector clients.
  With a proxy set that does not exclude the receiver, a notice and its token may go to the proxy,
  also for a plain-`http` loopback URL.

Secrets are read once at start from a file whose mode the adapter checks, and are never part of
the journal, a manifest or an error. Decoders refuse unknown fields; sizes and counts are bounded.
The wire types carry no float anywhere an amount or a price could be. The adapters write no log.

### First contents of the new crates

**`connector-wire`** holds the types of the three connector interfaces and nothing else: the
execution interface (positions, account, open orders, executions, order lookup, errors), the data
interface (daily bar request and answer, contract details, trading hours) and the orders interface
(commands and the connector's access). Amounts, prices and quantities are exact decimals, never
floats; decoders refuse unknown fields; the path carries a version. It has golden fixtures of
made-up data. The account answer carries the ledger of each account (its base currency, and for
each currency the cash balance and the exchange rate) and `ledger_unavailable`; both may be left
out on reading.

**`ibkr-mapping`** holds the pure mapping of broker records to those wire types (decimals read
from the broker's float fields, account amounts through `money`), the pacing state machine, the
conversion of trading-hours text to typed sessions, and the history-request window computation. Its
`ledger` module builds each account's ledger from the summary's `CashBalance` and `ExchangeRate`
rows, with or without the prefix `$LEDGER-`, and returns a reason, not an error, for a ledger it
cannot build. It performs no I/O and takes time as an input. Its tests use made-up records. Its
pacing values for historical bars are 6 requests per 2 s, 60 per 10 min and 15 s between identical
requests; for contract details, 20 per 10 s.

Code that exists outside this repository is published only on the maintainer's explicit go
(decision 1), file by file, after each file is checked for anything that names a deployment
and with made-up fixtures. The core never gains a dependency on code outside it. A user without a
broker connector can still run everything but live trading, by the proof's simulated venue.

### Implementation slices

Where each adapter lives. Test paths are relative to `rust/crates` unless they start with `rust/`.
The Postgres tests, the broker tests of `facts-nats` and the acceptance run need services and are
ignored by default.

| Part | Crate | What it does | Held by |
|---|---|---|---|
| Wire types | `connector-wire` | The three interfaces, exact decimals, unknown fields refused | `connector-wire/tests/golden.rs`, `connector-wire/tests/refusals.rs` |
| Broker mapping | `ibkr-mapping` | Pure mapping, pacing, hours and history window | `ibkr-mapping/tests/execution.rs`, `ibkr-mapping/tests/pacing.rs` |
| Orders client | `connector-client` | `OrdersPort` over HTTP, auth, the result mapping, the fake connector | `connector-client/tests/orders_client.rs` |
| Query client | `connector-client` | `VenueQueries`, absence proof, bounded questions | `connector-client/tests/query_client.rs` |
| Connector checks | `connector-client`, `venue-contract` | The connector contract and the venue suite | `connector-client/tests/connector_contract.rs` |
| Data client | `connector-client` | Daily bars on the expected schedule | `connector-client/tests/data_client.rs` |
| Liveness | `connector-client` | `session` to `SessionStatus` | `connector-client/tests/liveness.rs` |
| Facts consumer | `facts-nats` | `Inbound` over NATS JetStream, publisher binding, parking | `facts-nats/tests/contract.rs`, `facts-nats/tests/jetstream.rs` |
| Projections | `projections-postgres` | Read-side tables and the rebuildable projector | `projections-postgres/tests/postgres.rs` |
| Audit log | `projections-postgres` | Chained table, `audit-verify`, the monitor and its hold | `projections-postgres/tests/postgres.rs`, `projections-postgres/tests/audit_verify.rs` |
| Notifier | `notify-http` | One post per notice, stable ids, allow-list payload | `notify-http/tests/post.rs`, `notify-http/tests/node_turn.rs` |
| Approval endpoint | `approval-http` | Signed, expiring request to approval envelope | `approval-http/tests/endpoint.rs` |
| Operator endpoint | `operator-http` | Signed, expiring request to operator-command envelope, and the node's input | `operator-http/tests/endpoint.rs`, `operator-http/tests/names.rs`, `rust/tests/production.rs` |
| Closing prices | `closes-file` | File source and the divergence replay | `closes-file/tests/source.rs`, `closes-file/tests/replay.rs` |
| Cash movements | `accounting-file` | File source, cash following a dividend row and a conversion row, and replay | `accounting-file/tests/source.rs`, `accounting-file/tests/replay.rs` |
| Adoptions and classifications | `accounting-file` | A holding adopted in steps and in order, a classification that makes a report agree, and replay | `accounting-file/tests/adoptions.rs`, `accounting-file/tests/classifications.rs`, `accounting-file/tests/replay.rs` |
| Acceptance | `rust/tests` | Send, unknown, query, fact, approval, notice and audit together | `rust/tests/adapters.rs`, `rust/tests/production.rs` |

### Maintainer decisions

These are the maintainer's; each has a default so work can start.

1. Whether any code from outside this repository is published, and which (default: only the wire
   types and the pure broker mapping, file by file after a check and with made-up fixtures;
   publishing needs the explicit go).
2. Whether the SDK-based gateway source and the connector's routes are in scope too (default:
   not now, so the gateway and connector are [not built](#not-built-yet)).
3. The broker for the first adapter set (default: IBKR, see [Not built yet](#not-built-yet)).
4. The credential scheme for the connector links: a bearer token over loopback or a Unix socket
   (default), or mutual TLS across hosts. Main has the bearer token only; the Unix socket and
   mutual TLS are [not built](#not-built-yet).
5. The message broker for facts (default: NATS JetStream, which `outbox` already uses).
6. Whether projections and the audit log are public crates (default: yes) and whether the
   projection tables' schema is a documented public contract (default: yes, versioned).
7. The audit event list (default: the list under [Audit log](#audit-log)), and whether it may be
   narrowed (default: no).
8. Whether the audit chain head is exported, and where (default: not exported).
9. The first closing-price adapter: a file reader (default) or a named provider.
10. Whether the hold placed when the audit projection is stopped, failed or too far behind may
    be switched off (default: no).
11. Publishing any crate to a registry is not decided by this design.

### Open questions

- Which declared `Behaviour` values do real connectors need beyond the proof's list? Only those
  the first connector needs are added.
- Can the connector make every write durable before it answers, for every broker call it makes?
  If not, the contract must allow a documented "unknown after crash" and the retry decision must
  use a query first.
- How should a second node or a standby share one connector's single broker session? Not
  designed; the first version assumes one node per connector.
- Is an external anchor for the audit chain worth its operating cost for the first users?
- How is the broker's own end-of-day statement brought in as evidence for reconciliation? It is
  an accounting input, and no adapter brings it in.

## The data port

There is one way for market data to come in: an `Arrivals` source hands the node market-data
inputs, an observation or a recovery baseline of a bar, quote or trade with its stream metadata,
or the selection of an instrument revision loaded at start-up. The data engine's validators run
at the door, and strategies read what it admitted. No engine queries a database or a venue for
market data. The shipped sources deliver daily bars only
([data client](#broker-data-client), [closing prices](#closing-price-source)).

## The venue link in the slow profile

The connector is a separate process that holds the venue connection. This repository has its
clients and its [contract](#broker-orders-client), not the connector itself.

- Commands and questions go to the connector over HTTP, with the node's bearer token.
- Facts (acknowledgements, fills, cancellations) come back over a message broker.
- The session between the two (the `session` crate) carries liveness only, on one host.

## Order of work

The base types came first, then the node, the engines, the proof and the adapters.

### What exists today

Every crate below is part of v0.8.0. `node-app` first shipped in v0.4.0.
`money`, `session` and `session-uds` first shipped in v0.1.0, and `operator-http`,
`signed-http` and `accounting-file` in v0.3.0. All other crates below first shipped in v0.2.0.
Each is in `rust/crates/<name>`, and the test paths are relative to
`rust/crates`. `rust/tests` runs the adapters together, and `rust/benches` holds the
decision-turn checks.

**Values**

| Crate | What it does | A test that holds it |
|---|---|---|
| `money` | exact price, quantity and money types | `money/tests/fixed.rs` |
| `ids` | fixed-size identifier types | `ids/tests/ids.rs` |
| `clock` | nanosecond time, real or simulated | `clock/src/lib.rs` |
| `instruments` | venue instrument rules, tick and lot grids | `instruments/tests/spec.rs` |
| `market-data` | bar, quote and trade events | `market-data/tests/events.rs` |
| `contracts` | the event envelope and events | `contracts/tests/events.rs` |
| `orders` | order commands and the order lifecycle | `orders/tests/lifecycle.rs` |
| `portfolio` | fill accounting and venue reconciliation | `portfolio/tests/accounting.rs` |
| `venue-access` | read-only and read-write connection modes | `venue-access/tests/access.rs` |

**Node**

| Crate | What it does | A test that holds it |
|---|---|---|
| `bus` | fixed-capacity queue and subscription sets | `bus/tests/bus.rs` |
| `cache` | state banks and partition handles | `cache/tests/banks.rs` |
| `timers` | bounded timers and trading calendars | `timers/tests/timers.rs` |
| `journal` | durable records, codec and storage ports | `journal/tests/schema.rs` |
| `node` | the turn and the production chain of the six engines | `node/tests/production.rs` |
| `node-runtime` | commit runner, restore, replay, dispatch | `node-runtime/tests/runner.rs` |
| `node-app` | PostgreSQL migrations, supervised data-only and shadow runs and offline journal reading | `node-app/tests/migrate.rs`, `node-app/tests/lifecycle.rs` |

**Engines**

| Crate | What it does | A test that holds it |
|---|---|---|
| `data-engine` | market-data admission and quality | `data-engine/tests/admission.rs` |
| `strategy-engine` | restricted strategy callbacks | `strategy-engine/tests/strategy.rs` |
| `risk-engine` | order checks, reservations, limits | `risk-engine/tests/checks.rs` |
| `controls-engine` | control register, holds, approvals | `controls-engine/tests/holds.rs` |
| `execution-engine` | order life, sends, fills, kill sweep | `execution-engine/tests/execution.rs` |
| `portfolio-engine` | books, fees, account reports | `portfolio-engine/tests/books.rs` |

**Storage, delivery and sessions**

| Crate | What it does | A test that holds it |
|---|---|---|
| `journal-postgres` | the journal in PostgreSQL | `journal-postgres/tests/postgres.rs` |
| `projections-postgres` | read-side tables and the audit log | `projections-postgres/tests/postgres.rs` |
| `outbox` | transactional outbox for PostgreSQL and NATS JetStream | `outbox/tests/outbox.rs` |
| `inbox` | receipts and parked messages | `inbox/tests/receipts.rs` |
| `session` | a FIX-style session | `session/src/machine/tests.rs` |
| `session-uds` | its Unix-socket transport | `session-uds/src/transport/tests.rs` |

**Adapters**

| Crate | What it does | A test that holds it |
|---|---|---|
| `connector-wire` | message types of a connector's HTTP interfaces | `connector-wire/tests/golden.rs` |
| `connector-client` | orders, queries, bars and liveness over a connector | `connector-client/tests/connector_contract.rs` |
| `ibkr-mapping` | pure mapping of Interactive Brokers records | `ibkr-mapping/tests/execution.rs` |
| `facts-nats` | a connector's facts from NATS into the node | `facts-nats/tests/contract.rs` |
| `closes-file` | daily bars from a file of closing prices | `closes-file/tests/source.rs` |
| `accounting-file` | cash movements, adopted positions and classifications of foreign executions from files | `accounting-file/tests/source.rs`, `accounting-file/tests/adoptions.rs`, `accounting-file/tests/classifications.rs` |
| `notify-http` | notices posted to a URL | `notify-http/tests/post.rs` |
| `approval-http` | signed operator approvals over HTTP | `approval-http/tests/endpoint.rs` |
| `operator-http` | signed operator commands over HTTP | `operator-http/tests/endpoint.rs` |
| `signed-http` | what the two endpoints share | the tests of both |

**Proof**

| Crate | What it does | A test that holds it |
|---|---|---|
| `venue-contract` | the suite every venue adapter must pass | `venue-contract/tests/fake_venue.rs` |
| `sim-venue` | a simulated venue | `sim-venue/tests/fills.rs` |
| `backtest` | runs recorded history through a node | `backtest/tests/run.rs` |
| `example-strategies` | two textbook strategies and a backtest tool | `example-strategies/tests/strategy.rs` |

## Base types

These choices hold for every crate, so that the crates cannot each decide differently. v0.1.0
contains `money`, `session` and `session-uds` only, so each migration note from v0.1.0 is about
those three. `contracts`, `orders` and `portfolio` are first released in v0.2.0; their notes are
for people who built from `main` before it.

Where these crates sit (an arrow points at a dependency):

```mermaid
flowchart LR
  market-data --> ids & money & clock
  instruments --> ids & money
  orders --> contracts & ids & money & clock & instruments
  contracts --> ids
  session --> clock
  session-uds --> session & clock
  portfolio --> orders & contracts & ids & money & instruments & clock
```

`portfolio ─▶ orders` is the edge by which a book implements `orders::FillBook` and books the
fill that the execution ledger in `orders` admitted. A small crate below both could not hold the
ledger's `NewExecution`: its constructor would have to be public for the ledger to call it from
`orders`, and then any crate could build one and skip the duplicate check. Keeping the type beside
the ledger lets the compiler enforce the check. The cost is that `portfolio` depends on `orders`.

### Ids

**Choice.** The crate `ids`, below `contracts`. Each kind of id is its own type over the same
representation: a byte array of that kind's capacity and a length. It is `Copy`, has no pointer
and never allocates. It holds visible ASCII only, as `contracts` names do today.

**Why.** Ids are in every message of the turn, so they must be fixed-size values; text keeps them
readable in logs and equal to what the venue says. Distinct types stop one kind being passed as
another.

**Ids are opaque.** The representation is private. The public surface is: build from text with
validation, read as text, equality, ordering, hashing, and the wire form as a string; the types
are also `Copy`. Nothing outside the `ids` crate may depend on the byte array or its capacity, so
the representation can later become a compact handle without a change for users. The capacities
below are what validation accepts.

| Type | Assigned by | Capacity (bytes) | Where the number comes from |
|---|---|---|---|
| `ExecutionId` | venue | 64 | the longest documented one found is CME iLink 3 `ExecID`, 40 bytes; the rest leaves room for an adapter to add a date or instrument scope. A UUID (36) and a 64-bit number (20 digits) fit |
| `VenueOrderId` | venue | 64 | the same bound as `ExecutionId` |
| `FeeId` | the venue, or whoever reports the fee | 64 | the same bound as `ExecutionId` |
| `MovementId` | the venue, or whoever reports the movement | 64 | the same bound as `ExecutionId` |
| `EvidenceId` | the venue, or whoever reports the record | 64 | the same bound as `ExecutionId` |
| `AccountId` | venue | 32 | this project's bound: no documented maximum was found |
| `InstrumentId` | venue or program | 32 | an OCC option symbol is 21 characters and an ISIN 12 |
| `VenueId` | program | 32 | this project's bound; an ISO 10383 market code is 4 |
| `ClientOrderId`, `CommandId` | program | 36 | a UUID as text; Binance's [FIX API](https://developers.binance.com/docs/binance-spot-api-docs/fix-api) takes at most 36 |

`StrategyTag` is the registration number of a strategy in the manifest. It is defined in the `ids`
crate so that every engine names the same type. `PrincipalTag`, the tag of an authenticated
principal, is defined there too, and `node` re-exports it.

Some venues take less than 36 for a client order id (CME takes 20). **Nothing checks this**: no
setting states a venue's limit and no node refuses to start over one. A strategy chooses its
client order ids, so it must keep them within its venue's limit.

An id that does not fit is **refused with a typed error**, `InvalidId` (`Empty`,
`TooLong { len, max }`, `BadCharacter`). It is never truncated or hashed: two executions that
share a prefix must not become one. An input that holds such an id does not decode, so none of it
is applied; a delivery from the inbox is parked and committed as a fault, which halts the node.

A venue symbol with spaces (a padded OCC symbol, say) is not a valid `InstrumentId`; the adapter
keeps the mapping between the venue's spelling and the id.

**On the wire** an id stays a JSON string with the same field names, so the envelope reads as it
does today. Reading an over-long one fails the decode. `EventId`, `Source` and `Subject` are not
on the order path and stay owned strings in `contracts`.

**Migration.** v0.1.0: none. `session::CompId` is unchanged; it is not on the order path. From
`main`: the order ids shrink from 256 bytes to the capacities above and become `Copy`;
`contracts` re-exports them, and `portfolio::InstrumentId` moves to `ids`. The `order.*` events
were in no release before v0.2.0, so they were first written at version 1; the five events a
connector publishes about an order have since moved to version 2.

### Price, quantity and notional

**Choice.** On the order path `Price`, `Quantity` and `Size` are `i64` counts of 10⁻⁹ (nine
decimal places), in `money`.

| Type | Holds | Range |
|---|---|---|
| `Price` | a price; may be zero or negative where the instrument allows | ±9 223 372 036.854775807 |
| `Quantity` | an order or fill amount, always above zero | up to 9 223 372 036.854775807 |
| `Size` | a total or a displayed amount, zero or above | 0 to the same maximum |
| `Notional` | price × quantity, an `i128` count of 10⁻¹⁸ | about ±1.7 × 10²⁰ |

**Why.** Integer comparison and addition are cheap, exact and allocation-free. One scale for
every instrument means two values can be compared or added without looking anything up, and a
value cannot be read with another instrument's scale. Nine places cover the usual ticks and
crypto lot sizes (eight places).

- **Arithmetic is checked.** Overflow returns a typed error in every build profile; nothing wraps
  or saturates.
- **Notional** is computed by widening both factors to `i128` and multiplying. The product of any
  two `i64` values fits, so one notional cannot overflow. Summing notionals is checked and
  refuses on overflow.
- **From `Decimal`** the conversion is lossless or refused: more than nine decimal places is
  `TooPrecise`, outside the range is `OutOfRange`. Rounding happens only at the named rounding
  functions, which still take a `Rounding` mode.
- **To `Decimal`** a `Price`, `Quantity` or `Size` always converts exactly. A `Notional` drops
  trailing zeros first and is refused if the rest does not fit a `Decimal`.
- **What stays `Decimal`:** cash balances, cost basis, realized profit, `Money` and settlement,
  and reports. `Decimal` is itself a fixed-size `Copy` value, so using it does not allocate.

On the wire amounts stay decimal text. The writer emits no trailing zeros (`"25"`, not
`"25.00"`).

**Migration from v0.1.0.**

| v0.1.0 | After |
|---|---|
| `Price::new(d, &spec)` | `spec.price(d)` (see [Instruments](#instruments)) |
| `Quantity::new(d, &spec)` | `spec.quantity(d)` |
| `Price::round_to_tick(d, &spec, mode)` | `spec.round_price(d, mode)` |
| `price.value()`, `qty.value()` | `price.to_decimal()`, `qty.to_decimal()` |
| `notional(price, qty)` returns a `Decimal` | it returns a `Notional`; call `to_decimal()` before `Money::settle` |

A tick, lot or price with more than nine decimal places, or beyond the range, was accepted by
v0.1.0 and is now refused.

### Time and the clock

**Choice.** The crate `clock`, with no async runtime:

- `Timestamp`: nanoseconds since the Unix epoch (UTC) in an `i64`, which spans the years 1677 to
  2262;
- `Clock`: a trait with one method, `now() -> Timestamp`;
- a **real** clock that reads the wall clock once when it is built and advances by the monotonic
  clock from there, so it never steps backwards (what `session-uds` does today);
- a **simulated** clock that moves only when told to, and refuses to move backwards.

**Why.** Market data and fills carry sub-millisecond times, 64 bits stay a cheap `Copy` value,
and replay needs time to be an input.

The node reads its clock once per turn and passes the value in. Sleeping and deadlines on a
runtime stay in the transport; `session-uds` gets its time through `Clock`, and its tests with
paused runtime time supply their own implementation.

The envelope's `occurred_at_ms` and the commands' `deadline_ms` stay milliseconds on the wire,
rounded down, so a deadline is never later than the one set.

**Migration from v0.1.0.** `session::Timestamp` becomes a re-export of `clock::Timestamp`.
`from_unix_millis` and `unix_millis` keep their signatures; `unix_millis` rounds down, and
`from_unix_millis` saturates outside the range above.

### Instruments

**Choice.** The crate `instruments` owns what a venue accepts for an instrument:

- from `money`: `InstrumentSpec` (with `check_order` and the new `price`, `quantity` and
  `round_price`), `PriceSign` and `TickTable`;
- not from `portfolio`: the instrument's identity, `InstrumentId`, is in `ids`, so
  that market data and orders can name an instrument without depending on its rules;
- `Instrument` (an id with its spec and tick table) and `InstrumentSet`, the instruments a node
  loads at start-up. An `InstrumentRevision` input selects one of those loaded definitions, so
  the cache takes a change without allocating; new definitions are
  [not loaded while the node runs](#not-built-yet).

`money` keeps values and arithmetic: `Price`, `Quantity`, `Size`, `Notional`, `Money`,
`Currency`, `Rounding` and the rounding function that `instruments` calls.

**Why.** A price type should not need a venue's rules to exist, and the rules change for other
reasons than the arithmetic does.

**Migration from v0.1.0.** Import `InstrumentSpec`, `PriceSign` and `TickTable` from
`instruments`, and use the method forms in the table above.

### Market-data events

**Choice.** The crate `market-data` has three `Copy` events. Each starts with the same header:

| Header field | Type | Meaning |
|---|---|---|
| `instrument` | `InstrumentId` | what it is about |
| `source` | `SourceTag` (`u16`) | which configured feed it came from; the node maps tags to names at start-up |
| `event_time` | `Timestamp` | when it happened, by the source |
| `receive_time` | `Timestamp` | when the node received it, by the node's clock |

| Event | Fields after the header |
|---|---|
| `Trade` | `price: Price`, `quantity: Quantity`, `aggressor: Aggressor` (`Buy`, `Sell`, `Unknown`) |
| `Quote` | `bid: Option<(Price, Quantity)>`, `ask: Option<(Price, Quantity)>` (`None` is an empty side) |
| `Bar` | `open_time: Timestamp`, `open`, `high`, `low`, `close: Price`, `volume: Size`; `event_time` is the bar's close |

**Why.** Fixed-size values go through the bus without allocation. Two times separate the
market's order of events from the feed's delay, and replay needs both. A numeric source tag
keeps the header small. A bar states its open time instead of an interval because a daily bar is
not a fixed number of nanoseconds.

The constructors take typed values only; checks across fields (high against low, a crossed
quote, staleness) are the validators at the data port. A test pins each type's size so that it
does not grow unnoticed. The memory layout is not a wire format.

**Migration.** None: v0.1.0 has none of these types.

### Orders and duplicate executions

**Choice.** An `Order` keeps **running totals**, not a list of fills: quantity, filled (`Size`),
filled notional (`Notional`, from which the average price follows) and the number of fills. The
other lists become bounded too:

- commands with an unknown outcome: at most 4 per order; a fifth is refused and asks for a hold;
- contradicting events: the order keeps a count; the event itself is in the journal;
- a venue's rejection reason: a `RejectCode` in the order and its events. **The venue's own
  text is not recorded**: no adapter passes it on.

**Where duplicates are detected.** Once, in an `ExecutionLedger` in `orders` that the execution
engine owns, before the order and the portfolio see the fill. `Scope` and the `Execution` record
move from `portfolio` to `orders` for it, and a fill gains the venue's execution time.

- The key is venue, account and execution id. The same key with the same contents is a duplicate;
  with different contents it is a conflict for reconciliation.
- For a new execution the ledger returns a `NewExecution`, which only it can build.
  `NewExecution::apply(order, book)` is the one path a fill takes: the order is checked first,
  then the book, which implements `orders::FillBook`, books it. `Order::apply` takes order events,
  not fills. The id is recorded after both have accepted the fill, so a failed application does
  not consume it.

**One scope and instrument per order.** A fill is applied to an order only if its scope and
instrument are the order's. Another is refused with a typed reason, and the order, the book and
the ledger are left as they were.

**Bounded memory.** The ledger has a capacity and a **retention horizon**, both set at start-up.
The horizon must be at least as long as the venue can resend an execution.

- Only an entry older than the horizon may be dropped.
- A fill whose execution time is older than the horizon is **never applied automatically**: it
  could be a repeat of a dropped entry. It goes to reconciliation.
- A full ledger with nothing old enough to drop refuses the fill and asks for a halt. It never
  drops an entry early.
- After a restart the ledger comes back with the rest of the node's state, from the journal.

**Why.** A list of fills grows without limit and is searched on every fill, and a second record
of the same ids in the portfolio would too. One bounded owner fixes both and cannot silently
count a fill twice.

**Open lots are bounded too.** A position holds at most `portfolio.limits.lots_per_position`
FIFO lots. A fill that would need one more is refused (`CapacityReached`), and the order, the book
and the ledger are left as they were.

**Migration.** v0.1.0: none. From `main`: `Order::fills()` is removed (read fills from the
journal), a book takes a fill by implementing `orders::FillBook`, reconciliation looks executions up in the
ledger, and one older than the horizon is reported as foreign unless the caller's policy says it
was already accounted for. `order.filled` gains the execution time; it was in no release before v0.2.0, and has
since moved to version 2 (see [the translation](#the-venue-link-in-the-slow-profile)).

### Open questions

- **Range of nine decimal places.** An instrument traded in more than about 9.2 × 10⁹ units, or
  in steps finer than 10⁻⁹, does not fit. Whether an adapter may declare a unit multiplier is
  undecided.
- **Contract multipliers.** Notional here is price × quantity. Where a futures or option
  multiplier is applied is undecided.
- **Venue id limits.** The execution id bound for venues that document none (IBKR among them)
  needs checking against what the venue sends, and so do the account id bounds of further venues.
- **Clock drift.** A real clock anchored once drifts from the wall clock in a long-running node.
  Whether and how it re-anchors is undecided.
- **Compact ids on the order path.** Whether instrument, account and client order ids become
  small integer handles (assigned at start-up, with the text kept in a table and in the journal)
  is decided when the first benchmark shows what the inline text form costs.
- **Release numbers** after v0.8.0 are proposed in the
  [release plan](design/node-library.md#release-plan), not fixed.

## Not built yet

The following work remains after v0.8.0. The [node library design](design/node-library.md#optional-publication-and-the-full-profile)
gives the proposed order, tests and release plan. The shadow run of the full profile is released
in v0.7.0. Strategy decision records, holdings left out of a book, opening times on lots and
the rule for spending sale proceeds are released in v0.8.0. Sending live orders
is what is not built yet.
See [prerequisites for trading](design/node-library.md#prerequisites-for-trading)
for how the remaining limits affect the first full profile.

- **Live order delivery in `node-app` (F6b).** The full profile runs in shadow and sends no order
  command. Sending is not built.
- **Attribution for each account.** A strategy's attributed position is kept for the strategy and
  the instrument, over all its accounts, so a strategy's order can be a proven reduction on an
  account whose holding the strategy never built or adopted.
- **Booking a trade made by hand** in one of the node's own instruments: no input does it, so
  the account differs until the position is flat again. A holding in a contract the node does not
  list cannot be reported at all, and leaves the positions of a report incomplete.
- **A broker connector and gateway.** `connector-client`, `connector-wire` and `ibkr-mapping` (the
  first broker is IBKR) are here; the process that holds a venue session is not. Without one,
  live trading needs your own, behind the same interfaces.
- **Translation of connector session and login envelopes.** The node takes liveness
  readings over a Unix socket. `connector_client::order_event_input` translates order events.
- **Market data other than daily bars from a shipped source:** no intraday bar, quote or trade.
- **A rebate or other credit from a connector**, and a connector that publishes `order.fee`: the
  event and its translation are shipped, a fee is never negative and a cash movement covers a
  credit.
- **A bound on an execution's time.** Nothing checks an `order.filled` time against the node's
  clock: a fill dated ahead is booked as stated, while a fee dated after the time of its turn is
  refused as not effective.
- **Holding an accounting input dated ahead.** A fee, a cash movement or a conversion dated after
  the time of its turn is refused as not effective and is not kept for later. The file source holds
  such a row back itself; a connector must not publish a fee ahead of the node's clock.
- **A Unix socket or client certificate for the connector's HTTP links**, and a liveness link
  across hosts.
- **TLS built into the Postgres adapters.**
- **An exported lag metric for projections or notices.** Current projection lag is available
  through `Status::projection_lag`.
- **Bringing in the broker's end-of-day statement.**
- **State migration** between manifests, for a change of configuration, calendar, instruments,
  strategy or build.
- **Retrying an input recorded as not applied**, or any other input that corrects the books apart
  from the venue's own executions, fees, cash movements and conversions, and adoptions in the
  opening.
- **Order modification.** A strategy's modify is refused.
- **Loading instrument definitions while the node runs.**
- **Appending several turns at once** (pipelining), and **copying only what a turn wrote** instead
  of the whole state.
- **Journal compaction** or any retention setting.
- **A node fault or hold for a stuck publication.**
- **Audit publication of input records by the runner**, which owes only outputs to destinations.
- **Timing of the commit and send waits.**
- **The fast profile**, behind the same ports: a ring-buffer bus, a local-disk journal and
  in-process market-data feeds, with pinned threads and a binary wire format.
- **FIX feeds and order entry**, and **a matching engine** with queue position and latency.
- **Settings for a strategy's data and account-fact subscriptions.** What reaches a strategy
  follows from its registered instruments and accounts.
- **A controls check before the strategy runs**, of session, calendar, approval and the holds on
  accounts and instruments.
- **A reservation-change fact** published by risk.
- **Releasing a hold by its id.** An operator names source, scope and reason.
- **Sending an unseen command again.** The retry rule is decided and nothing stages a resend.
- **Periodic or start-up reconciliation, and a timeout for a report.** An operator asks for each
  report.
- **Knowing that a command was not sent.** A port's `NotSent` and a read-only connector client end
  as an unknown outcome. Of a port's answers, only the shadow orders port's withheld one closes a
  command as never sent.
- **A second risk check before a command leaves**, and replacing the proofs it was cleared with.
- **A fill fact for a strategy.**
- **Capacity or accounting migration**, for a full identity table or a difference the book cannot
  represent.
- **Capacity and arithmetic codes for a failed accounting turn**, apart from an adoption whose
  book is full.
- **A check of a venue's client order id limit**, and a setting that states one.
- **Recording the venue's rejection text.**
- **Latency on order entry in a backtest.**
- **Holding a backtest's orders to their session**, and a closing-auction order to its occurrence.
- **A fault script in a backtest's settings.**
- **A command-line backtest of your own strategy.**
- **A reusable contract suite for strategies.**
- **The alternative example strategies**, A2 (channel breakout) and B2 (top-of-book imbalance).
