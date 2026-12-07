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

Later, behind the same ports: a ring-buffer bus, a local-disk journal with snapshots, pinned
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
