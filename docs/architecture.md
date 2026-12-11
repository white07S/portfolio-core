# Architecture

portfolio-core is a framework for building a **trading node**: a program that takes in market
data, runs a strategy, checks what the strategy wants against limits and controls, sends the
orders that pass to a venue, and keeps the books. The framework supplies the loop, the engines
and the safety rules. Your program supplies the strategy, the configuration and any adapter it
needs that the project does not have.

The sections from here to [Engines](#engines), [Order of work](#order-of-work), and in Engines
[Ownership and shared contracts](#ownership-and-shared-contracts),
[Data](#data-one-admission-path), [Strategy](#strategy-restricted-deterministic-callbacks),
[Risk](#risk-check-and-reserve-atomically),
[Controls](#controls-permission-procedure-and-evidence) and
[where these live](#where-data-strategy-risk-and-controls-live), describe the node on main. What
they name and main does not have is listed in [Not built yet](#not-built-yet). The rest of
[Engines](#engines), and [Proof](#proof), [Adapters](#adapters) and
[Base types](#base-types), are design sections: where one says that something is planned or does
not exist yet, that is the state when it was written, not a statement about main. Only `money`, `session` and `session-uds` have been released; the rest is built from
main. The design was agreed in [#6](https://github.com/white07S/portfolio-core/issues/6).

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
| inputs: market data, session status | `Arrivals` | in | `connector-client` (bars, liveness), `closes-file`, `backtest`, the audit monitor of `projections-postgres` |
| inbound deliveries: venue facts, approvals | `Inbound` | in, acknowledged | `facts-nats`; `approval-http` publishes approvals to the broker it reads |
| orders | `OrdersPort` | out, answered with the send outcome | `connector-client`, `sim-venue` |
| venue queries (read-only) | `VenueQueries` | out, with an answer | `connector-client`, `sim-venue`; your program drives it, the runner does not |
| storage | `Journal`, `Snapshots`, `Deliveries` | out and in | `journal-postgres`; an in-memory store in `journal` |
| notices | a delivery destination | out | `notify-http` |

## Environments and profiles

The **environments** are replay, paper, shadow and live. They name ways of running one node, not
settings: nothing in the code names an environment, and they differ only in adapters and
configuration. Replay is `node_runtime::Replay`; a backtest runs the node against `sim-venue`;
paper and live are whatever venue your connector reaches; shadow needs an orders port that sends
nothing, which [is not built](#not-built-yet). There is no separate backtest engine whose
behaviour could drift from the live one.

The **profiles** say how the node is deployed. What main supports is the **slow** profile: the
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

An operator releases a hold with `OperatorCommand::ReleaseHold`, an operator input. No adapter in
this repository connects an operator to the node, so your program must produce that input; the
start-up hold cannot be lifted without it. The approvals port only decides approval requests.

Any part may ask for a hold. Only controls places and releases one, and its check before the send
enforces it. The node starts halted. A lost venue session or an ingress gap halts it again until a
reconciliation agrees and an operator releases that hold. Holds are journal records, so a restart
never clears one.

## The journal

- The journal and the outbox are one record.
- Nothing leaves the node before its record is committed.
- Inputs and outputs are recorded in one sequence, so a replay reproduces the decisions.

## Node

This section is the kernel contract: what main does, and where its limits are. It builds on the
[Base types](#base-types). The node favours
one owner and explicit commit boundaries; a faster queue or store must preserve the same
observable behaviour.

### A turn and its commit

One turn consumes **one admitted input**, runs its synchronous consequences to completion, and
produces a bounded, ordered list of outputs. Its mathematical contract is:

```text
step(committed_state, input, now) -> (candidate_state, outputs, disposition)

admit -> step -> append complete turn -> durable commit -> install state -> release outputs
                     no I/O                 outside the turn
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
| Input: operator | halt, kill, cancel, reconcile and release-hold, each with a command id and authenticated principal tag. No adapter in this repository produces them, so your program must |
| Input: approval | decision, request id, scope, principal tag and expiry; authentication happens at the port, validity against current state in controls |
| Input: accounting | a fee or cash movement, accepted only from a source bound to its book |
| Input: lifecycle/fault | `Start`, `Stop`, `IngressGap`, `InputFault`, `DeliveryCheck`, `DeliveryFailed`, `ReportContinue` and `SweepContinue`, which come from the runtime |
| Output: order command | the execution engine's place or cancel, with stable command and client order ids and a deadline; a place also carries its scope (venue and account) and instrument, and a cancel is tied to its order by client order id. **Modifying an order is not supported**: a strategy's modify is refused as an unsupported intent |
| Output: fact to publish | data results; refusals and limit breaches; order, portfolio, fee and movement changes; report results and differences; timer scheduled, cancelled and rearmed; hold changes; operator and command dispositions; reconciliation results; findings, evidence and approvals; venue queries; and work left for a later turn |
| Output: notice | severity, stable code, scope and correlation ids |
| Output: request for a hold | source, scope, reason and requested restriction; only controls turns it into a hold-change fact |

Reconciliation is a sequence of bounded rows plus an end marker, not a vector in one message.
Definitions and their revisions are loaded at start-up, and
[none can be added while the node runs](#not-built-yet); an unknown revision is refused with a hold
request. Large tick tables never enter the bus. This is main's answer to the instrument-update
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
| Strategy | order intents and hold/notice requests; no command or cache-write constructor |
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
A command that is not sent as committed returns to the node by one of two paths:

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
new stream starts from the configured opening cash with no positions, and its start-up hold is
released only when its books agree with the venue's report. So change over while the account is
flat with no order working, and set the opening cash to what the account holds. Plan this before
a calendar's coverage ends: at the end the node halts.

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
outbox and the inbox. A user's binary is the composition root that constructs adapters and
hands them to the runner; strategies receive only the node's restricted context.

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
  portfolio            -> clock, contracts, ids, money, orders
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
  portfolio-engine     -> cache, clock, contracts, ids, market-data, money, orders,
                          portfolio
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
  connector-client     -> clock, connector-wire, contracts, data-engine, ids, instruments,
                          journal, market-data, money, node, node-runtime, orders,
                          portfolio, session, session-uds, timers, venue-access,
                          venue-contract
  ibkr-mapping         -> connector-wire, money
  closes-file          -> clock, data-engine, ids, market-data, money, node, node-runtime,
                          timers
  notify-http          -> ids, journal, node
  approval-http        -> clock, contracts, facts-nats, ids, inbox, node, orders,
                          risk-engine
  # proof
  venue-contract       -> clock, contracts, ids, money, orders
  sim-venue            -> clock, contracts, ids, instruments, journal, market-data, money,
                          node, node-runtime, orders, portfolio
  backtest             -> clock, contracts, controls-engine, data-engine, ids, instruments,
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

What changed for users who build from main is in the [changelog](../CHANGELOG.md). A later break
in a public interface requires its own migration note.

### Open kernel questions

The choices above are what main does. These stay open:

- Which measured state sizes justify copying only partitions whose write handles were taken,
  or replacing the two banks with an undo log or page overlay? The instruction-count gate
  measures one state copy by itself (`STATE_COPY` in `rust/benches/baseline.rs`), for the test
  engines; engines remain unaware of the rollback mechanism.
- Could a fast profile record the input durably first and then run the turn against one state?
  This alternative needs a separate recovery and output-commit contract before adoption; main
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
not an arbitrary payload field. The parts on execution, portfolio and turn order further down are
still written as the design.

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
| `portfolio-engine` | Books including accounting-input identities/totals and waiting fees, fee-deadline timers, bounded report staging and reconciliation status | Borrowed booking witness, evidenced fees/cash movements, owned timers, report rows/end, read-only ledger | Position/cash/accounting and reconciliation facts | Uses `orders::Booking`; creates no second fill proof |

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
| Representation and bounds | Reuse `InstrumentSpec`/`TickTable` price sign and grid rules; require valid quantities and configured inclusive price/size bounds. Refuse `DataBounds` or `InvalidShape`: bar open time must precede close, low ≤ open/close ≤ high, bid ≤ ask when both sides exist. Zero bar volume and absent quote sides are valid; an absent side carries `OneSided` |
| Sequence and duplicates | Same generation/sequence and identical contents as the last accepted record is `DuplicateData`, with no cache update or strategy callback. Changed contents at that identity is `DuplicateConflict` and a halt. A lower sequence is `OutOfOrder`, refused with a continuity hold. A higher-than-next sequence is accepted with `Gap`, records the missing range and requests a hold |
| Event-time order | Within a stream, event time cannot decrease even with an increasing sequence (`TimeRegression`, refused with a hold). Equal time with a new sequence is allowed, since trades can share a timestamp. Repeated bar close time is refused as `BarRevisionUnsupported`; corrections need a later explicit design |
| Time bounds | Receive time cannot exceed `now`; event time beyond receive time plus configured skew is refused as `FutureData`. Both request a quality hold. Event time slightly ahead within the skew is accepted with `ClockSkew`, never used as a trusted reference |
| Calendar freshness | During an open quote/trade session, event-time age **at or above** `max_age` is accepted with `Stale` and requests a freshness hold. Outside the session it is `Closed`, not stale; closure alone produces no hold or finding. Bars follow expected closes and grace deadlines below, not wall-time age |

Refused observations never advance the accepted cursor or overwrite the last accepted value.
Duplicates also never refresh its timestamp. The last accepted contents are retained for exact
duplicate comparison; older identities are refused as out of order, not silently deduplicated
from an unbounded history. A new generation is accepted only through an explicit recovery input, which is one complete
baseline record: it passes the checks of any record except its sequence number, and must name a
later generation (`StaleGeneration` otherwise). A record of any other generation is
`OutOfOrder`: it leaves that defect and requests a hold. A subsequent good tick cannot by itself
clear `Gap` or a conflict. Recovery is relative to the declared continuity mode:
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
subscriptions: a strategy gets observations of its instruments, fees and movements of its
accounts, and its own timers and order facts. The registration's `implementation` and `version`
are not compared with the code you compose; the production chain checks only that the pairs are
in tag order, and a registration without a pair silently never runs. Registration order is ascending
strategy tag, fixed in the manifest, so two listeners cannot race for the same limit.

A callback receives a borrowed context: `now`, its tag and immutable parameters; read-only
accepted market data with quality flags and declared continuity mode; its own order facts and risk attribution; and the
account book read view for its permitted scopes. It receives only its own mutable state and
its restricted emitter. It has no clock, storage, network, random generator, other strategy's
state, bank operations or engine proof constructors. Book data can inform a decision without
giving the strategy authority to amend the book or reserve funds.

Inputs are accepted observations, its own timer generation, fee and movement facts after the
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
requests for a hold, and coded notices. A place proposal identifies the client order id, account, instrument, side, quantity,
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
| No borrowing | Book cash per currency minus known waiting-fee amounts and reserved worst-case cash debits must cover this order's debit; do not credit unsettled proceeds of another working order | `CashLimit` |
| Per-order quantity and notional | Quantity and absolute price-times-quantity are at most each applicable cap | `OrderSize` |
| Per-period size | Exact rolling window `(now - window, now]` of previously risk-admitted quantities per instrument and absolute notionals per currency, plus this admission | `PeriodSize` |
| Price collar | Required reference satisfies data's eligibility predicate, independently of continuity mode. Limit price must lie in `[reference - distance, reference + distance]`, with checked arithmetic; absolute distance works for zero or negative prices | `ReferenceUnavailable`, `PriceCollar` |
| Order rate | Count risk admissions in the same explicitly configured rolling-window convention, including modifications | `OrderRate` |
| Exposure | Include filled positions and all outstanding reservations, including pending approval, unsent, unknown and cancel-pending orders; compare the worst case with every applicable cap | `ExposureLimit` |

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
data, fill, fee and movement facts. A proven reduction in a different, freshly marked instrument can still pass: its own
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

Strategy-scoped usage is attributed from the immutable owner of an order and accepted fills;
it is a risk projection, not a second accounting book. Unattributed reconciled holdings count
at account/node/instrument scopes and cannot be claimed by a strategy to gain headroom.
Book positions remain authoritative for account-wide rules. Restoring attribution requires
the same accepted fill history and owner records.

`reduces_exposure` is a computed result, never an intent flag. It is true only if the order
moves an existing position toward zero, cannot cross zero after **any subset** of other
outstanding orders fills, and increases none of the applicable worst-case exposure measures.
For a sell, its quantity must not exceed the lowest positive position remaining after all
other sells; for a buy, it must not exceed the absolute highest negative position after all
other buys. The rule must hold for both the account's position and the strategy's own, whether or not a
strategy rule exists. A strategy can therefore reduce only what its own fills built up: under
reduce-only, reconciled or unattributed holdings cannot be reduced by a strategy.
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
market marks, fills, fees (including waiting fees) and cash movements also refresh exposure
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
for the same instrument, price field and calendar bar interval. It compares, for example,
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
`OperatorRefused` with the command id, the principal's tag, the command and the missing role
(`release_hold_or_halt_cancel` for a reconciliation), and the audit log holds it as a control
decision. Approval decisions need the approve order role, or the activate role for an activation.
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

`execution-engine` wraps the existing `orders::Order`, `OrderEvent`, `CommandOutcome` and
`ExecutionLedger`. It owns ids and transitions, not risk or cash calculations. Add local
`WaitingForApproval` and definitely-unsent disposition transitions in `orders`, keeping the
existing `PendingNew`, `Working`, `PartiallyFilled`, `Filled`, `Cancelled` and `Rejected`
semantics. A pending modification's approval metadata does not replace the live order's
working status. A cancel of a waiting place closes it locally; a cancel of a working order
keeps it working until the venue confirms. Document public enum additions as API changes.

An order is for one instrument on one venue account. A place command carries both, the scope
(venue and account) and the instrument; the order records them from its place and no event
changes them. The staged place command takes them from the order that passed risk. A modify or
cancel names neither and is tied to its order by client order id. A venue adapter takes the
account and the instrument from the place, never from its configuration alone: configuration
may say which ones it serves, and it refuses a place for any other. A fill reaches an order only
if its scope and instrument are the order's; otherwise it is refused and nothing changes.

Deterministic client order and command ids are fixed before staging, included in the turn and
never regenerated for a retry. The execution partition records each command's proposal
revision, execution phase/session, deadline, reservation, delivery state and correlated venue
outcome. Existing `CommandUnknown`, `CommandConfirmed` and `CommandRefused` transitions settle modify/cancel
commands by id, not merely by receiving an uncorrelated status event. Initial place delivery
also keeps its unknown status explicitly in the command table. Venue acceptance of delivery
does not prove acceptance of the order or execution of a fill.
Before a client order id exists, risk keys the reservation by the deterministic intent identity
`(turn_id, intent_index)`. Execution binds that identity to one client order id on its first
waiting/staging transition and emits the binding fact. Approval resumes that same order;
it must not allocate another client order or reservation. A modification has its own intent
and command identity but continues to name the original client order.

`Success` records delivery and awaits order facts; `Refused` records the definitive outcome;
`Unknown` retains reservation, requests a halt and emits a read-only query obligation using
the original command/client order ids. A query result must identify the command and its
observation cutoff. Found orders update through normal lifecycle facts. An authoritative
not-found result permits retry only when the venue contract proves the earlier operation
cannot later appear, or guarantees idempotence for the same command id. Retry needs a new
journalled clearance/disposition using current state, retains the original id and payload,
and respects its original deadline. Otherwise keep it unknown for operator reconciliation.
Never convert timeout to rejection or send a replacement blindly.

Cancels bypass exposure proofs but require ownership/scope validation, stable command identity,
durable commit and an available write-capable port. They are not blocked by trading holds,
approval or stale price data. One unresolved cancel per order is retained; a repeated request
coalesces to its identity, and a definitive cancel refusal allows a later new cancel command.
An expired cancel is recorded and may be replaced by a newly journalled cancel; unknown
outcomes must first be reconciled. A new restrictive hold suppresses unsent place/modify
commands, never silently frees a possibly live reservation.

**Dispatch guard interface.** `node` exposes a pure read-only query over a committed opaque
command, current committed views, sampled send time and the runner's stop latch. It returns
`Eligible` or `NeedsDisposition(code, command_id)`. For place/modify, eligibility requires the
same reservation/proposal and clearance revisions, valid permission/approval, fresh required
references under their calendar rules, open entry interval for the named phase/session,
time strictly before its venue cut-off and unexpired deadline. Any relevant book, risk, data or
permission revision change makes clearance stale, even if it might pass again. It must return
as a new input for risk and controls to recheck; the guard cannot repair or create clearance.
For cancels, check commit, identity, deadline and transport/access availability only.
An ingress/storage stop latch blocks exposure immediately. The runtime checks the guard and
initiates the send without an intervening turn; it alone wraps an eligible committed obligation
in the unforgeable dispatch capability accepted by the orders port. Transport results return
as inputs. The guard writes no state and emits no uncommitted business fact.

**Reconciliation** stages bounded rows of four kinds (open orders, executions of the window
asked for, positions and cash balances) and an end marker for one request/scope/cutoff. The end
marker asserts completeness of each kind separately: execution takes orders and executions, the
books take executions, positions and cash. A kind that was not read, whose read failed or that
left a row out is not complete, and in it a missing row means nothing, not zero. Missing/incomplete
reports keep state unknown.
Compare both directions: unexpected venue orders, missing local working orders, mismatched
quantities/phase/session and unresolved commands all produce findings. Absence from a list alone is not a
cancel; query the order/command and missing executions. Record every row and disposition, and
clear uncertainty only through authoritative correlated facts. Startup reconciles before
releasing its hold. Incremental comparison uses a fixed cursor and pauses activation until
complete; it cannot omit rows to fit a message or output budget.

**Fills** follow exactly one path: `ExecutionLedger::admit`, then, for `Admission::New`,
`NewExecution::apply(&mut order, &mut book)`. `node` supplies a direct booking bridge whose
`FillBook` implementation delegates to `portfolio-engine` and the existing `Book`; the borrowed
witness never enters the bus. Success updates order, ledger and book before publishing an
accounting fact or adjusting risk. Duplicate fills change none of them. Conflicting/too-old
executions halt for reconciliation. Late fills after cancel and overfills retain the existing
`orders` semantics: account in full, report the discrepancy, never clamp a real execution to
a limit. Booking/capacity failure aborts all candidate changes with `NotApplied`.

**Refusals/findings:** reuse `RejectCode`, `Applied`, `LedgerError` and explicitly map them to
`OrderContradiction`, `UnknownOrder`, `DeliveryUnknown`, `CommandExpired`, `StaleClearance`,
`DuplicateConflict`, `ExecutionTooOld`, `Overfill` or the kernel arithmetic/capacity codes.
**Tests:** the existing lifecycle and ledger suites plus approval transitions, partial fills
during modify/cancel, duplicate and late fills, lost send reply, query-not-found uncertainty,
guard denial after every relevant revision change, unchanged retry ids, incomplete reports,
and failure before/after commit with no uncommitted send or double booking.

### Portfolio: accounting and venue truth

`portfolio-engine` owns one existing bounded `portfolio::Book` per configured venue/account
scope, inside the node banks. The book remains the sole owner of FIFO lots, signed quantities,
cash and realized profit. Opening cash and initial holdings are explicit manifest/replayed
accounting inputs, never inferred from an absent report. Initial holdings are adopted through
recorded fills and orders as the current book API requires. Extend `portfolio` for fees and
cash movements in the first model; the current fill-only API does not yet support them.
Corporate actions, multipliers and settlement conventions are not silently approximated.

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
  nothing. It is reported as for any unknown order; a venue's event and a result of sending also
  ask for a halt of the account where they name it.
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
and falls overdue like any fee without a confirmable execution, and no strategy is told of it as
applied. A confirmation made while the order was held still applies its waiting fee, and
reaches no strategy either, as the owner is no longer known. A redelivered fee that was applied is still a duplicate, which the book's own identity
table decides. Set the retention to cover the latest fee a venue may report.

**Client order ids** must not be used again. The partition refuses an id it holds, and cannot
tell that a new order has the id of one that has left.

**One accounting path.** `portfolio` owns typed fee and cash-movement application alongside
its existing fill booking. Extract the fill path's checked cash/currency updates into one
private primitive shared by all three. `portfolio-engine` validates evidence/scope and calls
the book, never calculates a second balance.
The closed Node input vocabulary and versioned journal mappings add:

- `ExecutionFee`: bound venue/account, its own canonical fee id, execution id, currency,
  nonnegative exact fee amount, effective time and bounded evidence reference. A fill's fee
  may be a separate later input; more than one distinct fee may name the same execution.
  Verify the execution association through the execution ledger's read view, in the same scope.
  Beyond its retention horizon, execution can supply a journalled read-only association
  confirmation from retained execution evidence, binding execution, order and scope without
  reapplying a fill or resetting deduplication. No fee-age limit is inferred from ledger retention;
  execution confirms only while it holds the order ([the rule](#reclaiming-closed-orders)).
  The fee never reapplies the fill or changes its quantity, FIFO lots or gross trading profit.
  An unavailable execution commits `FeeWaitingForExecution`, an ordinary outcome described
  below. Delivery order alone is neither a broken invariant nor a reason for a kernel halt.
- `CashMovement`: bound venue/account, canonical movement id, kind (`Deposit`, `Withdrawal`,
  `Interest`, `Dividend`, `Charge`), signed exact amount, currency, effective time and bounded
  evidence reference. Deposits/dividends credit, withdrawals/charges debit; interest may have
  either sign. Zero or a sign inconsistent with the kind is refused. Evidence is a source
  transaction/report reference or an authorized recorded adjustment, never a cash difference
  used as authority. A transfer across accounts requires an evidenced movement in each book;
  it cannot mutate two account books implicitly.

Deduplication keys are `(venue, account, Fee | Movement, own id)`, independent of execution ids
and movement category; changing a deposit into a withdrawal at the same id is a conflict.
Check this table before resolving a fee's execution association, so a duplicate remains a
duplicate even after the execution ledger prunes its fill. Identical repeated fees/movements
commit a duplicate disposition and change no balance or
totals. Different contents at the same identity produce `AccountingConflict` and a halt,
without applying either a second debit or a replacement. `portfolio::Book` retains the accepted
identities and canonical contents in a bounded table, atomically with cash and category totals.
It does not evict entries to admit new ones: exhaustion uses `NotApplied` and requires explicit
halted capacity migration. This avoids applying an old redelivery twice. Snapshot/copy/restore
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
| Waiting or overdue, matching execution becomes booked or retained evidence confirms prior booking | Apply the fee once through the same primitive, set `Applied`, remove its waiting entry and deduction atomically; preserve its canonical identity |
| Waiting, deadline reached with no booked execution | Set `Overdue`; emit `FeeExecutionOverdue` once and request an account-scoped halt through controls; retain the fee and deduction |
| Any retained identity, identical redelivery | `DuplicateAccounting`; no second debit/deduction, new deadline or timer extension |
| Any retained identity, conflicting redelivery | `AccountingConflict`; retain original contents/state and request the existing conflict halt |

The fill-booking bridge applies all matching waiting fees in canonical fee-id order in the
same candidate turn as the fill, before accounting facts reach risk or strategy. A read-only
execution association confirmation uses that same book operation; ledger admission without
successful booking is insufficient. Applied cash/category totals change only through this
path. A failed fill or fee update rolls back the fill, fees, identities and waiting state
together. Startup bounds the maximum matching fees and their output facts by waiting-table
capacity and the turn work/output budget; there is no unbounded scan or deferred free cash.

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
that kernel path. All waiting storage and timer/output slots are reserved at startup.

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
                      - execution_fees + net_cash_movements
net_cash_movements = deposits - withdrawals + interest + dividends - other_charges
net_realized_income = gross_realized_trading_profit - execution_fees
                      + interest + dividends - other_charges
```

Deposits/withdrawals are capital flows, not profit. Fees are separate from gross FIFO profit,
including when their fill still has an open lot, so later delivery changes net income/cash
without rewriting fill history. In these identities deposits, withdrawals, fees, dividends and
charges are nonnegative category totals; interest and net movements are signed. Currency totals
are exact; no implicit FX conversion. `execution_fees` counts applied fees only; waiting fees
remain separately visible and reduce risk-available cash until the atomic application removes
that deduction and posts the real debit. The same amount is never deducted twice.

After successful booking, emit bounded accounting facts for the affected order/instrument and
currency: execution identity, filled quantity/price, resulting position, cash, realized profit
and book revision. Values come from the book, not a duplicate calculation. These facts update
risk's projection before any dependent intent is evaluated. Strategy sees its execution fact
and updated book only after booking succeeds. Reconciliation emits row differences plus a
summary, never a vector of arbitrary length on the bus.
Fee/movement facts additionally carry their own id, kind, execution association when present,
evidence, cash delta, resulting cash/category totals, net income and book revision. Risk sees
every relevant cash change before the next intent; the execution's owning strategy receives
its fee fact and strategies subscribed to the permitted account receive cash-movement facts.
No synthetic fill or invented strategy ownership is needed for an account deposit.
Waiting/overdue fee facts expose identity, evidence, amount/currency, deadline, status, waiting
totals and book revision with zero booked cash delta. Account subscribers and risk receive
them before intents; strategy attribution waits for a verified execution owner.

The venue report is authoritative evidence of external positions and cash; disagreement means
the local book is not reconciled, not that the report should be overwritten with local values.
It also does not authorize an unexplained write to the book. Keep a halt, obtain missing order,
execution, fee or cash-movement history and replay it through the single accounting path.
Cash comparison includes all applied fees and movements at the aligned cutoff. An unresolved
waiting fee effective at or before that cutoff makes accounting history incomplete: report
`ReportUnaligned` until the execution and fee are booked, without treating risk's conservative
deduction as a booked debit. During the fee grace, this condition alone cannot create a
reconciliation halt or release an existing hold; the waiting-fee deadline governs escalation.
Independent report defects and mismatches still follow their normal hold rules. A late fee
can therefore resolve a cash difference through normal accounting and a new comparison,
without a migration. If current accounting cannot represent the difference, require an explicit
halted, versioned accounting migration; do not invent a fill or a cash adjustment. A successful
comparison never mutates balances.

Reuse `Report::Missing`, `Incomplete`, `Complete`, `Reconciliation` and the comparison rules
in `portfolio`. A report session has request id, exact scope, as-of cutoff, revision, bounded
rows and separate completion of positions, cash and execution window. Missing is unknown;
omission means zero **only** in a complete report. Compare both directions, including venue-only
holdings/currencies; reject duplicate rows, inconsistent currency scales and foreign scopes.
Align the report to a captured book/ledger revision at the cutoff, including fee/movement
effective times and completeness of their evidenced input history. A late input effective at
or before that cutoff invalidates the comparison and requires reevaluation, never retroactive
editing of a committed turn. If intervening facts make alignment unprovable, mark
`ReportUnaligned` and request a fresh report; do not compare different times and call the
difference resolved. A reconciled result expires at the configured maximum
report age and its timer requests a hold.

Current `Book::reconcile` builds allocating reports. Extend `portfolio` with a bounded visitor
or resumable comparison cursor, extracting its existing comparison rules once and making the
allocating convenience API collect that same output. Preallocate report rows and the frozen
comparison view; each continuation turn has a bounded row/output count. No second comparison
algorithm in `portfolio-engine`. The snapshot's execution window is not all history: unknown
executions remain foreign, while absent historical ids are not themselves discrepancies.
The existing `ForeignPolicy` hook remains below the engine. Default is `Foreign`; an explicit
`Excluded` or `PreAdopted` decision requires durable scoped evidence recorded as input. The
hook cannot suppress position/cash differences, conflict ids or apply fills outside the ledger.

**Refusals/findings:** map `ApplyError` and `SnapshotError` to scope/currency, arithmetic,
capacity and conflicting-report codes; additionally `ReportMissing`, `ReportIncomplete`,
`ReportUnaligned`, `ReportStale`, `PositionMismatch`, `CashMismatch`, `ForeignExecution`,
`FeeWaitingForExecution` (ordinary disposition), `FeeExecutionOverdue` (account finding),
`AccountingEvidenceMissing`, `AccountingNotEffective`, `AccountingConflict`,
`InvalidCashMovement` and `DuplicateAccounting` (an idempotent disposition).
**Tests:** reuse accounting invariants; test bounded comparison parity with `reconcile`,
missing/incomplete/complete-empty reports, both-direction differences, cutoff races, foreign
policy evidence, report expiry, failed booking rollback and snapshot/replay equivalence.
Add identity tests after partial/late fills and fees, multiple fees per execution, duplicate
and conflicting fees/movements, every movement kind/sign, negative
cash after evidenced debit, exact multi-currency totals, deduplication capacity, late-fee
cutoff invalidation, late fees and duplicates beyond execution retention, and reconciliation
that resolves after the missing cash input arrives.
For waiting fees, test fee-before-fill versus fill-before-fee convergence, multiple fees for
one execution, duplicate/conflicting inputs in waiting/overdue/applied states, no hold merely
for waiting, risk deductions before fill and their atomic replacement on booking, and a
cash-limit breach while waiting. Test just before/at/after the grace deadline, same-time
timer/fill ordering, one account held while another continues, no repeated overdue finding,
late-fill application without automatic hold release, and release only after reconciliation.
Test incomplete comparison during grace without premature escalation, retained association
evidence, full waiting/identity/timer/output capacity, whole-turn rollback, crash before/after
commit, snapshot/copy/restore with the original deadline, and replay with reconnect duplicates.

### Exact turn order and failure propagation

The following phases specialize the Node barriers without changing breadth-first delivery or
the subscriber order. A fill-booking bridge and barrier are direct kernel calls, not arbitrary
callbacks registered by an adapter. Work produced in a phase drains before the next phase.

1. **Admit/reset:** record one input and `now`; reset the working bank. Validate input identity
   and route it to its owner. Data validates and updates its cache; execution applies venue
   facts and books fills with matching waiting fees atomically; portfolio applies evidenced
   fees/cash movements or records waiting fees through the same book and processes report work;
   controls processes authenticated decisions/status;
   the kernel validates timer ownership/generation. Data timers reevaluate calendar status,
   open-session age or expected-bar grace; portfolio timers mark due waiting fees overdue;
   detector timers route only to their registered owner.
2. **Update safety state:** consume accounting/order/data facts into risk reservations and
   valuations/cash availability (deducting all waiting fees), controls detectors and pending
   holds, including account halts for overdue fees. Continuity mode is
   visible independently of reference eligibility. Missing marks restrict the unmarked
   instrument and aggregate as specified above. Detectors compare matching source observations
   or deadline-driven missing values. Publish facts in deterministic bus order.
   A strategy callback for such a fact is deferred until these owning updates finish.
3. **Strategies:** there is no first controls check of session, calendar or approval; controls
   only arms its detectors' timers. Invoke subscribed strategies in fixed order with the
   permission of the node's and their own holds, and current views. Held strategies may update
   their state, request holds/notices and cancel, but cannot obtain exposure authority by
   emitting an intent.
4. **Intent chain:** process intents in emission order. Risk checks/reserves; controls either
   refuses, creates an approval wait, or passes a fresh proof through clearance to execution
   for provisional staging, preserving limit price and execution phase/session in both proofs.
   Controls bounds the command deadline by phase entry and venue cut-off. Execution generates
   stable ids and staged commands; nothing is
   externally deliverable yet. Drain resulting facts, detectors and hold requests. Any newly
   eligible strategy callback again passes phase 3 before it runs; output limits bound this work.
5. **Final controls barrier:** with the ordinary queue drained, apply every pending hold.
   In stage order, revalidate risk classifications/reservations against the final candidate
   state (including cash inputs), then controls rechecks each proposed command, including
   approval, phase/session cut-off and calendar reference eligibility.
   Replace ephemeral proofs; refuse stale/invalid candidates and resolve never-sent state.
   Reservations for other staged commands remain counted during each recheck. Finalization
   facts/detectors drain before output authorization; if they change safety state, repeat
   validation within the turn's bounded work budget. Rejected stages cannot be re-added;
   issuing an unchanged proof does not itself advance a state revision. Failure to stabilize is a
   structural fault, never permission to release an unchecked command. Finalization cannot
   invoke strategy again; `strategy-engine` queues its dispositions for an owned notification
   timer after commit. This avoids an unbounded strategy/finalization loop.
6. **Commit/install/release:** build the complete turn with facts, evidence and only finally
   authorized opaque commands. Append and resolve commit as specified by Node, swap banks,
   acknowledge input, then allow delivery. Rejected/held commands cannot remain accidentally
   authorized in the output list. Dispatch applies the read-only guard immediately before send.

The notification queue belongs to the strategy partition and is written only through
`strategy-engine`'s disposition-recording interface, without invoking user code. Each strategy
has at most one armed notification timer, scheduled for the earliest representable time after
`now`, using the existing kernel timer ordering and burst bound. Each firing delivers one
pending fact in order and rearms if needed. Queue capacity and the timer slot are reserved at
startup; exhaustion or deadline overflow follows the normal fault path. The queue and timer
generation commit together and replay normally, so a failed turn cannot lose a notification.
This is the only deferred callback path; ordinary accepted data and successfully applied
venue/accounting facts run through phases 2–4 in their current turn.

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
settings; this section does not introduce alternatives to them. Validate cross-capacity bounds
for two state banks, reconciliation views, fault reserve and bounded continuation outputs at
startup. Policy sets may deny all activity with zero limits, but cannot remove required checks.
Reference fields and allowed order kinds are closed enums, not expressions evaluated at runtime.
Phase calendars extend the same immutable calendar manifest, not an engine-owned alternative
calendar. Validate expected-bar schedule coverage, comparison-source alignment and phase/cut-off
coverage at startup. Accounting source permissions cannot waive evidence or idempotence.
Validate waiting-fee storage, timer and worst-case matching/expiring fee output budgets together;
reconciliation timeout does not shorten the fee grace for a waiting-only incomplete comparison.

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
- Which evidence schema supports adoption of externally opened positions without their fill
  history? Initially require normal history replay or a separately designed halted migration.
- How should dynamic strategy/detector/configuration changes and richer approval delegation
  work? Initially fixed registrations/roles and validated halted manifest migration, as Node
  specifies. Calendar-based freshness and static finding-only detectors are settled above;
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

Each row is intended for one pull request with fake ports, no adapter implementation. Extend
the Node vocabulary/composition contracts rather than create another bus or state bank.
All engine slices include size, allocation, copy/restore and relevant compile-fail tests;
implementation must add the documented configuration/schema and stable code mappings together.
Each slice adding settings updates the **README configuration reference** with type, meaning,
default/required and an example, and adds CI coverage checking that reference against the schema.
The engine design itself does not depend on unmerged composition code; implementation wiring
slices depend on the corresponding Node vocabulary, composition and timer slices being available.

Slices E1 to E7, E10 and E18 to E20 are on main and listed above.

| Slice | Crates | One-PR result and dependencies |
|---|---|---|
| E8: local order states | `orders` | Waiting approval and definitely-unsent transitions, preserving working modifications and late-fill rules; version/migration note and lifecycle tests |
| E9: execution staging and fills | Create `execution-engine`, `portfolio-engine`; wire `node` bridge | Phase/session-bearing opaque commands and cut-off deadlines, existing ledger/apply/book path and accounting facts; after E5–E8/E19; no external sends |
| E11: bounded reconciliation primitive | `portfolio` | Extract current comparison into bounded cursor/visitor; convenience API parity and no-allocation tests |
| E12: portfolio report lifecycle | `portfolio-engine`, `node` | Bounded report staging, fee/movement-inclusive cutoff alignment, late-input invalidation, expiry, differences and evidence-based foreign policy; after E9/E11/E23 |
| E13: execution recovery | `execution-engine`, `node` | Correlated command outcomes, read-query obligations, order reports and safe unchanged-id retry decision tests; after E9 |
| E14: kill and cancel | `controls-engine`, `execution-engine`, `node` | Committed halt and resumable bounded cancellation sweep, unknown/transport-failure tests; after E13 |
| E15: production chain barriers | `node` | Wire six engines, accounting/quality before detectors/intents, deferred dispositions, finalization fixed point and fault rollback; after E10/E12/E14/E20 and kernel turn slices |
| E16: guarded delivery | `node`, `node-runtime` | Read-only guard rechecks calendar freshness and phase cut-off, committed dispatch capability and stale/reconciled command inputs; after E15 and kernel commit runner, fake orders port only |
| E17: engine replay acceptance | `node`, `node-runtime` tests/benchmarks | After E16: genesis/snapshot traces with unsequenced data, weekend/bar gap, auction cut-off, source divergence, waiting/overdue/late/duplicate fee and movement, unknown aggregate reduction, approval, fill, unknown send and reconciliation; original fee deadlines across crash/restore and full-turn allocation checks |
| E21: fee accounting | `portfolio` | Extend the existing book cash primitive, own-id fee deduplication, execution association, fixed-capacity waiting table with deadlines/status and cash deductions, atomic application on booking, fee/category totals and identity; ordering/duplicate/conflict/capacity/rollback and copy/restore tests; preserve sole fill path |
| E22: cash-movement accounting | `portfolio` | Extend E21's same accounting identity table/path for explicit evidenced movement kinds, exact cash/category totals and replay; deposit/withdrawal/income/charge sign and duplicate/conflict tests |
| E23: accounting input integration | `portfolio-engine`, `execution-engine`, `risk-engine`, `strategy-engine`, `controls-engine`, `node` | After E9/E21/E22: authenticated fee/movement inputs and journal mappings; ordinary waiting admission and conservative risk deduction; fill-triggered atomic fee application and retained association evidence; owned grace timer, one overdue finding/account halt and reconciliation-gated release. Test fee/fill order, duplicates/conflicts, grace boundaries, account isolation, risk before/after booking, late fill without auto-release, report grace, capacity rollback and crash/replay with original deadlines |

The listed tests are requirements
for those implementation slices, not tests claimed to exist or pass for these engines today.

## Proof

This section fixes the design of the proof step: the node and engines running end to end with
no real venue. Like [Engines](#engines), it is a design, not an available API; the crates and
types it names do not exist yet. It adds nothing to the node's rules. It reuses the
[environments](#environments-and-profiles) statement that replay, paper and live differ only in
adapters and configuration, so a backtest is the ordinary node fed by a different data adapter
and a different orders adapter, never a second engine.

Three things are built, each against interfaces that already exist or are named below:

1. a **simulated venue**, an adapter for the orders port, plus the **contract suite** every
   venue adapter must pass;
2. a **backtest runner**: a driver that feeds recorded history through the node and the
   simulated venue and reports the result;
3. two **example strategies**, plain and public.

### Crates and boundaries

| Crate | Owns | Depends on |
|---|---|---|
| `venue-contract` | The contract suite: a harness trait and a set of test functions generic over it. No venue logic. | `orders`, `contracts`, `ids`, `money`, `clock` |
| `sim-venue` | The simulated venue: matching rules, fees, scripted faults. A synchronous state machine plus a thin adapter for `OrdersPort`. No I/O, no async runtime. | `clock`, `contracts`, `ids`, `instruments`, `journal`, `market-data`, `money`, `node`, `node-runtime`, `orders`, `portfolio` |
| `backtest` | Reading recorded history, the deterministic driver, the report. | `node`, `node-runtime`, `journal`, `sim-venue`, the engines it composes and their value crates ([sketch](#crates-and-migration)) |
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

**Port it implements.** `node_runtime::OrdersPort<C>` for commands (`send`, `poll_result`), and
it returns what a venue reports as `node::VenueFact` values (`Order`, `Execution`,
`CommandDelivery`, `ReconciliationRow`/`ReconciliationEnd`, `SessionStatus`), delivered as
external inputs from its own `SourceTag`. It adds no message type and has no access to engine
state. The simulator learns the market only from the same recorded events the node reads
(`Quote`, `Bar`, `Trade`), delivered to it by the driver, never from the node's cache.

**Why a pure core.** `SimVenue` is a synchronous state machine: `on_command(now, command)`,
`on_market(now, event)` and `poll(now)` return facts with the simulated time at which each
becomes visible. The `OrdersPort` adapter only queues those facts. A pure core is testable
without the runner, deterministic by construction, and can sit behind the contract suite's
harness like any other venue.

**How it fills.** The rules are few and written so that a result can be checked by hand:

- *Ticks (quotes).* A buy limit order that is marketable (limit at or above the ask) fills
  immediately at the **ask**, a sell at the **bid**, for at most the quoted size on that side.
  The remainder rests. A resting order is checked against every later quote and fills at that
  quote's price when it has become marketable, never at its own limit, so a favourable gap is
  not lost and a limit is never exceeded. A side with no quote cannot fill. No price improvement
  inside the spread, no queue position and no market impact: they cannot be known from a quote
  stream, and pretending to would only look precise. Trades, when present, are not used to fill:
  only quotes are.
- *Bars.* An order is first eligible at the **next** bar after the one that closed when it was
  placed, so it never trades on information from before it existed. A buy limit fills when the
  bar's low reaches the limit: at the open if the open is at or below the limit, otherwise at
  the limit. A sell is symmetric on the high. The fill size is capped at a configured fraction
  of the bar's volume (`participation`), so large orders partially fill across bars. When
  both an order's limit and a bar's range allow it, the open is used; the simulator makes no
  claim about the order of prices inside a bar.
- *Phases.* An order's execution phase and session (the `ExecutionPhase` of
  [Strategy](#strategy-restricted-deterministic-callbacks)) is honoured: a closing-auction
  order fills only at the session's closing bar's close and never earlier, and only when that
  close satisfies its limit (a buy at or below it, a sell at or above it); otherwise it is
  cancelled at its deadline. A deadline past its time produces the venue's cancel fact.
- *Grids.* The simulator refuses an order that is off the instrument's
  grid with the venue's reject code, using the same `instruments` grids as risk. It cannot hide
  a bug in the node's own rounding.

**Fees.** A configured schedule per instrument class: a fixed amount per unit and/or a
fraction of notional in exact decimal, with a minimum per order. The fee is emitted as its
own evidenced fact with its own id, associated with the execution, as the accounting input
of [Portfolio](#portfolio-accounting-and-venue-truth) expects, not folded into the fill's price.
**Why:** the portfolio engine already keeps fees separate and has a bounded path for a fee that
arrives before or after its fill; the simulator must be able to exercise that path.

**What it produces on purpose.** Faults come from an explicit **script**, a list of
`(match, action)` pairs such as "the third place command" or "any command for this client order
id", evaluated in command order. There is no random fault injection in the first version: a
script is reviewable, and a failing contract test names its trigger. The actions are the
conditions the engines claim to handle:

| Action | What the venue does |
|---|---|
| `Reject(code)` | A definitive refusal at delivery or as an order rejection, with a `RejectCode` |
| `Unknown { applied }` | Returns `CommandOutcome::Unknown`; the simulator records privately whether the command took effect, so a later query can tell the truth |
| `Delay(n)` | Makes a result or fact visible `n` of simulated time later, and reorders it behind later facts |
| `PartialFills(sizes)` | Splits the fill as listed |
| `Duplicate` | Repeats an execution identically, later |
| `Conflict` | Repeats an execution id with different contents |
| `FeeBeforeFill` | Sends the fee fact before its fill |
| `Disconnect` | A `SessionStatus` loss and recovery, with facts lost in between left to a reconciliation answer; the loss halts the node until its hold is released |
| `CancelRace` | The order fills while a cancel is in flight |

**Queries.** Unknown outcomes need a read-only question to the venue. Today the design
names the obligation but no port carries it. Ownership is split in one place, the
[interfaces](#interfaces-the-proof-needs) below: E13 owns the engine side (asking, and taking
the answer as facts); P6 owns the runtime port and the simulator's answers. The
simulator answers a query by command id from its private truth, with the observation cutoff,
and, by script, can answer "not found" while the command is still pending, to test that the
node does not retry on that answer alone.

**Contract suite.** `venue-contract` defines `trait VenueHarness`: start a venue with a given
instrument and market, `send` a command, advance simulated time, `drain` facts, `ask` a query,
and, for fault tests, `script` (a simulator implements it; a real adapter's harness returns
"unsupported" and the test is skipped, with the skip named in the output). Every venue
implementation runs the same functions:

- a place is acknowledged exactly once, a duplicate send of the same command id is not a second
  order (or is refused definitively, whichever the venue's declared behaviour is);
- ids round-trip: client order id and command id are never changed;
- fills never exceed the order's quantity, carry unique execution ids and are attributable to
  one order; they sum to the full quantity only for an order that ends filled (a rejected order
  has none, and a partially filled order that is then cancelled sums to less);
- limit prices are never exceeded and a sell never fills below its limit;
- a cancel of a working order is acknowledged, a cancel racing a fill ends in exactly one of
  the two states and the facts agree;
- a refusal is definitive and leaves nothing working;
- a place for another venue, account or instrument than the venue serves is refused;
- `Unknown` is returned for a lost reply, never `Refused`, and a query then agrees with the
  facts that later arrive;
- reconciliation rows list exactly the open orders and recent executions, with a correct row
  count;
- fact order per order is legal for the `orders` state machine.

**Why a suite and a declared-behaviour record.** Venues differ legitimately (duplicate sends,
retry guarantees, cutoffs). Each implementation publishes a small `Behaviour` value naming
which of these it guarantees; the suite tests the claimed guarantees and the node's recovery
rules rely only on them. This is the "per-venue guarantees" question the
[kernel questions](#open-kernel-questions) leave open, answered with a test rather than a promise.

### The backtest runner

**Inputs.**

1. **Recorded data:** a reader of stored market data yielding `market-data` events in order
   with their source tags, a header naming instruments and sources, and a declared continuity
   mode per source (sequenced or not), as [Data](#data-one-admission-path) requires.
   The first format is one CSV file per event kind with a fixed, documented header, read with
   the maintained `csv` crate, never with split-on-comma code. Everything the reader cannot
   place unambiguously (a missing column, an unparseable price, a time going backwards in a
   sequenced source) is a refusal before the run starts, with the row number.
2. **Configuration:** the node manifest as a real node would have it (engine settings, instrument
   set, calendar, strategy tag and version, account, risk limits and permissions), the simulated
   venue's settings (fees, participation, latency, fault script) and the starting cash. A
   backtest uses the same settings schema as the node; it adds a `[backtest]` table for the
   rest. Limits in the shipped examples are made up.
3. **A strategy:** supplied by the caller's composition root, exactly as for a live node
   (`strategy-engine`'s registration). The runner never names or loads one.

**Determinism.** The same recording, configuration, strategy version and build produce the same
journal, byte for byte. This holds because there is nothing else in the run: time comes from
`SimulatedClock`, the order of inputs from one merge rule, the venue is a pure state machine,
and the node already forbids wall time, ambient randomness and floating point in a turn. The
merge rule: the driver advances simulated time to the earliest of the next recorded event, the
next due timer and the next simulated venue fact; ties go timer first (as
[Timers](#timers-calendars-and-replay) fixes), then venue fact, then data in file order, then by
source tag. The run is not parallel. Every sampled time is the turn's `now`.

**How it reuses the node's replay.** A backtest is a **live-mode run against a simulated clock
that writes a real journal** (an in-memory or file store) through the ordinary `Runner`. It does
not call a second step function and does not re-implement any engine rule. The existing
`Replay` driver is used in two ways: (1) as a self-check, `backtest --verify` replays the
journal the run just wrote, from genesis and from a snapshot, and requires identical outputs
and state (on by default in CI); and (2) as the only way to examine a finished run later.
Replay is unchanged. The backtest differs from replay in what it feeds: replay feeds recorded
*inputs* including recorded venue facts and verifies outputs; a backtest feeds recorded
*market data* and lets the simulated venue generate the venue facts.

**Output.** The journal is the source of truth: it holds every input, order, fill and decision.
`backtest report <journal>` reads only that and writes, to a directory the caller names:

- `orders.csv`: one row per order with its ids, side, limit, quantity, first and last status,
  refusal code if any and the turn that made each change;
- `fills.csv`: one row per execution, with its fee;
- `book.csv`: the position, cash and equity (valued at a reference price from the data engine's
  eligibility rules, with the valuation basis named) after each turn that changed the book;
- `summary.json`: with a schema version: counts of orders by final status and refusals by
  code, filled quantity and notional, total fees, realised and unrealised profit, ending equity,
  maximum drawdown and turnover, all in exact money values, as decimal strings.

The summary has no ratio that needs floating point (no Sharpe figure) in the first version.
**Why:** an inexact figure in an otherwise exact system invites comparisons of
last-digit noise; a user who wants one can compute it from `book.csv`.

### The example strategies

Both are plain textbook strategies, use only integers and the node's fixed-size types, keep a
bounded rolling window in their own state, trade one instrument and are long or flat (never
short), so they show the interfaces and not an edge. Neither is tuned and nothing in them comes
from any user's strategy; parameters are round made-up numbers in an `examples/` configuration.
They pass the strategy contract suite of [Strategy](#strategy-restricted-deterministic-callbacks)
(copy/restore equivalence, full capacity, no allocation) like any deployment's strategy.

**Candidates.** The maintainer agreed on 9 December 2026 to two simple public examples, A1 and
B1; A2 and B2 stay here as alternatives that are not built (see [decisions](#maintainer-decisions)):

| | Strategy | Why |
|---|---|---|
| Bars | **A1: moving-average crossover.** Buy when the mean of the last `fast` closes rises above the mean of the last `slow`, exit when it falls below. Compared by cross-multiplying sums, so no division. *(recommended)* | The most familiar textbook rule; uses closed bars, one timer-free callback and a bounded window, and its trades are easy to check by hand. |
| Bars | A2: channel breakout. Buy a close above the highest high of the last `n` bars, exit below the lowest low of the last `m`. | Equally standard; shows a different state shape (two extremes) and trades less often. |
| Ticks at the quote | **B1: mean reversion on the quote midpoint.** Keep the mean of the last `n` midpoints; buy when the ask is more than `k` ticks below it, exit when the bid is at or above it. *(recommended)* | Shows quote-driven decisions and a marketable limit at the quoted price, exercising partial fills against quoted size and the use of the bid and ask separately. |
| Ticks at the quote | B2: top-of-book imbalance. Buy when bid size exceeds ask size by a ratio for `n` consecutive quotes; exit when it reverses. | A standard microstructure signal; its use of quote sizes exercises partial fills harder, but its meaning is easier to over-read. |

Both recommended strategies place **limit** orders at the quote they act on, as the first
implementation supports only limit orders, with a deadline of a few seconds.

### Interfaces the proof needs

The Node and Engines sections already carry nearly everything. Four additions are named, each
the smallest that closes a gap; none is a new bus or state bank.

1. **A read-only query port** in `node-runtime` (`VenueQueries`: `ask(Query)` and `poll_answer`),
   with `Query` closed to *order by command id* and *open orders and recent executions since a
   cutoff*, and answers returned as the existing `VenueFact::Order`, `ReconciliationRow` and
   `ReconciliationEnd`, carrying the command id and observation cutoff
   [Execution](#execution-lifecycle-and-dispatch) requires. Today the obligation exists without
   a way to ask. E13 owns the engine side: it asks and takes the answer as facts. P6 owns the
   port and the simulator's answers, so P6 is blocked by E13 and the proof's venue-query
   tests come after it. The engine replay acceptance (E17) proves recovery on recorded
   facts and needs no port.
2. **A fact source with a timed queue**, `TimedFacts`, in `sim-venue`, and a driver-side
   implementation of `Arrivals` in `backtest`, both ordinary adapters of existing traits.
   No `node-runtime` change: `Arrivals::poll_input` returns `Pending` until the driver advances
   the simulated clock.
3. **A `Behaviour` record** in `venue-contract`, the declared guarantees of a venue (duplicate
   send handling, whether "not found" proves absence, cutoffs). The execution engine's retry
   decision reads it only through a configuration value copied into the manifest; no engine
   reads a live adapter, so replay does not depend on one. This is the one place the proof adds
   a setting to an engine, and slice P6a owns it.
4. **A stable fee fact input** for the simulator to send, if E21/E23 do not already export
   one; the proof slices wait for that rather than introduce a second.

No change to the journal format, the message size budget or the turn is needed.

### Proof slices

Each row is one pull request. `Blocked by` names slices of this table or of the
[Engine](#engine-implementation-slices) table; `Touches`
names crates. An `N` name is a part of the node ([its table](#implementation-slices)).

| Slice | Result | Blocked by | Touches |
|---|---|---|---|
| P1: contract harness | `VenueHarness`, `Behaviour` and the first contract functions (ids, fills sum, limit price, cancel, refusal) run against a minimal in-memory fake; the fake is deleted when P3 lands | N14 | `venue-contract` (new) |
| P2: simulated fills | `SimVenue` core: quote and bar fill rules, partial fills, phases and deadline; table-driven hand-checked fixtures | P1 | `sim-venue` (new) |
| P3: orders-port adapter | `OrdersPort` adapter and fact queue; the suite of P1 passes against it | P2, N21 | `sim-venue` |
| P4: fees | Fee schedule and fee facts incl. fee-before-fill ordering | P3, E21 | `sim-venue` |
| P5: scripted faults | The script and actions table, with a contract test per action | P3 | `sim-venue`, `venue-contract` |
| P6: query port | `VenueQueries`, the simulator's answers, and the unknown-outcome and reconciliation contract tests | P5, E13 | `node-runtime`, `sim-venue`, `venue-contract` |
| P6a: declared-behaviour setting | The engine setting that carries the declared `Behaviour` values the retry decision relies on, written into the manifest, with the replay test that the decision reads only the setting; migration note in the README | P1, E13 | `execution-engine`, `node` |
| P7: data reader | CSV reader, recording header, refusals with row numbers, made-up fixtures | E1 | `backtest` (new) |
| P8: driver | The merge rule, simulated clock, `Arrivals` for recorded data, a run that writes a journal over a made-up recording with a test strategy | P3, P7, N16, E15 | `backtest` |
| P9: self-check | `--verify` replays the written journal from genesis and from a snapshot; byte-identical repeat-run test | P8, N15 | `backtest` |
| P10: report | `orders.csv`, `fills.csv`, `book.csv`, `summary.json` with schema and hand-checked expectations | P8, E12 | `backtest` |
| P11: bar example | The chosen bar strategy, its configuration example and an end-to-end run with expected output | P10, E3 | `example-strategies` (new) |
| P12: tick example | The chosen quote strategy, likewise; end-to-end run exercising a partial fill | P11 | `example-strategies` |
| P13: proof acceptance | A run per example over made-up data, the venue contract suite, the engine replay acceptance (E17) traces with fault scripts, and the README quick start | P6, P6a, P9, P12, E17 | `backtest`, docs |

README configuration documentation for every setting and the migration notes for the query
port are part of the slice that adds them.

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
   only.
8. The simulator's default settings (participation, latency, fee schedule): made-up round
   numbers in the examples, with no default in the library: the settings are required.
9. Whether the simulator fills closing-auction orders on bars (default: at the closing bar's
   close only when that close satisfies the limit, otherwise cancelled at the deadline) or
   refuses them until a better rule exists.

### Open questions

- What latency model is honest enough? The first version uses a fixed, configured delay between
  a send and its first fact; a distribution would need a deterministic generator (decision 4).
- How should multi-instrument backtests order simultaneous events from different sources? The
  tie rule (source tag order) is arbitrary but fixed; the manifest records it. Whether a
  user can supply a different rule is not decided.
- Should the simulator model margin, short selling and borrowing? Initially no: the engines
  do not yet support them (see [open engine questions](#open-engine-questions)).
- Which real-venue behaviours (declared in `Behaviour`) are common enough to name before the
  first real adapter exists? Only those the first adapter needs are added.

The tests of this design are requirements for the
slices above, not tests claimed to exist.

## Adapters

This section fixes the design of the adapters step: the code that connects the node's ports
(see [Ports and adapters](#ports-and-adapters)) to real services. Like [Engines](#engines) and
[Proof](#proof), it is a design, not an available API; the crates and types it names do not
exist yet, and nothing here changes released code or a storage schema.

Two rules shape everything below.

1. **An adapter implements a port that already exists, or one the [Proof](#interfaces-the-proof-needs)
   names.** This step adds no message type, no bus and no engine setting. An adapter that
   needs one is a design error to be raised, not worked around.
2. **An adapter holds no decision.** Whether an order may go out, whether a fill is real, whether
   a hold may be released are decided by the engines from journalled facts. An adapter
   translates, authenticates, bounds and reports failure; it never retries a mutating call
   on its own authority and never turns an unknown outcome into a known one.

### The adapters and their ports

| Adapter | Port it implements | Direction | Crate (new) |
|---|---|---|---|
| Broker data client | `Arrivals` source of `Bar`, `Quote`, `Trade` inputs | in | `connector-client` |
| Broker orders client | `OrdersPort` and the `VenueQueries` port of the proof | out, with an answer | `connector-client` |
| Connector link: facts back | `Inbound` of the node bridge (inbox admission), over a message broker | in | `facts-nats` |
| Connector link: liveness | the existing `session` crate's session, mapped to `SessionStatus` | in | `connector-client` |
| Postgres store | the journal ports (existing `journal-postgres`); read-side projections | out and in | `journal-postgres`, `projections-postgres` |
| Notifier | a destination of the journal's delivery projection | out | `notify-http` |
| Approval | an `Inbound` publisher of authenticated approval inputs | in | `approval-http` |
| Audit log | a projection of the journal; no port of its own | out | `projections-postgres` |
| Closing-price source | `Arrivals` source of daily `Bar` inputs under its own source tag | in | `closes-file` |

Shared wire types of the connector's two HTTP interfaces live in `connector-wire`, which has no
I/O, so a connector and its clients cannot drift apart. `connector-client` depends on
`connector-wire`, `node`, `node-runtime` and the other crates in the
[sketch](#crates-and-migration); none of the new crates is a dependency of `node` or an engine,
and the dependency-policy file classifies each as an adapter crate.

**Why a connector at all.** A broker's gateway is a long-lived, stateful, often interactive
program with its own login, pacing and session rules. Keeping its connection in a separate
process means a node restart does not log in again, a replay never touches a broker, and the
node's crates carry no broker SDK. The node speaks a small, versioned interface of its own
(`connector-wire`); a different broker means a different connector behind the same interface.

### Broker data client

**Port.** An `Arrivals` source. It asks the connector's data interface (daily or intraday bars,
contract details and trading hours) and turns each answer into the data port's records: the
`market-data` value, instrument revision and stream metadata of
[Data](#data-one-admission-path), under a configured source tag bound by the ingress handle.
The broker's contract details are not trusted as instrument definitions: they are compared with
the preloaded `InstrumentSet`, and a difference is reported as a coded fault, never applied.

**Continuity.** The connector answers requests; it does not stream with sequence numbers. The
client therefore declares the stream `IngressCounter` and assigns the counter before enqueueing,
and a request that fails or is refused leaves a gap that the node's expected-bar schedule turns
into a `MissingExpectedBar` finding, as designed. The adapter never fabricates, repeats or
interpolates a bar.

**Failure.** Reads are idempotent, so a failed read is retried by the client with bounded,
jittered backoff inside a configured deadline; the answer `busy` (the connector's pacing wait)
carries the time to wait and is honoured, not retried early. When the deadline passes the
client reports one coded fault for the stream and stops asking until the next scheduled
request. No read result is delivered to the node unless it passes the connector's own
validation and the data engine's validators; a bad record is a refusal in the journal, not a
log line.

**Configuration.** The `data_client` settings are in the
[`connector-client`](../rust/crates/connector-client/config-schema.json) schema; how the client
authenticates is under [Security](#security-of-each-link).

**Contract tests.** Against a fake connector built from `connector-wire`: a bar round trip with
exact decimals (never floats), a `busy` answer honoured, a timeout reported as one fault, a
malformed or extra-field answer refused, a contract-detail mismatch refused, and a restart that
resumes the schedule without replaying old answers as new.

### Broker orders client

**Port.** `OrdersPort` (`send`, `poll_result`) and `VenueQueries` (`ask`, `poll_answer`). A
`send` carries a `Dispatch` whose command and client order ids were fixed before staging;
the client forwards them unchanged as the connector's idempotency key and as the broker's
order reference. A place names the account and the instrument the connector acts on, taken from
the command and never from configuration alone; a modify or cancel is tied to that order by the
client order id.

**Result mapping.** This is the unknown-outcome rule, and the only place it is decided:

| What the client saw | `Transport` | Why |
|---|---|---|
| Nothing left the process (connect refused before any byte, local validation, closed circuit) | `NotSent(code)` | provably unsent; reservation may be released |
| The connector answered "accepted for delivery" | `Called(Confirmed)` | delivery only: acceptance of the order comes back as a fact |
| The connector answered a definite refusal (a 4xx with a stable code, before any broker call) | `Called(Refused(code))` | definite, correlated by command id |
| Timeout, connection reset after the request was written, an unparseable or 5xx answer, an answer for another command id | `Called(Unknown)` | the call may have happened; only a query or a fact settles it |

The client sets a deadline per call (`orders_client.send_timeout`) and never lets a call run
without one, because a hung call would otherwise hold the single dispatch path. A command
whose result has not returned by its own deadline is the dispatcher's problem, not the
client's: the dispatcher's committed `Unknown` is what execution recovers from.

**No retry of a send.** A timed-out `send` is never repeated by the client. The execution engine
decides, from the venue's declared `Behaviour` (the proof's setting), whether an unchanged-id
resend is safe; the client's job is to make a resend with the same ids *safe to attempt* by
passing the command id as an idempotency key that the connector must honour (see the connector
contract below). **Why:** two layers that both retry cannot be reasoned about, and the engine
is the one that holds the reservation and the record.

**Queries.** `ask` is read-only, idempotent and retried like a data read. Its two forms (order
by command id; a report of open orders, executions since a cutoff, positions and cash) return
`VenueFact::Order`, `ReconciliationRow` and `ReconciliationEnd` carrying the observation cutoff.
The end of a report states [completeness for each kind](#execution-lifecycle-and-dispatch). "Not found" is
reported as absence proof only when the connector declares in its `Behaviour` that its lookup
sees every order it ever accepted; otherwise it is reported as "not seen", which execution
treats as unknown.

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

**The connector's contract (what the connector must do).** These are requirements a connector
must meet to be used with the client; the venue contract suite checks them against the client
and a fake connector, and a connector author can run the same checks:

- a write is idempotent on the command id: a second call with the same id and body returns the
  first answer; the same id with a different body is refused (`conflict`), never executed;
- a write call returns only after the connector has durably recorded the command (so a
  connector crash cannot lose a command it acknowledged), or answers `unknown`;
- the connector never changes an order unless it was started with read-write access
  (`venue-access`): in read-only mode its write routes do not exist.

**Configuration.** The `orders_client` settings are in the
[`connector-client`](../rust/crates/connector-client/config-schema.json) schema. The expected
access is checked against what the connector reports at start-up and refused on mismatch; the
venue's declared `Behaviour` is copied into the manifest as the proof's setting.

**Contract tests.** The venue contract suite of the proof (ids, fill sums, limit price, cancel,
refusal, unknown-outcome and reconciliation) run against `connector-client` talking to an
in-process fake connector; plus the mapping table above as a table-driven test of every
transport event, a write attempted against a read-only connector refused at start-up, an
idempotent resend returning the first answer, and a conflicting body refused.

### The connector link: facts and liveness

The connector is a separate process (see [The venue link in the slow
profile](#the-venue-link-in-the-slow-profile)). Three paths run between it and the node:

1. **Commands and questions: HTTP,** by the clients above.
2. **Facts: a message broker.** Acknowledgements, fills, cancellations, fees and session
   changes are published by the connector as `contracts` envelopes and consumed by `facts-nats`,
   which implements `Inbound` for the node bridge. The transport identity is bound to the
   authenticated publisher, so the source tag is never read from the payload. A delivery is
   acknowledged to the broker only after the journal has committed it (the bridge's rule), and a
   redelivery returns the original turn's result. A message that cannot be decoded is parked and
   committed as a fault, never dropped or acknowledged unseen.
3. **Liveness: the existing `session` crate,** over its Unix-socket transport when the
   connector is on the same host, mapped to `SessionStatus` facts. A lost session halts the node
   until a reconciliation agrees and an operator releases the hold ([holds](#controls-permission-procedure-and-evidence));
   it is not itself a reason to resend or cancel.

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

**Configuration.** The `facts` settings are in the
[`facts-nats`](../rust/crates/facts-nats/config-schema.json) schema and the `session` settings
in the [`connector-client`](../rust/crates/connector-client/config-schema.json) schema. A
publisher that is not listed is parked.

**Contract tests.** The `Inbound` contract of the bridge against `facts-nats` with an
in-process test broker: redelivery after a crash between commit and acknowledgement, an
unauthenticated or unknown publisher parked, a malformed envelope parked, and a reordered pair
handled by the node's own rules; liveness: lost and restored sessions produce the right facts.

### Postgres store and projections

The journal's durable storage is the existing `journal-postgres` (append and read, exclusive
writer, snapshots, the transactional inbox receipt and the delivery projection). This step adds
no write path to it.

**Read-side projections** (`projections-postgres`): tables of current positions, working
orders, executions, fees and holds for people and tools to query. **Why separate:** the journal
is the single authority; a projection is a *derived, rebuildable* read model that a human or a
report reads, never something an engine reads back. The projector tails committed records by
position, applies each in one transaction together with its own progress cursor, and can be
dropped and rebuilt from the journal at any time. If it falls behind or fails the node is
unaffected and the lag is a metric. Nothing reads a projection to make a trading decision.

**Failure.** A projector crash resumes from its stored cursor; applying a record twice is
harmless because every row is keyed by the record's stream position. A schema it does not
recognise stops the projector with a coded error rather than skipping records.

**Configuration.** The projector's settings are in the
[`projections-postgres`](../rust/crates/projections-postgres/config-schema.json) schema. The
store's connection secret is read from a file or the process environment, never printed. A turn
is never split, so a turn with more records than a batch is applied alone in its own
transaction.

**Migrations** are explicit, versioned and applied by a separate command run by an owner role;
the node's role cannot alter schema. The node refuses to start against a schema version it does
not recognise. **Contract tests:** run against a real Postgres in CI: rebuild equals
incremental, crash between apply and cursor, duplicate record, unknown schema version,
role without schema rights refused.

### Notifier and approval ports

**Notices (out).** A notice is a committed output (severity, stable code, scope, correlation
ids). It is delivered by the existing delivery projection to a *destination*; `notify-http` is
one: it posts one JSON document per notice to a configured URL. The notice's stable id makes
delivery at-least-once and safe to repeat; the receiver deduplicates by that id. The node
never waits for a notice: a failing destination delays only its own delivery progress and
raises its own lag metric. The payload carries codes and ids only, no venue text, account
numbers, quantities or prices beyond what the notice's definition lists.

**Approvals (in).** `approval-http` is a small endpoint that authenticates an operator,
turns one request into an approval envelope (decision, request id, scope, principal tag,
expiry) and publishes it to the facts broker under its own authenticated publisher identity.
It then reaches the node by the same `Inbound` path as a fact, so the inbox gives it
exactly-once admission and controls decides validity against current state. The endpoint
holds no approval state and decides nothing: it cannot approve a stale, expired or already
decided request, because controls refuses those. **Why through the bridge:** a second input
path with its own deduplication would be a second place where an approval could be applied
twice.

**Failure.** An unreachable endpoint means approvals do not arrive and waiting orders expire
by their own deadline; nothing is released by default. An accepted request that cannot be
published is answered with an error, never "ok".

**Configuration.** The `notify` settings are in the
[`notify-http`](../rust/crates/notify-http/config-schema.json) schema and the `approval`
settings in the [`approval-http`](../rust/crates/approval-http/config-schema.json) schema. The
node's `controls.principals` still decides an approver's rights.

**Contract tests.** Notices: stable id on repeat, destination failure not stalling the turn,
payload field allow-list. Approvals: unauthenticated, expired, replayed and wrong-scope
requests refused, a duplicate admitted once, a request for another principal's scope refused.

### Audit log

**What it is.** An append-only, ordered record of every control-relevant event for review:
approvals and their dispositions, hold changes and releases, operator commands, mandatory
control findings, configuration manifests and notice sends, each with principal, time, scope
and causal ids.

**Why a projection, not a second writer.** The journal already records every input and output
in order. A second log written beside it could disagree with it and could succeed when the
journal failed. The audit log is therefore derived from the journal by the same projector as
above, restricted to a fixed list of record kinds, and stored in its own table with a hash
chain: each row stores the hash of the previous row and of its own content. **What this gives:**
a reader can detect an edited, removed or reordered row. **What it does not give:** protection
against someone who can rewrite the whole table; for that the chain head can be exported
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

**What the composition owes.** Whenever `audit.enabled` is set it starts the monitor, merges it
into the node's arrivals, subscribes controls to venue inputs, passes each
`node::audit_log_health` reading to `ControlsState::audit_log`, and releases the startup hold
only after the monitor's first healthy reading. Without this nothing places the hold.

**Configuration.** `audit.enabled` (`false`), `audit.kinds` (the fixed default list; narrowing
it is refused), `audit.export_head` (a destination or none; none by default),
`audit.max_lag` (positive; required
when the audit log is enabled).

**Contract tests.** Rebuild yields identical hashes; a changed, removed or swapped row is
found; a record kind outside the list never appears; the log of a replayed run equals the live
log; a stopped projection, a failed chain check and a lag beyond `audit.max_lag` each place a
hold through controls, and the hold clears only when the cause does.

### Closing-price source

**Port.** An `Arrivals` source of daily `Bar` inputs under its **own** source tag, so the
cross-source detector (E20) can compare it with the broker's bar of the same instrument and
day. **The source is reference-only:** its bars are never eligible for valuation, risk or order
pricing, only for that comparison. The first adapter, `closes-file`, reads a file of daily closes (instrument, date, close,
optionally volume) at a configured path, which any provider's export or a scheduled download can
produce. **Why a file first:** it needs no provider-specific code, no credentials in the core
and no network from the node, and it is replayable. A provider-specific adapter is a user's
adapter behind the same port.

**Failure.** A missing, unreadable or unparseable file is a coded fault for the stream, not an
empty answer; a row that fails a validator is refused with its row number. A missing close at
its grace deadline is `SourceMissing` from the data engine and a hold from controls, exactly as
for any other source. The adapter never copies a close from another source and never
back-fills.

**Configuration.** `closes.path`, `closes.source_tag`, `closes.instruments` (symbol →
instrument), `closes.field` (`close`), `closes.poll_interval` (positive), `closes.max_rows`
(positive). All required except the interval's default (60 s).

**Contract tests.** A made-up file read to exact decimals; a duplicate day with the same value
admitted once, with a different value refused as a conflict; a row for an unknown instrument
refused; a file replaced mid-read not half-read (read-then-validate whole file); a divergence
beyond the threshold and a missing close reaching the E20 findings in a replay; a run in which
only this source has a bar shows valuation, risk and order pricing refusing it and using none of
its values.

### Security of each link

| Link | Who may call | Secrets (held outside the core) | What a failure reveals |
|---|---|---|---|
| Node → connector, reads | the node's client credential | a token or client certificate from a file path in the configuration | a status and stable code; no broker text, no account ids |
| Node → connector, writes | the same, **and** only when the connector runs read-write | the same | the same; a read-only connector has no write routes (404, not a refusal) |
| Connector → message broker | a publisher identity per connector | broker credential from a file path | a broker error is logged with a code, not the payload |
| Message broker → node | transport identity bound to a configured source tag | consumer credential from a file path | an unknown publisher is parked with the tag only |
| Operator → approval endpoint | a configured credential; requests are signed and carry an expiry and a nonce | verification keys from a file path | `unauthorised` for every cause: no hint which part failed |
| Node → Postgres | the node's own database role, without schema rights | connection secret from a file path or the process environment | statement errors carry a code; the connection string is never printed |
| Node → notifier | the destination's own scheme | a token from a file path | a status code; payloads hold codes and ids only |

Common rules: loopback or a Unix socket by default; any other address needs TLS, and the
configuration refuses a non-loopback plaintext endpoint at start-up. A credential comparison is
constant-time. Secrets are read once at start from a file whose mode the process checks, are
never part of the journal, a manifest, a log line or an error, and configuration printing
masks them. Decoders refuse unknown fields; sizes and counts are bounded before allocation.
The wire types carry no float anywhere an amount or a price could be. Adapters never log a
payload; they log codes and ids.

### First contents of the new crates

**`connector-wire`** holds the types of the two connector interfaces and nothing else: the
execution interface (positions, account, open orders, executions, order lookup, errors) and the
data interface (bar request and answer, contract details, trading hours). Amounts, prices and
quantities are exact decimals, never floats; decoders refuse unknown fields; the path carries a
version. It has golden fixtures of made-up data.

**`ibkr-mapping`** holds the pure mapping of broker records to those wire types (decimals read
from the broker's float fields, account amounts through `money`), the pacing state machine for
historical-data limits, the conversion of trading-hours text to typed sessions, and the
history-request window computation. It performs no I/O and takes time as an input. Its tests use
made-up records.

Code that exists outside this repository is published only on the maintainer's explicit go
(decision 1), file by file, after each file is checked for anything that names a deployment
and with made-up fixtures. The slices that would hold it are marked **go**. The core never gains
a dependency on code outside it. A user without a broker connector can still run everything but
live trading, by the proof's simulated venue.

### Implementation slices

Each row is intended for one pull request. `Blocked by` names slices here or in the
[Engine](#engine-implementation-slices) and [Proof](#proof-slices) tables; `Touches` names
crates. An `N` name is a part of the node ([its table](#implementation-slices)). Slices marked
**go** need the maintainer's go before code from outside this repository is published.
Each slice adding a setting updates the README configuration reference and the check on it.

| Slice | Result | Blocked by | Touches |
|---|---|---|---|
| A1: connector wire types (**go**) | The two interfaces' types with exact decimals, `deny_unknown_fields`, version path, made-up golden fixtures | decision 1 | `connector-wire` (new) |
| A2: broker mapping (**go**) | Pure mapping, pacing, hours and window code with made-up fixtures | A1 | `ibkr-mapping` (new) |
| A3: orders client | `OrdersPort` over HTTP, auth, the result mapping table, the fake connector | A1, N21 | `connector-client` (new) |
| A4: query client | `VenueQueries` and the absence-proof rule from `Behaviour` | A3, P6 | `connector-client` |
| A5: venue contract run | The proof's suite against A3/A4 with the fake connector; the connector contract tests | A4, P6a | `connector-client`, `venue-contract` |
| A6: data client | `Arrivals` source of bars, pacing-aware, `IngressCounter` | A1, E1 | `connector-client` |
| A7: facts consumer | `Inbound` over the message broker, publisher binding, parking | A1, N20 | `facts-nats` (new) |
| A8: liveness | `session` to `SessionStatus` mapping | A3, E13 | `connector-client` |
| A9: projections | Read-side tables and the rebuildable projector | N19 | `projections-postgres` (new) |
| A10: audit log | Chained audit table from the projector, verify command | A9 | `projections-postgres` |
| A11: notifier | `notify-http` destination, stable ids, allow-list payload | N19 | `notify-http` (new) |
| A12: approval endpoint | Authenticated, signed, expiring request to approval envelope | N20, E10 | `approval-http` (new) |
| A13: closing prices | `closes-file` source and the divergence replay test | E1, E20 | `closes-file` (new) |
| A14: gateway and connector (**go**) | SDK-based source and router, if decision 2 says so | A2, A5 | `ibkr-gateway`, `ibkr-connector` (new) |
| A15: adapters acceptance | One end-to-end run with the fake connector, a test broker and Postgres: send, unknown, query, fact, approval, notice, audit | A5, A7, A10, A11, A12, A13 | tests, docs |

### Maintainer decisions

These are the maintainer's; each has a default so work can start.

1. Whether any code from outside this repository is published, and which (default: only the pure
   modules of A1 and A2, file by file after a check and with made-up fixtures; publishing needs
   the explicit go).
2. Whether the SDK-based gateway source and the connector's routes are in scope too (default:
   not now, so A14 stays unscheduled).
3. The broker for the first adapter set (default: IBKR, see [Not built yet](#not-built-yet)).
4. The credential scheme for the connector links: a bearer token over loopback or a Unix socket
   (default), or mutual TLS across hosts.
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
  an accounting input (E23), and this design adds no adapter for it yet.

The tests listed are requirements
for the slices above, not tests claimed to exist.

## The data port

There is one way for market data to come in: the data port delivers typed events (bar, quote,
trade, instrument). Validators run at the door, and the cache is what strategies read. No engine
queries a database or a venue for market data.

## The venue link in the slow profile

The connector is a separate process that holds the venue connection.

- Commands and questions go to the connector over HTTP, and its write routes authenticate the
  caller.
- Facts (acknowledgements, fills, cancellations) come back over a message broker.
- The session between the two (the `session` crate) carries liveness only.

## Order of work

The base types came first, then the node, the engines, the proof and the adapters.

### What exists today

Every crate below is on main. `money`, `session` and `session-uds` are released in v0.1.0; the
rest is unreleased. Each is in `rust/crates/<name>`, and the test paths are relative to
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
| `notify-http` | notices posted to a URL | `notify-http/tests/post.rs` |
| `approval-http` | signed operator approvals over HTTP | `approval-http/tests/endpoint.rs` |

**Proof**

| Crate | What it does | A test that holds it |
|---|---|---|
| `venue-contract` | the suite every venue adapter must pass | `venue-contract/tests/fake_venue.rs` |
| `sim-venue` | a simulated venue | `sim-venue/tests/fills.rs` |
| `backtest` | runs recorded history through a node | `backtest/tests/run.rs` |
| `example-strategies` | two textbook strategies and a backtest tool | `example-strategies/tests/strategy.rs` |

## Base types

These choices are fixed before any of them is implemented, so that the crates cannot each decide
differently. **None of these changes is in the code yet.** v0.1.0 contains `money`, `session` and
`session-uds` only, so each migration note is about those three; `contracts`, `orders` and
`portfolio` have no release, and their changes are noted for people who build from `main`.

Where the new and changed crates sit (an arrow points at a dependency):

```mermaid
flowchart LR
  market-data --> ids & money & clock
  instruments --> ids & money
  orders --> contracts & ids & money & clock
  contracts --> ids
  session --> clock
  session-uds --> session & clock
  portfolio --> orders & contracts & ids & money
```

`portfolio ─▶ orders` is the edge by which `Book::apply` accepts the `NewExecution` that the
execution ledger in `orders` builds. A small crate below both could not hold that type: its
constructor would have to be public for the ledger to call it from `orders`, and then any crate
could build one and skip the duplicate check. Keeping the type beside the ledger lets the compiler
enforce the check. The cost is that `portfolio` depends on `orders`, as it already does on `main`.

### Ids

**Choice.** A new crate `ids`, below `contracts`. Each kind of id is its own type over the same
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
| `VenueOrderId` (new) | venue | 64 | the same bound as `ExecutionId` |
| `FeeId` (new) | the venue, or whoever reports the fee | 64 | the same bound as `ExecutionId` |
| `MovementId` (new) | the venue, or whoever reports the movement | 64 | the same bound as `ExecutionId` |
| `EvidenceId` (new) | the venue, or whoever reports the record | 64 | the same bound as `ExecutionId` |
| `AccountId` | venue | 32 | this project's bound: no documented maximum was found |
| `InstrumentId` | venue or program | 32 | an OCC option symbol is 21 characters and an ISIN 12 |
| `VenueId` | program | 32 | this project's bound; an ISO 10383 market code is 4 |
| `ClientOrderId`, `CommandId` | program | 36 | a UUID as text; Binance's [FIX API](https://developers.binance.com/docs/binance-spot-api-docs/fix-api) takes at most 36 |

`StrategyTag` is the registration number of a strategy in the manifest. It is defined in the `ids`
crate so that every engine names the same type. `PrincipalTag`, the tag of an authenticated
principal, is defined there too, and `node` re-exports it.

Some venues take less than 36 for a client order id (CME takes 20). An adapter states its venue's
limit, and a node whose id generator can exceed it refuses to start.

An id that does not fit is **refused with a typed error**, `InvalidId` (`Empty`,
`TooLong { len, max }`, `BadCharacter`). It is never truncated or hashed: two executions that
share a prefix must not become one. An adapter that receives such an id reports it and asks for a
hold.

A venue symbol with spaces (a padded OCC symbol, say) is not a valid `InstrumentId`; the adapter
keeps the mapping between the venue's spelling and the id.

**On the wire** an id stays a JSON string with the same field names, so the envelope reads as it
does today. Reading an over-long one fails the decode. `EventId`, `Source` and `Subject` are not
on the order path and stay owned strings in `contracts`.

**Migration.** v0.1.0: none. `session::CompId` is unchanged; it is not on the order path. From
`main`: the order ids shrink from 256 bytes to the capacities above and become `Copy`;
`contracts` re-exports them, and `portfolio::InstrumentId` moves to `ids`. The `order.*` events
have never been in a release, so they stay at version 1.

### Price, quantity and notional

**Choice.** On the order path `Price`, `Quantity` and `Size` are `i64` counts of 10⁻⁹ (nine
decimal places), in `money`.

| Type | Holds | Range |
|---|---|---|
| `Price` | a price; may be zero or negative where the instrument allows | ±9 223 372 036.854775807 |
| `Quantity` | an order or fill amount, always above zero | up to 9 223 372 036.854775807 |
| `Size` (new) | a total or a displayed amount, zero or above | 0 to the same maximum |
| `Notional` (new) | price × quantity, an `i128` count of 10⁻¹⁸ | about ±1.7 × 10²⁰ |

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

**Choice.** A new crate `clock`, with no async runtime:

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

**Choice.** A new crate `instruments` owns what a venue accepts for an instrument:

- from `money`: `InstrumentSpec` (with `check_order` and the new `price`, `quantity` and
  `round_price`), `PriceSign` and `TickTable`;
- from `portfolio`: nothing but the instrument's identity, and `InstrumentId` goes to `ids`, so
  that market data and orders can name an instrument without depending on its rules;
- new: `Instrument` (an id with its spec and tick table) and the set of instruments a node loads
  at start-up.

`money` keeps values and arithmetic: `Price`, `Quantity`, `Size`, `Notional`, `Money`,
`Currency`, `Rounding` and the rounding function that `instruments` calls.

**Why.** A price type should not need a venue's rules to exist, and the rules change for other
reasons than the arithmetic does.

**Migration from v0.1.0.** Import `InstrumentSpec`, `PriceSign` and `TickTable` from
`instruments`, and use the method forms in the table above.

### Market-data events

**Choice.** A new crate `market-data` with three `Copy` events. Each starts with the same header:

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

**Migration.** None: these types are new.

### Orders and duplicate executions

**Choice.** An `Order` keeps **running totals**, not a list of fills: quantity, filled (`Size`),
filled notional (`Notional`, from which the average price follows) and the number of fills. The
other lists become bounded too:

- commands with an unknown outcome: at most 4 per order; a fifth is refused and asks for a hold;
- contradicting events: the order keeps a count; the event itself is in the journal;
- a venue's rejection reason: a `RejectCode` in the order and its events; the venue's text is
  recorded by the adapter in the journal.

**Where duplicates are detected.** Once, in an `ExecutionLedger` in `orders` that the execution
engine owns, before the order and the portfolio see the fill. `Scope` and the `Execution` record
move from `portfolio` to `orders` for it, and a fill gains the venue's execution time.

- The key is venue, account and execution id. The same key with the same contents is a duplicate;
  with different contents it is a conflict for reconciliation.
- For a new execution the ledger returns a `NewExecution`, which only it can build, and
  `Order::apply` and `Book::apply` accept a fill only as that value. The id is recorded after both have accepted it,
  so a failed application does not consume it.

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
- After a restart the ledger is rebuilt from the journal back to the horizon.

**Why.** A list of fills grows without limit and is searched on every fill, and `portfolio` keeps
a second, unbounded record of the same ids. One bounded owner fixes both and cannot silently
count a fill twice.

**Migration.** v0.1.0: none. From `main`: `Order::fills()` is removed (read fills from the
journal), `Book::apply` takes the ledger's value, reconciliation looks executions up in the
ledger, and one older than the horizon is reported as foreign unless the caller's policy says it
was already accounted for. `order.filled` gains the execution time and stays at version 1, having
never been released.

### Open questions

- **Range of nine decimal places.** An instrument traded in more than about 9.2 × 10⁹ units, or
  in steps finer than 10⁻⁹, does not fit. Whether an adapter may declare a unit multiplier is
  undecided.
- **Contract multipliers.** Notional here is price × quantity. Where a futures or option
  multiplier is applied is undecided.
- **Venue id limits.** The account id bound, and the execution id bound for venues that document
  none (IBKR among them), need checking against each adapter's venue.
- **Instrument changes during a run.** A tick table is not a small fixed-size value, so how an
  `instrument` event updates the cache without allocating is undecided.
- **FIFO lots and other collections in `portfolio`.** Open lots grow with the number of fills.
  Their capacity, and what happens when it is reached, is undecided.
- **Clock drift.** A real clock anchored once drifts from the wall clock in a long-running node.
  Whether and how it re-anchors is undecided.
- **Compact ids on the order path.** Whether instrument, account and client order ids become
  small integer handles (assigned at start-up, with the text kept in a table and in the journal)
  is decided when the first benchmark shows what the inline text form costs.
- **Release numbers** after v0.2.0 are not assigned.

## Not built yet

What the sections that describe main name and main does not have:

- **A broker connector and gateway.** `connector-client`, `connector-wire` and `ibkr-mapping` (the
  first broker is IBKR) are here; the process that holds a venue session is not. Without one,
  live trading needs your own, behind the same interfaces.
- **An orders port for shadow running**, one that sends nothing.
- **An operator adapter** that produces operator inputs, such as the release of a hold.
- **State migration** between manifests, for a change of configuration, calendar, instruments,
  strategy or build.
- **Retrying an input recorded as not applied**, or any other input that corrects the books apart
  from the venue's own executions, fees and cash movements.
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
