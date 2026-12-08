# Architecture

portfolio-core is a framework for building a **trading node**: a program that takes in market
data, runs a strategy, checks what the strategy wants against limits and controls, sends the
orders that pass to a venue, and keeps the books. The framework supplies the loop, the engines
and the safety rules. Your program supplies the strategy, the configuration and any adapter it
needs that the project does not have.

This page is the target design. Most of the node is **not built yet**:
[Order of work](#order-of-work) says what exists today and what is planned. Present tense below
describes the design, not a released feature. The design was agreed in
[#6](https://github.com/white07S/portfolio-core/issues/6).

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

```text
           data port (live feed, stored data, replay)
                 │ bar, quote, trade, instrument
                 ▼
  ┌─ node ─ one process, one event loop ─────────────────────────────┐
  │  validators ─▶ data ─▶ strategy ─▶ risk ─▶ controls ─▶ execution │
  │                                   passed   cleared        │      │
  │                         portfolio ◀── fills ──────────────┤      │
  │                                                           │      │
  │  clock   bus   cache   journal ◀── every input and output ┘      │
  └──────────────────────────────────────────┬───────────────────────┘
                    storage, notices,        │ after the journal commit
                    approvals (ports)        ▼
                                      orders port ─▶ venue
                                      (fills and order state come back
                                       through it as inputs)
```

- **data** keeps the cache's market data current;
- **strategy** is your code: it reads the cache and asks for orders;
- **risk** and **controls** decide whether an order may go ([below](#risk-and-controls));
- **execution** owns each order's life, from the send to the last fill;
- **portfolio** keeps positions and cash from the fills.

## Ports and adapters

A **port** is an interface the node owns. An **adapter** implements it against something outside.

| Port | Direction | Adapters |
|---|---|---|
| market data | in | a live feed, a reader of stored data, a replay source |
| orders | out, with facts coming back | a venue connection, a simulated venue |
| storage | out and in | the journal's store |
| notices | out | whatever tells an operator |
| approvals | in | how an operator approves a release |

## Environments and profiles

The **environments** are replay, paper, shadow and live. All four run the same node; they differ
only in adapters and configuration. There is no separate backtest engine whose behaviour could
drift from the live one.

The **profiles** say how the node is deployed:

- **slow:** the journal is in a database and the venue is behind a separate connector process;
- **fast** (later): a local journal and in-process market-data feeds.

The engines are the same in both.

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
venue. They are measured separately from the turn.

### How CI checks the rules

| Rule | Check | State |
|---|---|---|
| no allocation | counting-allocator tests require zero allocations for fixed-point arithmetic and ID construction/comparison | exists for these primitives; whole-turn test awaits the node |
| no I/O, no locks | every workspace member is classified; cargo-deny allows only reviewed dependencies in pure crates, and clippy bans locks and sleeps | exists |
| bounded message size | tests pin all seven ID types, fixed-point values and market-data messages | exists for current decision-path types; future bus messages need pins |
| no floats, one clock | clippy lints that ban `f32`, `f64` and clock reads outside one module | exists |
| speed | Callgrind instruction counts for the same primitive operations are gated against committed limits; wall-clock timings are recorded without a threshold | exists for these primitives; whole-turn benchmark awaits the node |
| determinism | replaying a journal gives the same outputs | planned |

See [Contributing](../CONTRIBUTING.md#decision-turn-checks) for commands, scope and baseline
updates. Dependency checks cover normal and build dependencies, including optional and
target-specific edges; dev-dependencies are excluded. They cannot detect standard-library I/O
inside a function. The lints cover the listed standard-library locks and waits, not every
blocking API; external runtime and lock crates fail the dependency allow-list. The dependency
policy and the allocation tests fail closed within their checked graphs and workloads.
These checks do not claim that every existing operation is allocation-free: for example,
startup configuration and the portfolio's unbounded collections
are outside the primitive workloads. Full-turn allocation and replay checks need the node and
journal, which do not exist yet. Release wall-clock measurements should be taken on a quiet
machine and recorded with the toolchain and machine details.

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

Its **preventative** controls run in the turn, before the strategy is asked and again before the
send. A **finding** places a hold on trading.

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
  operator releases it through the approvals port, and the release is recorded.

Any part may ask for a hold. Only controls places and releases one, and its check before the send
enforces it. The node starts halted. Holds are journal records, so a restart never clears one.

## The journal

- The journal and the outbox are one record.
- Nothing leaves the node before its record is committed.
- Inputs and outputs are recorded in one sequence, so a replay reproduces the decisions.

## Node

This section fixes the kernel contract for implementation. It adds no running node and does not
change the [Base types](#base-types) contract. The first implementation favours one owner and
explicit commit boundaries; a faster queue or store must preserve the same observable behaviour.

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

Initially there is **one pending turn**. Two state banks are allocated at start-up: committed
and working. Before `step`, the working bank is reset from the committed bank using bounded,
allocation-free copying, including engine and strategy state. The turn writes only the working
bank. After commit the banks swap. Read handles cannot escape the call, so no reader sees
uncommitted state. Both banks and the rollback mechanism are private to the kernel. Engines
change state only through the write handles `node` passes them; they cannot observe which bank
backs a handle or how a failed turn is rolled back. This costs a state copy without requiring a
transaction protocol in every engine. After measuring that cost, the kernel can copy only the
partitions whose write handle was taken, use an undo log or use a page overlay without changing
any engine. Engine and strategy partitions must support bounded copying and deterministic
restoration; the kernel alone decides when to use those operations.

An ordinary refusal (for example an order failing risk) is a successful turn with a rejection
fact. A structural failure, such as exhausting the bus or a state table, discards **all** working
changes and ordinary outputs. The kernel resets the working bank, records the input as
`NotApplied`, and uses reserved slots to produce a coded fault and a request for a node hold;
controls applies that hold in the same turn. The input is retained for reconciliation, not
silently treated as applied. This also covers a fill that cannot be booked. Only a later,
explicit reconciliation input may retry it after the cause is resolved.
For a failed timer turn, the reserved fault transition also suspends that timer generation;
otherwise an overdue timer would be selected and fail forever. Its suspended status is durable
and rearming requires a later reconciliation input. No business effect from the failed turn is
kept.

While append/commit is in flight, new arrivals wait in a bounded ingress queue; they do not run
against candidate state and are not acknowledged. Backpressure reaches the adapters. A source
that cannot pause must report a gap on resumption; it cannot overwrite an accepted input.
Ingress overflow latches an out-of-turn stop on further exposure sends until a journalled
`IngressGap` input has been processed. The latch can only restrict sending, never authorise it.
Separate reserved ingress slots carry a coalesced gap fault and lifecycle control. Reserved
fault/lifecycle work precedes timers and ordinary ingress at the next boundary; ordinary inputs
keep FIFO admission order. The recorded order, rather than thread scheduling, is what replay
reproduces.

The storage operation already takes a slice of **complete turns** and returns a committed end
position. Initially the slice has length one. Later batching may stage several sequential turns
in a bounded speculative bank and append them atomically, retaining committed state until the
whole batch commits. No output or acknowledgement from the batch is released early. This changes
the runner and its buffers, not `step` or message order; pipelining is not implemented first.

An append error known to precede commit leaves committed state unchanged. A lost commit reply
is **unknown**, not failure: stop admission and sending, read the expected journal positions,
and compare the complete turn identity and contents. An identical committed turn is installed
once; a confirmed absent turn may be retried unchanged; different contents or an unreadable
store stops recovery. A process must not retry by giving the same input a new identity.

**Start-up:** acquire exclusive ownership of the journal stream, validate its versions and
manifest, restore a snapshot and replay its committed suffix with external outputs disabled.
With no snapshot, start from the journal's initial manifest and replay all turns. Preserve the
historical trading state during replay so decisions remain reproducible. Then, before live
admission or order delivery, commit a `Start` lifecycle input that adds a non-expiring start-up
hold: the live node starts **halted**, regardless of its last historical state. Existing holds
remain. Reconciliation and the normal approval rules must release the start-up hold. Pending
order commands are reconciled by their original ids before any resend; a restored record is not
permission to bypass the start-up hold. Read-only reconciliation can run while halted.

**Shutdown:** stop normal admission, finish or resolve the pending commit, then process a `Stop`
lifecycle input through a reserved ingress slot. Commit its halt and stop scheduling strategy
work. Drain eligible committed deliveries up to a configured deadline and leave the remainder
durably pending; an unresolved venue send stays unknown. Take an optional snapshot only at a
committed boundary. Do not clear holds or require a successful drain to preserve recoverability.
A forced stop relies on the same recovery path as a crash.

### Message vocabulary and size

Inputs and outputs are closed Rust enums with exhaustive matches, not strings, trait objects or
an arbitrary payload escape hatch. Their initial variants are:

| Set | Variants and contents |
|---|---|
| Input: market data | `Bar`, `Quote`, `Trade` using `market-data`; `InstrumentRevision` selects an already loaded definition by id and revision |
| Input: venue facts | acknowledgement, rejection, cancellation, execution, reconciliation row/end, session status and command-delivery outcome; ids and coded reasons, not venue text |
| Input: timer | `TimerFired { timer_id, generation, scheduled_at }` |
| Input: operator | halt, cancel, reconciliation request and hold-release request, each with a command id and authenticated principal tag |
| Input: approval | decision, request id, scope, principal tag and expiry; authentication happens at the port, validity against current state in controls |
| Input: lifecycle/fault | `Start`, `Stop`, `IngressGap` and delivery check/failure, emitted by the runner's restricted ingress handle |
| Output: order command | place, modify or cancel, with stable command and client order ids and a deadline |
| Output: fact to publish | data accepted/rejected, order/portfolio change, timer scheduled/cancelled, trading-state/hold change, command disposition and reconciliation result |
| Output: notice | severity, stable code, scope and correlation ids |
| Output: request for a hold | source, scope, reason code and requested restriction; only controls turns it into a hold-change fact |

Reconciliation is a sequence of bounded rows plus an end marker, not a vector in one message.
Until dynamic instrument loading is designed, definitions and their revisions are loaded at
start-up; an unknown revision is refused with a hold request. Large tick tables never enter the
bus. This is the initial policy for the instrument-update question listed under Base types.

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
arithmetic, with journal positions capped at `i64::MAX` for the first store; exhaustion stops
admission before wraparound. Admission reserves enough positions for the maximum turn plus the
fault path. Command ids are generated deterministically from the configured namespace and
persisted counter, within the venue's validated id limit, and never regenerated on retry.

### Bus order and authority

The first bus is an array allocated at start-up with a read cursor and a write cursor, cleared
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
proofs. Engine internals and risk calculations remain separate design work.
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
These privacy boundaries need compile-fail tests paired with valid-path tests.
In particular, an order-output variant contains an execution-owned opaque value, not a publicly
constructible `orders::Command`. The runtime's orders port accepts a committed dispatch
capability built only after journal confirmation and the final dispatch guard. Decoded journal
fields are data, not a way to deserialize or forge these capabilities; restore validates them
through replay and the recovery checks before delivery.

The existing `orders::NewExecution::apply` and `FillBook` remain the single fill-booking path.
Their borrowed witnesses stay within a direct execution-to-portfolio call; only the resulting
fixed-size accounting facts go on the bus. Moving a witness through the bus would break both
the no-pointer rule and the ledger's exclusive admission borrow.

A future ring buffer replaces the cursor array's storage and enqueue/dequeue mechanics only.
It does not add engine threads, reorder messages or replace compiler-enforced emitters. Both
implementations must pass the same ordering, overflow and zero-allocation tests. A full queue
aborts the turn through its reserved fault path; it never drops the oldest message.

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
deduplication retention requirements are met. The existing execution ledger's horizon rule
continues to govern its eviction; young ids are never dropped. Lots are not merged or discarded
to fit. The portfolio storage implementation must add preflight capacity checks before it joins
the kernel; today's growing maps and vectors do not satisfy this contract.

Restore loads the complete decision state, not just the visible cache: reservations, holds,
strategy state, timer generations and id counters matter too. A snapshot carries all retained
ledger entries; without one, replay rebuilds them and applies the ledger's horizon rule using
recorded turn time. Different capacity or manifest settings cannot silently alter historical
decisions. A run with changed settings needs an explicit validated migration while halted,
recorded at a new manifest boundary; the first implementation refuses such changes on resume.

### Journal format, storage and delivery

The journal is the authoritative history. Version 1 stores logical records with these fields:

| Field | Meaning |
|---|---|
| `format_version`, `message_version`, `kind` | explicit versions and stable tags; never Rust enum discriminants or a memory dump |
| `stream_id`, `seq`, `turn_id`, `cause_seq` | stream identity, total position, owning turn and causation (absent for its input) |
| `now`, `source`, `source_key` | recorded processing time, configured source tag and optional fixed-size delivery identity |
| `payload` | the complete input or output, including coded refusals and hold changes |

A turn frame records its input first, then its outputs in bus/finalisation order, followed by a
footer with disposition, record count and end position. The footer is framing, not another bus
message. Even a turn with no outputs has a committed input and footer. Internal intermediate
messages are reproducible consequences, not separate inputs. The initial manifest records
configuration, definitions, calendar data, initial balances, strategy/build identity and the
initial deterministic counters; snapshots and turns refer to that immutable manifest.
The immutable manifest is stored durably before the first turn and is not an engine message.

The initial storage encoding is explicit versioned JSON through the existing serde ecosystem,
outside the turn. There is one schema in `journal`, separate from `contracts::Envelope` and
Rust memory layout. Timestamps encode signed nanoseconds; exact amounts use the base types'
documented text forms. Ordered arrays and fixed field encodings make comparisons stable; no
hash-map iteration decides order. A single encoded message is limited to 16 KiB, a conservative
wire bound checked before append; manifest and snapshot blobs have separate startup-validated
limits. Unknown fields, tags and versions are refused, not defaulted. Use the JSON parser,
not a hand-written decoder. Binary encoding and custom disk framing are deferred.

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

The first production implementation is `journal-postgres`: one transaction owns the append,
inbox receipt and outbox insertions, and requires synchronous durable commit. No transaction
stays open across publication or a venue call. The same port has an in-memory implementation
for contract tests; it models commit visibility and unknown outcomes, not physical durability.
A future local store must sync the complete frame before acknowledging it. Snapshots accelerate
restore but do not authorise deletion of an input, pending delivery or required audit history.
The snapshot operation belongs to the first storage port; taking snapshots is optional at first.
The initial implementation does not compact the journal.

**Reuse of `outbox`.** The journal output is the logical outbox record; it is never independently
written after commit. `journal-postgres` converts a publishable record to `contracts::Envelope`
and calls the existing `outbox::insert` on the **same transaction**. The resulting row is a
delivery projection, with its identity derived from `(stream_id, seq)`, not another decision.
Input records may be exported to an audit subscriber through the same projection. Projection
selection is fixed in the manifest, and each selected record has one row, protected by a unique
id. Never run two publishers for the same obligation (for example a journal scanner and the
outbox relay). Reuse `outbox::Relay` for ordered broker publication, its retry/parking behaviour
and alert hook. One node stream uses serial appends and its own ordered projection; the existing
relay's insertion order does not promise global order across unrelated concurrent writers.

**Publishing once means one logical identity and one applied effect**, not exactly one network
attempt. A crash after broker acknowledgement but before the sent marker can republish the same
record. The existing outbox's broker duplicate window is not a permanent guarantee. Receivers
deduplicate by stable event id in their effect transaction; replay never creates new delivery
rows. A stuck publication blocks later records for that destination and raises a coded delivery
fault. Notice delivery uses the same durable identity where its destination supports it.

Order delivery is a separate destination, also driven solely by committed journal obligations.
It preserves order for commands and uses the same command id on any safe retry. At actual send,
the runner applies a read-only dispatch guard against current holds, session state and deadline,
with no intervening turn before initiating the call. This guard can only restrict an already
committed command; it cannot authorise a new command or mutate decision state. A delayed or
restored command whose proof is stale returns as a delivery-check input for a new journalled
disposition; it is not sent on the strength of old clearance. A suppressed command retains its
reservation until execution resolves its state. An unknown send is reconciled by id; without an idempotent or
queryable venue operation it stays halted for operator reconciliation, not a blind retry.
Destinations retain the journal order they consume but do not share an acknowledgement cursor:
an order awaiting reconciliation cannot prevent audit/hold notices from being published.

**Inbox integration ([#10](https://github.com/white07S/portfolio-core/issues/10)).** The durable
unique key is `(source, delivery_id)`, with the original payload compared on a duplicate.
`journal-postgres` checks and records that receipt in the turn-append transaction, alongside the
decision and its outbox rows. A duplicate with identical contents acknowledges the original
result without installing candidate state or emitting outputs again; conflicting contents
stop processing and request reconciliation. The adapter keeps variable-length external ids
outside the turn and supplies a fixed receipt reference; the original identity and payload
remain durable. The broker acknowledgement follows commit, never enqueue or `step`.
For `NotApplied`, acknowledgement means the input is durably retained for reconciliation, not
that its business effect occurred. The planned inbox's poison-message parking and alert hook
handle undecodable/unknown-version inputs before admission; the node gets a coded fault input
and hold request. Do not copy the inbox's deduplication into the bus or portfolio. Inbox receipt
deduplication and the venue's execution-id ledger protect different identities and both remain.

### Timers, calendars and replay

Timers are a bounded min-heap in kernel state, ordered by `(deadline, timer_id, generation)`.
Scheduling and cancellation are deterministic state changes with corresponding output facts.
They become eligible only after their turn commits. Timers are one-shot; a recurring timer
explicitly schedules its next deadline, so missed periods are not silently collapsed. A timer
deadline must be later than the scheduling turn's `now`; checked arithmetic refuses overflow.

After reserved lifecycle/fault work, the runner samples time once and selects one due timer,
if any, in heap order; otherwise it selects the oldest admitted external input. At most
`timer_burst_limit` consecutive timer turns may precede an already queued external input; the
next turn selects that input and resets the burst counter. This positive startup setting
defaults to 64 and prevents a rapidly rearmed timer from starving venue facts or operator
commands; it is recorded with the scheduler version in the manifest. The burst counter is part
of snapshot state. The sample is the selected turn's `now`. A firing is its own journalled
input, carrying its original deadline and generation, and is consumed only when that turn
commits. Cancellation/rearming increments the generation so an old firing cannot trigger new
work. Equal deadlines therefore
have a deterministic order. External inputs keep their relative FIFO order; deadlines take
priority within the burst bound. Excessive timer lateness is visible as a coded finding, not a
reason to rewrite history.

During replay, `SimulatedClock` advances to each recorded input's `now`. The same timer heap
checks a recorded firing's id, generation, deadline and due status, then consumes it through
the same turn. Do not also inject live firings: the journal already records whether an external
arrival or a timer was selected. A simulation without a journal uses the same scheduler,
advancing simulated time to the next feed event or deadline; ties select timers first within
the same burst bound. After restore, overdue timers are processed in the same order while the
start-up hold remains active. Before live admission, the runner verifies that its clock has
reached the last committed `now`; a backwards reading stops admission until the clock recovers.
It never rewrites historical times or silently clamps a clock failure.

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
no separate runner-generated calendar-exhaustion input. Calendar replacement initially requires
a halted restart and an explicit manifest migration.

Replay uses the same `step`, bus and bounded state; it feeds only recorded inputs with their
recorded times. It compares every regenerated output, its order, identity and disposition with
the journal, and compares final logical state, including timers, holds, reservations and ledger
entries. It does not feed recorded outputs back as fresh inputs or perform external I/O.
Comparison is field-for-field, not memory bytes or unstable hash-map order. A mismatch fails at
the first position; a different strategy/build version requires an explicit migration or the
original replay implementation, never silently accepted divergence.

The implementation's replay test must run a made-up trace with market data, an order, a partial
fill, an identical duplicate, a conflicting execution, a timer, a hold and its approval. Replay
it from genesis and from a mid-trace snapshot and require identical outputs and state. Repeat
with stops before append, after commit before release, and after publish before its progress
mark; assert no uncommitted output, no double accounting, and retries with the original ids.
These are acceptance tests to add with the implementation, not tests this document has run.

### Errors and holds

Turn errors are a closed code plus fixed-size scope and correlation fields. Initial codes cover
`InvalidInput`, `UnknownInstrument`, `StaleData`, `IngressGap`, `CapacityReached`,
`ArithmeticOverflow`, `DuplicateConflict`, `ExecutionTooOld`, `CalendarUnavailable`,
`DeliveryUnknown` and `InvariantViolation`. Persisted codes have explicit stable wire names;
new meanings get new codes. Rendering text, attaching vendor diagnostics and logging occur
outside the turn. Existing order rejection and ledger error codes are reused or explicitly
mapped; no text matching decides recovery.

An ordinary invalid request produces a rejection fact, not a global halt. Missing trusted data,
an unbookable fill, a sequence gap, exhausted safety state, a duplicate conflict, arithmetic
failure in state accounting, an unknown delivery outcome or an invariant violation requests a
hold. The initial fallback is a node-scoped halt; engines may request a narrower scope only
when they can prove the affected scope. Only controls places/releases holds, and no setting
disables the kernel fault hold. Cancels remain eligible subject to transport availability and
durability. If the journal itself is unavailable, the runner stops sending immediately and
reports an operational error outside the turn; it cannot claim a hold or notice was committed.
A panic is a process failure requiring restore, not a recoverable coded rejection.

### Crates and migration

The pure kernel and engines have three layers, with dependencies pointing down:

1. **Components:** `bus` owns the fixed-capacity cursor queue and frozen subscription sets,
   generic over its message type. `cache` owns state banks and the split of read and write
   handles, generic over the state it holds. `timers` owns the heap, generations and calendars,
   beside `clock`. `journal` owns the versioned durable schema and storage/delivery ports used
   by the runner, replay tools and stores. None depends on `node` or an engine crate. These
   separate crates keep composition and trading policy out of reusable kernel mechanisms.
2. **Engines, added later:** `data-engine`, `strategy-engine`, `risk-engine`, `controls-engine`,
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
Neither guarantee requires public proof constructors or an upward dependency. Until real
engines exist, small test engines in `node`'s tests exercise these contracts; no placeholder
production engine crates are needed. Their algorithms remain separate design work.

`journal` may encode/decode outside the turn but performs no I/O. Its durable records contain
plain data, never engine capabilities; its versioned snapshot blob holds the composed state.
**`node-runtime`** drives admission, clocks, commits and delivery through ports; it contains no
trading decisions. **`journal-postgres`** implements the journal with SQL and reuses the existing
outbox and planned inbox. A user's binary is the composition root that constructs adapters and
hands them to the runner; strategies receive only the node's restricted context.

The dependency sketch below extends the Base types sketch without changing those contracts.
Arrows point to dependencies; the rows list project dependencies, not third-party libraries.
The engine rows show the required kernel and proof/input dependencies; direct imports of other
base value crates are fixed with each engine's signatures. No engine receives another engine's
mutable state. Engines and all four component crates remain free of I/O and async runtimes.

```text
  market-data      -> ids, money, clock
  instruments      -> ids, money
  contracts        -> ids
  orders           -> contracts, ids, money, clock, instruments
  portfolio        -> orders, contracts, ids, money
  session          -> clock
  session-uds      -> session, clock                  [transport]
  outbox           -> contracts                      [Postgres / broker]
  inbox            -> contracts                      [planned, #10]

  bus              -> (no project dependencies)      [generic messages]
  cache            -> (no project dependencies)      [generic state]
  timers           -> clock, ids                    [heap and calendars]
  journal          -> clock, ids, money, market-data, orders [durable data, no I/O]

  data-engine      -> cache, clock, market-data, instruments [later]
  strategy-engine  -> cache, clock, market-data, orders      [later]
  risk-engine      -> cache, clock, strategy-engine, orders  [later]
  controls-engine  -> cache, clock, risk-engine              [later]
  execution-engine -> cache, clock, controls-engine, orders [later]
  portfolio-engine -> cache, clock, portfolio, orders       [later]

  node             -> bus, cache, timers, journal, clock, ids, money,
                      market-data, instruments, orders, portfolio,
                      data-engine, strategy-engine, risk-engine,
                      controls-engine, execution-engine, portfolio-engine [as added]
  node-runtime     -> node, journal, clock            [runner, runtime allowed]
  journal-postgres -> journal, contracts, outbox, inbox [storage adapter]
  application      -> node-runtime, journal-postgres, chosen edge adapters
```

The existing `orders -> contracts` edge brings serialization into the graph today. It does not
permit calling a codec in a turn: allocation tests and API review still apply. The pure node
must never depend on `node-runtime`, `outbox`, `inbox` or a store. Dependency-policy entries must
classify every new crate and enforce that direction, including no component-to-engine/node
edge and no engine-to-bus/node edge. This is one durable state owner (with
transactional delivery to external peers), not a distributed engine or shared mutable cache.

| Existing code | Migration for users building from main |
|---|---|
| `clock`, `market-data`, `ids`, `money` | Reuse values and clocks unchanged; put timer types in `timers`, durable record positions in `journal`, and closed message sets in `node` |
| New kernel components | Create independent `bus`, `cache`, `timers` and `journal` crates; `node` composes their mechanisms and owns access to their live instances |
| Later engine crates | Own their partitions, proofs and output traits; `node` adapts their outputs and supplies exclusive write handles, initially exercised with test engines |
| `instruments::InstrumentSet` | Reuse immutable definitions; add a startup revision catalogue only when the node needs revision selection |
| `orders::Order`, `ExecutionLedger`, `NewExecution::apply` | Reuse the existing fixed-size execution scope, preallocated ledger storage and sole deduplication/booking path inside the execution engine's partition; add bounded state-copy support when integrated |
| `portfolio::Book` | Preserve accounting rules and `FillBook`; replace growing storage with bounded startup storage and add allocation-free state copying/preflight, documenting API changes when implemented |
| `contracts` | Keep external envelopes at the edge; add versioned journal export events when needed, never pass their strings through the bus |
| `outbox` | Keep `insert`, `Relay` and existing users; add journal projections in the storage transaction, not a new relay or a second history |
| `session`, `session-uds`, `venue-access` | Keep transport/liveness/access roles; none becomes a decision-kernel dependency |

No released API or storage schema changes in this documentation change. New migrations are
additive and versioned; any later break in a public interface requires its own migration note.
The kernel reuses the fixed-size execution scope, preallocated ledger storage and decision-rule
checks rather than reimplementing them. Those checks must extend to the new crate boundaries;
they do not yet prove a whole node turn is allocation-free.

### Open kernel questions

The first implementation choices above stand while these extensions remain unresolved:

- Which measured state sizes justify copying only partitions whose write handles were taken,
  or replacing the two banks with an undo log or page overlay? The first whole-turn benchmark
  must report state-copy cost separately; engines remain unaware of the rollback mechanism.
- Could a fast profile record the input durably first and then run the turn against one state?
  This alternative needs a separate recovery and output-commit contract before adoption; the
  initial implementation retains atomic complete-turn append and private state banks.
- What binary encoding and local-disk store, if any, improve the measured bottleneck? The port
  contract is fixed; a custom file format needs a separate crash-recovery design.
- How should a live node load new instrument definitions, calendars or configuration without
  invalidating replay? The initial implementation requires explicit halted migration.
- How should journal archival/compaction preserve audit obligations, inbox deduplication and
  old strategy replay implementations? No deletion policy is selected here.
- What per-venue resend/reconciliation guarantees can adapters offer for unknown commands?
  Until their contract tests prove them, unknown means halt and reconcile.

### Implementation slices

These are proposed issue scopes, each intended for one pull request; they are not filed issues.
They name kernel support and contract tests, not the risk/controls/execution algorithms.

| Slice | Crate created or changed | Depends on | One-PR completion criterion |
|---|---|---|---|
| N1: generic bus | Create `bus` | none | Fixed-capacity cursor queue and frozen subscription sets over a message parameter; breadth-first order, overflow and allocation tests |
| N2: generic state banks | Create `cache` | none | Bounded copy/restore and borrowed read/write handle split over a state parameter; isolation and full-capacity tests |
| N3: bounded accounting storage | Change `portfolio` | existing accounting | Capacity/preflight rules and allocation-free copy into reserved storage; preserve accounting tests and test capacity refusal |
| N4: ledger state copying | Change `orders` | existing fixed-size scope and ledger | Copy/restore into reserved storage without changing deduplication semantics; allocation and horizon tests |
| N5: timer heap | Create `timers` | `clock` | Bounded heap, generations and suspension; deadline, cancellation, overflow and equal-time order tests |
| N6: calendars | Change `timers` | N5 | Validated UTC intervals, coverage and boundary lookup; gap/coverage tests, no calendar provider |
| N7: durable record schema | Create `journal` | base types | Sequence types and versioned turn/manifest/snapshot records and codec; bounds, malformed-field and version tests |
| N8: storage port contract | Change `journal` | N7 | Append/read/snapshot/progress ports and in-memory fake; atomic visibility, identical retry, already-recorded receipt, conflict and unknown-outcome tests |
| N9: node vocabulary and composition | Create `node` | N1, N2, N5, N7 | Closed messages, fixed-size errors, state composition and engine output adapters; size tests and test-engine proof/write-handle compile-fail tests |
| N10: ordinary turn and barriers | Change `node` | N9 | Synchronous chain and both controls barriers through test engines; deterministic order and zero-allocation tests |
| N11: rollback and fault reserve | Change `node` | N10, N3, N4 | Bounded partitions, private bank reset, reserved hold outputs and timer suspension; full-capacity and failed-fill rollback tests |
| N12: scheduling and coverage | Change `node` | N6, N11 | Timer selection, burst bound and coverage-end timers; journalled firing and halt tests with no market-data arrivals |
| N13: record and snapshot conversion | Change `node` | N7, N12 | Convert composed logical state and messages to durable records outside the turn; validate restore data without deserializing proofs |
| N14: commit runner | Create `node-runtime` | N8, N13 | One pending turn, bounded ingress, post-commit install/release and unknown-commit resolution against fake ports; already-recorded receipts install nothing |
| N15: replay equivalence | Change `node-runtime` | N14 | Recorded-input driver and output/state comparison from genesis and a mid-trace snapshot; deterministic trace and mismatch tests |
| N16: lifecycle | Change `node-runtime` | N15 | Restore, start halted and bounded shutdown; backpressure/gap latch, clock recovery and optional snapshot tests |
| N17: Postgres append/read | Create `journal-postgres` | N8, planned `inbox` receipt API | Durable atomic append/receipt transaction, exclusive writer and expected-end check; retry/redelivery/conflict, competing-writer and reopen tests; delivery disabled |
| N18: Postgres snapshots | Change `journal-postgres` | N17 | Snapshot operations of the first storage port; atomic publication, invalid-snapshot and failed-write recovery tests |
| N19: delivery projection | Change `journal-postgres` | N17, existing `outbox` | Same-transaction projection, stable ids and independent progress; publish/mark crash tests with fake destinations |
| N20: inbox admission bridge | Change `node-runtime`, `journal-postgres` | N16, N17, planned `inbox` | Receipt-to-turn integration, acknowledgement of the original duplicate result, poison parking/fault bridge; redelivery/conflict tests |
| N21: dispatch boundary | Change `node-runtime` | N16, N19, engine permission interfaces | Current-state dispatch guard, stale/unknown dispositions and id-preserving recovery against a fake orders port |
| N22: whole-turn checks | Change `node`, `node-runtime` test/benchmark targets | N11, N15, existing decision-rule checks | Extend allocation, dependency and instruction-count checks across kernel crates, including failure paths and separate state-copy cost |

Small test engines in `node`'s tests stand in for the later engine crates throughout these
slices. N9 tests their private proofs and restricted output traits without adding production
engine algorithms. N17/N18 complete the first storage port, including snapshots, whose use
remains optional. Storage must not enable external delivery before N19's delivery projection,
N21's dispatch boundary and the relevant production engine gates are in place. Earlier runner
and storage slices exercise release only against fakes.
Each slice updates configuration documentation and public migration notes for the API it adds.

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

### What exists today

| Crate | What it does | Released in |
|---|---|---|
| `money` | exact price, quantity and money types; tick and lot grids | v0.1.0 |
| `session`, `session-uds` | a FIX-style session and its Unix-socket transport | v0.1.0 |
| `contracts` | the event envelope and the first events | unreleased |
| `orders` | order commands and the order lifecycle | unreleased |
| `portfolio` | fill accounting and venue reconciliation | unreleased |
| `outbox` | a transactional outbox for Postgres and NATS JetStream | unreleased |
| `venue-access` | read-only and read-write connection modes | unreleased |

There is no node, bus, cache, journal or engine chain yet.

### What is planned

1. **Base types (v0.2.0):** everything in [Base types](#base-types), the clock moved out of
   `session-uds`, and the CI checks above.
2. **Node:** clock, bus, cache, journal (including the inbox of
   [#10](https://github.com/white07S/portfolio-core/issues/10)) and the node itself.
3. **Engines:** data, the strategy interface, risk
   ([#19](https://github.com/white07S/portfolio-core/issues/19), pre-trade checks and reservations),
   controls, execution ([#20](https://github.com/white07S/portfolio-core/issues/20)), portfolio.
4. **Proof:** a simulated venue and its contract suite
   ([#22](https://github.com/white07S/portfolio-core/issues/22)), historical replay and a
   backtest runner, and two example strategies
   ([#5](https://github.com/white07S/portfolio-core/issues/5)).
5. **Adapters:** IBKR data and orders
   ([#21](https://github.com/white07S/portfolio-core/issues/21)), the connector link, a Postgres
   store, notice and approval adapters, and an audit log.

Later, behind the same ports: a ring-buffer bus, a local-disk journal, pinned
threads, a binary wire format, FIX feeds and order entry, and a matching engine with queue
position and latency.

## Base types

These choices are fixed before any of them is implemented, so that the crates cannot each decide
differently. **None of these changes is in the code yet.** v0.1.0 contains `money`, `session` and
`session-uds` only, so each migration note is about those three; `contracts`, `orders` and
`portfolio` have no release, and their changes are noted for people who build from `main`.

Where the new and changed crates sit (an arrow points at a dependency):

```text
  market-data ─▶ ids, money, clock
  instruments ─▶ ids, money
  orders      ─▶ contracts, ids, money, clock
  contracts   ─▶ ids
  session     ─▶ clock
  session-uds ─▶ session, clock
  portfolio   ─▶ orders, contracts, ids, money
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
| `AccountId` | venue | 32 | this project's bound: no documented maximum was found |
| `InstrumentId` | venue or program | 32 | an OCC option symbol is 21 characters and an ISIN 12 |
| `VenueId` | program | 32 | this project's bound; an ISO 10383 market code is 4 |
| `ClientOrderId`, `CommandId` | program | 36 | a UUID as text; Binance's [FIX API](https://developers.binance.com/docs/binance-spot-api-docs/fix-api) takes at most 36 |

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
