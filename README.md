# portfolio-core

A framework in Rust for building a **trading node**: one process that takes in market data, runs
your strategy, checks its orders against risk limits and controls, sends them to a venue and keeps
the books. The same node is meant to run in replay, paper, shadow and live, differing only in
adapters and configuration.

The node is being built. What you can use today are its first building blocks:

- `cache`: generic state banks with bounded restoration and borrowed partition read/write
  handles ([API and examples](rust/crates/cache/README.md));
- `timers`: a bounded heap of one-shot timers with generations and suspension, driven by the
  time you pass in, and validated trading calendars that you supply ([API and examples](rust/crates/timers/README.md));
- `journal`: versioned durable records, turn framing, manifests and snapshots with a bounded
  JSON codec, the storage port and an in-memory store ([API and examples](rust/crates/journal/README.md));
- `node`: the node's closed message sets, fixed-size errors, composed state and restricted
  engine emitters, and the turn with both controls barriers ([API and examples](rust/crates/node/README.md));
- `node-runtime`: the commit runner: bounded ingress, one pending turn, and state installed and
  outputs released only after the journal commit; recorded-input replay with output and state
  equivalence checks ([API and examples](rust/crates/node-runtime/README.md));
- `money`: exact fixed-point prices and quantities, decimal cash, and checked arithmetic;
- `instruments`: venue tick, lot and minimum-notional rules, plus the immutable startup set
  ([API and examples](rust/crates/instruments/README.md));
- `clock`: nanosecond UTC timestamps and real or simulated clocks without an async runtime
  ([API and examples](rust/crates/clock/README.md));
- `bus`: a fixed-capacity message queue and frozen subscription sets
  ([API and examples](rust/crates/bus/README.md));
- `session`: a FIX-style session (logon, heartbeats, sequence and sending-time checks, logout)
  as a pure state machine;
- `session-uds`: a bounded Unix-socket transport and JSON codec that runs `session` between two
  processes on one machine;
- `ids`: fixed-size identifiers, one type per kind, that never allocate;
- `data-engine`: market-data admission: validators in a fixed order, a bounded cache of the latest
  observations, calendar-aware freshness, recovery and eligible reference prices ([API and rules](rust/crates/data-engine/README.md));
- `strategy-engine`: restricted strategy callbacks: a bounded state per registered strategy, owned
  timers and a coded emitter that refuses what a strategy may not ask for
  ([API and rules](rust/crates/strategy-engine/README.md));
- `controls-engine`: the control register (validated at start, with test evidence), scoped holds
  with their release rules and prerequisites, read-only finding-only detectors, the mandatory
  checks at both barriers and the evidence of each decision;
- `portfolio-engine`: one bounded book per venue account in the node's state, booked through the
  one fill path, with the accounting fact of each booked fill
  ([API and rules](rust/crates/portfolio-engine/README.md));
- `execution-engine`: each order's life in the node's state, opaque place and cancel commands
  with stable ids and deadlines, the one fill path, delivery outcomes, venue queries, order
  reports and the retry decision; nothing is sent yet
  ([API and rules](rust/crates/execution-engine/README.md));
- `market-data`: fixed-size bar, quote and trade events with a common typed header
  ([API and examples](rust/crates/market-data/README.md));
- `contracts`: the event envelope, its version rule and the first events, including the order
  commands and execution events;
- `orders`: typed order commands, each naming its execution phase and session occurrence, and a
  deterministic order lifecycle with no I/O, including the local states of an order that waits
  for approval or was never sent;
  `ExecutionLedger::copy_from` copies or restores retained executions and recorded time into
  reserved storage without allocating. Construct both ledgers with the same capacity and
  retention horizon; journal replay uses the separate, allocating `restore` method;
- `portfolio`: exact FIFO fill accounting, execution deduplication and explicit venue
  reconciliation ([API and examples](rust/crates/portfolio/README.md));
- `projections-postgres`: rebuildable read-side tables of positions, orders, executions, fees
  and holds, a hash-chained audit log with its check command and the monitor that holds trading
  while it is unhealthy, and the projectors that fill them
  from the journal ([tables and roles](rust/crates/projections-postgres/README.md));
- `journal-postgres`: exclusive PostgreSQL journal writer, atomic append with inbox receipts and
  delivery projection into the outbox, bounded reads and atomic snapshots ([API and migrations](rust/crates/journal-postgres/README.md));
- `facts-nats`: a connector's facts from NATS JetStream into the node's inbox bridge, each bound
  to its publisher, with what cannot be applied parked ([rules and setup](rust/crates/facts-nats/README.md));
- `approval-http`: the approvals port over HTTP: signed, expiring operator requests become
  approval envelopes on the message broker ([request and security](rust/crates/approval-http/README.md));
- `inbox`: transactional receipts, duplicate/conflict outcomes, commit-before-acknowledge
  sequencing and poison parking hooks ([API and examples](rust/crates/inbox/README.md));
- `outbox`: events written with your state and relayed to a broker afterwards
  ([API and examples](rust/crates/outbox/README.md));
- `venue-access`: read-only and read-write connection modes with a startup agreement check.
- `venue-contract`: the contract suite a venue adapter runs in its own tests: a `VenueHarness` to
  implement, a declared `Behaviour`, and checks for ids, fills, limit prices, cancel and refusal
  ([API and example](rust/crates/venue-contract/README.md));
- `connector-wire`: the message types of a broker connector's HTTP interfaces (orders,
  read-only execution and market data), with exact decimals, `deny_unknown_fields` and a version
  path;
- `connector-client`: the orders port over HTTP to a broker connector, with the result mapping
  that decides what is unknown, a liveness link that reports a lost connector session as a
  fact, and a fake connector for tests
  ([contract](rust/crates/connector-client/README.md));
- `closes-file`: daily closes read from a CSV file as a second, reference-only bar source for the
  price comparison; it never supplies a valuation, risk or order price
  ([file format and rules](rust/crates/closes-file/README.md));
- `ibkr-mapping`: pure mapping from Interactive Brokers records to the connector wire types:
  decimals, request pacing, trading hours and history windows, with made-up fixtures; no I/O;
- `sim-venue`: a simulated venue's matching core for tests and backtests: quote and bar fill
  rules, partial fills, closing auctions and deadlines ([rules](rust/crates/sim-venue/README.md));
- `example-strategies`: a moving-average crossover on bars and a mean reversion on the quote
  midpoint, each with a made-up configuration, and the tool that backtests them: from `rust/`,
  `cargo run -p example-strategies -- run <recording> <settings> <journal> --verify`
  ([strategies, settings and tool](rust/crates/example-strategies/README.md)).

Nothing here depends on a particular broker, account, host or deployment: what differs between
programs comes in through constructors, configuration and interfaces.

## Quick start

### Backtest an example

With [Git](https://git-scm.com) and [rustup](https://rustup.rs), from nothing to a report. No
account, venue or service is needed: the market data and settings are made up and the venue is
simulated.

```sh
git clone https://github.com/white07S/portfolio-core
cd portfolio-core/rust
mkdir -p output/bars
cargo run -p example-strategies -- run \
    crates/example-strategies/examples/bars/recording \
    crates/example-strategies/examples/bars/settings.toml \
    output/bars/journal.jsonl --verify
cargo run -p example-strategies -- report output/bars/journal.jsonl output/bars/report
cat output/bars/report/summary.json
```

`run` feeds the recorded bars through a node and the simulated venue, writes the journal and
replays it to check that it comes out the same. `report` reads that journal alone and writes
`orders.csv`, `fills.csv`, `book.csv` and `summary.json`. For the quote strategy, put `ticks`
for `bars`. [What the strategies do, the settings and the expected results](rust/crates/example-strategies/README.md);
[how a run works](rust/crates/backtest/README.md#a-run).

### Use the crates

The crates are not on crates.io. The example uses the unreleased fixed-point and instruments
APIs. Pin all crates to the same commit containing them: replace `<commit>` with its full hash.

```toml
[dependencies]
money = { git = "https://github.com/white07S/portfolio-core", rev = "<commit>" }
instruments = { git = "https://github.com/white07S/portfolio-core", rev = "<commit>" }
session = { git = "https://github.com/white07S/portfolio-core", rev = "<commit>" }
rust_decimal = "1.43"
```

For the released API, pin `money` and `session` with `tag = "v0.1.0"` and use the
[README at that tag](https://github.com/white07S/portfolio-core/blob/v0.1.0/README.md);
the [migration table](CHANGELOG.md#price-and-quantity-migration-from-v010) lists the API changes.

Price an order and start a session:

```rust
use std::sync::Arc;

use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Money, Rounding, notional};
use rust_decimal::Decimal;
use session::{
    Action, CompId, Config, Event, Heartbeat, Role, Session, Timeouts, Timestamp, step,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // An instrument quoted in steps of 0.01, traded in whole units, at least 100 per order.
    let usd = Currency::new("USD", 2)?;
    let spec = InstrumentSpec::new(
        Decimal::new(1, 2),
        Decimal::ONE,
        Decimal::new(100, 0),
        usd,
        PriceSign::Positive,
    )?;

    // 25.0049 is off the grid: a buy limit rounds down, and says so.
    let price = spec.round_price(Decimal::new(250_049, 4), Rounding::Down)?;
    let qty = spec.quantity(Decimal::new(8, 0))?;
    spec.check_order(price, qty)?;
    let cost = Money::settle(notional(price, qty).to_decimal()?, spec.settlement(), Rounding::HalfEven)?;
    assert_eq!(cost.amount(), Decimal::new(200_00, 2));

    // A session's first step: the initiator sends its Logon.
    let role = Role::Initiator {
        target: CompId::new("server")?,
        heartbeat: Heartbeat::from_secs(30)?,
    };
    let config = Arc::new(Config::new(CompId::new("client")?, role, Timeouts::default())?);
    let now = Timestamp::from_unix_millis(1_700_000_000_000);
    let session = Session::new(config, now);
    let (_session, actions) = step::<String>(&session, Event::Start { now });
    for action in actions {
        match action {
            Action::Send(msg) => println!("encode and write {msg:?}"),
            Action::Deliver(event) => println!("record {event:?}"),
            Action::Disconnect => println!("close the connection"),
        }
    }
    Ok(())
}
```

A complete acceptor over a Unix socket is the quick start of
[`session-uds`](rust/crates/session-uds/README.md). To build and test this repository:

```sh
cd rust
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The examples in this README run as doc-tests of the `instruments` crate.

The contract tests of `journal-postgres` and `outbox` need a database (the outbox also a NATS
server with JetStream), so they are `#[ignore]`d in the commands above. CI runs them in their own
job against service containers. To run them locally, with Docker and [`just`](https://just.systems):

```sh
just database-tests
```

It starts throwaway PostgreSQL and NATS containers, runs `cargo test -p journal-postgres -p outbox
-p projections-postgres -p facts-nats -p adapter-acceptance --locked -- --ignored --test-threads=1`
against them and stops them.

`adapter-acceptance` (in [`rust/tests`](rust/tests/adapters.rs)) is one end-to-end run of a node
over its adapters: an order is approved through the approval endpoint, sent to a fake connector
that loses its answer, asked about, filled over the broker, noticed and written to the audit log.

## How it works

The design of the node (its engines, ports, trading state, journal and base types) is in
[`docs/architecture.md`](docs/architecture.md). Events pass through a fixed chain, and only what
clears both checks reaches the venue:

```mermaid
flowchart LR
  data --> strategy --> risk --> controls --> execution --> portfolio
```

None of that chain is released yet. The building blocks fit into a program of your own like this:

```mermaid
flowchart LR
  program["your program"]
  program --- money["money<br/>values: Price, Quantity, Size, Notional, Money"]
  program --- instruments["instruments<br/>rules: InstrumentSpec, TickTable; InstrumentSet loaded at startup"]
  program --- clock["clock<br/>time: Timestamp, Clock, RealClock, SimulatedClock"]
  program --- access["venue-access<br/>access: ReadOnly by default; check the venue before constructing operations"]
  program --- session["session<br/>decisions: (session, event with the time) -> (session, actions)"]
  uds["session-uds<br/>I/O: socket, codec, deadlines, reconnect; feeds events, performs actions"] --> session
```

**money.** `Price`, `Quantity` and `Size` are fixed-point counts of 10⁻⁹; `Notional` is a
128-bit count of 10⁻¹⁸. `Money` and cash use `rust_decimal::Decimal`. No float holds an amount
(clippy denies `f32` and `f64` in the workspace). A `Currency` is a code and a scale chosen by
the program; `Money` carries its currency, and adding two currencies is an error. Arithmetic
is exact: a result that would need rounding is refused with a `MoneyError`. Explicit rounding
uses `round_to_step` or `Money::settle`, each with a `Rounding` mode. Keep totals unrounded and
settle once. `Price::from_decimal` and `Quantity::from_decimal` check representation only.
Prices range from −9 223 372 036.854775807 to +9 223 372 036.854775807; quantities are strictly
positive and `Size` allows zero. Conversion refuses excess precision or range without rounding.
`notional(price, quantity)` is infallible; call its fallible `to_decimal()` at the cash or
settlement boundary. All four value types convert to decimal text without trailing zeros.

**instruments.** `InstrumentSpec` holds the tick, lot, minimum notional, settlement currency and
price-sign rule. Construct grid-checked values with `spec.price(decimal)` and
`spec.quantity(decimal)`; `TickTable` holds an independent tiered price grid. `spec.round_price`
and `TickTable::round` require an explicit `Rounding` mode. `Instrument` groups an id and these
rules; `InstrumentSet` loads them at startup, refuses duplicate ids and returns borrowed entries
without allocating. `InstrumentError` owns rule failures and wraps numeric errors as
`Value(MoneyError)`.

**session.** The state machine does no I/O and reads no clock. Every `Event` carries the current
time, and `step` returns the next session and a list of `Action`s: messages to send, events to
record, and whether to disconnect. Every phase change is reported as an event, so the phase can
be rebuilt from the records. Because time is an argument, a test can drive an hour of heartbeats
in microseconds. The protocol and its limits are in the
[`session` README](rust/crates/session/README.md).

**session-uds.** The transport owns everything with side effects: the socket and its directory
checks, the peer's uid, the JSON codec, deadlines, reconnects and shutdown. It gets timestamps
through `clock::Clock` (a `RealClock` by default). It turns bytes and time into `session` events
and performs the actions `step` returns. Another transport can drive `session` the same way.

## Configuration

Settings are values passed to constructors; each refuses a value outside its bounds with an
error naming the option, and nothing is rounded or clamped.

**venue-access** (new in the unreleased workspace):

| Option | Type | Default | Accepted values |
|---|---|---|---|
| connection access | `Access` | `ReadOnly` | `read_only`, `read_write` |

Parse configuration strings with `str::parse::<venue_access::Access>()`; anything else returns
`InvalidAccess`. Before serving requests, compare the configured mode to the actual mode
reported by the venue with `configured.check_reported(reported)?`. A mismatch refuses startup
and names both values. Do not construct place, modify or cancel operations at all in read-only
mode; construct them only for a checked read-write connection. Safety gates remain separate
code rules, including allowing cancels while a read-write connection's gate is closed. The
[`venue-access` README](rust/crates/venue-access/README.md) contains tested configuration and
route-construction examples. The type does not itself enforce the application's route wiring.

**session** (`Config::new(me, role, timeouts)`):

| Option | Type | Default | Bounds |
|---|---|---|---|
| `Config::me` | `CompId` | required | 1 to 32 ASCII letters, digits, `-`, `_`, `.` |
| `Role::Initiator { target }` | `CompId` | required | as above; not `me` |
| `Role::Initiator { heartbeat }` | `Heartbeat` | required | whole seconds, 1 s to 3600 s |
| `Role::Acceptor { peers }` | `PeerSet` | required | at least one, no repeats, not `me` |
| `Role::Acceptor { heartbeats }` | `HeartbeatRange` | 1 s to 60 s | each end 1 s to 3600 s, min <= max |
| `Timeouts::with_logon` | `Duration` | 10 s | 1 s to 300 s |
| `Timeouts::with_logout` | `Duration` | 2 s | 100 ms to 60 s |
| `Timeouts::with_max_latency` | `Duration` | 120 s | 1 s to 3600 s |

**session-uds** (`TransportConfig::default()` and its `with_*` methods):

| Option | Default | Bounds | Meaning |
|---|---|---|---|
| `max_connections` | 8 | 1 to 1024 | connections the acceptor serves at once |
| `io_timeout` | 2 s | 10 ms to 60 s | bound on one connect, one write, the stale-socket probe |
| `tick` | 250 ms | 10 ms to 1 s | how often deadlines are checked |
| `reconnect` | 1 s to 30 s | each 10 ms to 1 h, min <= max | initiator's backoff between attempts |
| `accept_retry` | 100 ms to 5 s | each 10 ms to 1 h, min <= max | acceptor's backoff after a temporary `accept` error |
| heartbeat interval | set in `session`, not here | see the `session` table | the initiator's `heartbeat`; the acceptor takes the peer's Logon interval if within `heartbeats`; a silent peer is declared dead after 2.4 intervals |

The socket path, the `session` configuration and the application's codec go in an `Endpoint`.

**bus** takes its capacity, the number of messages one turn may append, through
`Queue::new(capacity)` (required, at least 1; refused if its memory cannot be reserved). Message
tags and subscribers are registered at start-up and then frozen.

**cache** takes required state-specific capacities through `Banks::try_new(&config)`. The state
owner validates sizes and reserves bounded storage for each bank; the kernel budgets both banks
and its other buffers before starting. There is no default capacity.

**timers** takes a required capacity through `Timers::try_new(capacity)`: the most timers, armed
or suspended, held at once. Its memory is reserved there. There is no default. A trading
calendar is data you pass to `Calendar::new`: a version, the coverage, the session intervals in
UTC and the instrument listings ([rules](rust/crates/timers/README.md#calendars)). Expected
bars, if you need them, are added with `Calendar::with_bars`
([rules](rust/crates/timers/README.md#expected-bars)). Execution phases are added with
`Calendar::with_phases`; there is no default and a phase you do not give is unavailable
([fields and rules](rust/crates/timers/README.md#execution-phases)).

**orders** takes no settings of its own for phases: every place and modify command names a
`PhaseId` (required; for example session 1, occurrence 20, `Continuous`).

**journal** takes required `Limits::new(max_outputs, manifest_bytes, snapshot_bytes)`. Output
capacity may be zero; both byte limits must be positive. Limits cover complete encoded documents;
each individual record has a fixed 16 KiB ceiling. There are no defaults. The in-memory
`MemoryStore` also takes a required `Capacity` (turns, bytes, obligations). Durable stores
implement the crate's [storage port](rust/crates/journal/README.md#storage-port).

**journal-postgres** takes an owned PostgreSQL session, a journal codec and the immutable
manifest. Apply the inbox, journal, snapshot and delivery migrations before opening; configure database
connection options in your application. To publish records, also apply the outbox migration and
open with a `Publication` (destination, event source and record-to-event function; no default)
([usage and runtime grants](rust/crates/journal-postgres/README.md)).

**inbox** takes a required nonzero `max_deliveries` limit (for example 3) and a caller-supplied
completed-failure count. Storage and alerting are supplied through transaction and poison-handler
ports ([contract](rust/crates/inbox/README.md)); there is no default retry limit.

**node** takes its message and output capacities and its subscriptions through `NodeConfig`, which
the lateness after which a timer firing is warned about and a timer burst limit (64 unless set).
It also holds a `StateConfig` with the timer capacity, your trading calendars and each engine
partition's configuration. All but the burst limit are required
([details](rust/crates/node/README.md#configuration)).

**node-runtime** takes the journal stream and manifest, its source tag, the journal's limits and the
ingress capacity, with no defaults ([details](rust/crates/node-runtime/README.md#configuration)).
`restore` takes the manifest and whether to start from the latest snapshot; shutdown takes your
deadline ([lifecycle](rust/crates/node-runtime/README.md#lifecycle)).
Its replay driver takes the original manifest and implementation manifest and the output source
tag; it uses the node's existing capacities and no live clock or
delivery ports ([replay](rust/crates/node-runtime/README.md#replay)).

**backtest** takes the node's setup (`NodeSetup`: the node's capacities, the audit monitor's
source tag, the engine sections below as given, the instrument definitions and the calendar) and
`RunSettings` for the run itself (start time, venue, fees, latency, operator and source tags).
There are no defaults ([settings](rust/crates/backtest/README.md#configuration)).

**portfolio** takes required `Limits` through `Book::new`: positions, open lots per position,
cash currencies, fee identities and waiting fees, each a `usize` of at least 1 (`waiting_fees` at
most `accounting_identities`). Their memory is reserved there. There is no default. Example:
`Limits { positions: 16, lots_per_position: 64, currencies: 4, accounting_identities: 64, waiting_fees: 16 }`
([details](rust/crates/portfolio/README.md#capacity)).

**money** has no settings: the program supplies its currencies (`Currency::new(code, scale)`:
1 to 8 upper-case ASCII letters or digits, scale at most 18).

**instruments** takes each instrument's rules through `InstrumentSpec`, and tiered grids as
`TickTable::new` pairs or `TickTable::parse` text
(`0:0.001;2:0.002;20:0.01`, at most `TickTable::MAX_STEPS` = 64 steps). Tick and lot
increments and tier edges must fit the price/quantity range with at most nine decimal places
(trailing zeros do not count).

**data-engine** takes `DataConfig`: the `data` settings below, read with serde (unknown keys are
refused), the instrument definitions of each revision and the resolved `timers::Calendar` whose
sessions, listings and expected bars judge each stream's age
([rules](rust/crates/data-engine/README.md)). A script compares this table with the settings'
schema in CI.

**risk-engine** takes `Settings`: the `risk` settings below, read with serde (unknown keys are
refused); `Settings::config` builds the partition's capacities and `Settings::policies` the rules; both reject what cannot work. A
script compares this table with the settings' schema in CI.

**connector-client** takes the `orders_client`, `data_client` and `session` settings below as
`ConnectorClientSettings` (read with serde, unknown keys are refused); `OrdersClient::connect`
takes its `orders_client` section, `DataClient::start` its `data_client` section,
`LivenessClient::start` its `session` section, and each refuses what cannot work ([details](rust/crates/connector-client/README.md)). `OrdersClient::connect` also refuses an
`orders_client.behaviour` that `execution.venues` does not repeat for the venue. A script
compares this table with the settings' schema in CI.

**closes-file** takes the `closes` settings below as `ClosesSettings` (read with serde,
unknown keys are refused); `ClosesSource::start` also takes the node's data state, and refuses a
source tag that a data reference names ([details](rust/crates/closes-file/README.md)). A script
compares this table with the settings' schema in CI.

**controls-engine** takes the `controls` settings below (register, principals, capacities,
detectors and approvals), read with serde (unknown keys are refused); `Settings::config` validates the register and the
principals and takes the risk rules the register must cover and your detector implementations, and a register that lacks a mandatory control, or has a required control without a
passing test of its configured version, is refused. A script compares this table with the settings'
schema in CI.

**projections-postgres** takes `enabled`, `batch`, `statement_timeout_ms` and `audit` (the `projections-postgres.*` rows below) as `Settings`
(read with serde, unknown keys are refused) ([details](rust/crates/projections-postgres/README.md)). A script compares this table with
the settings' schema in CI.

**facts-nats** takes the `facts.*` settings below, read with serde as `FactsSettings` (unknown keys
are refused) ([details](rust/crates/facts-nats/README.md)).

**approval-http** takes the `approval.*` settings below, read with serde as `ApprovalSettings`
(unknown keys are refused) ([details](rust/crates/approval-http/README.md)).

**strategy-engine** takes the `strategy` settings below, read with serde (unknown keys are
refused) ([rules](rust/crates/strategy-engine/README.md)). The application supplies the
implementations; the settings only register them.

**portfolio-engine** takes the `portfolio` settings below, read with serde (unknown keys are
refused) ([rules](rust/crates/portfolio-engine/README.md)).

**execution-engine** takes the `execution` settings below, read with serde (unknown keys are
refused) ([rules](rust/crates/execution-engine/README.md)).

### Configuration reference

| Option | Type | Meaning | Default | Example |
|---|---|---|---|---|
| `data.capacity` | object | limits checked at startup | required | see below |
| `data.capacity.instruments` | integer | most configured instruments (positive) | required | `10` |
| `data.capacity.revisions` | integer | most loaded instrument revisions (positive) | required | `2` |
| `data.capacity.streams` | integer | most streams, each holding one latest observation (positive) | required | `20` |
| `data.streams` | array | the streams admitted; not empty | required | see below |
| `data.streams[].source` | integer | source tag bound to the stream's ingress | required | `1` |
| `data.streams[].instrument` | string | instrument id | required | `ACME` |
| `data.streams[].revision` | integer | instrument revision selected at start; one per instrument | required | `1` |
| `data.streams[].kind` | one of `quote`, `trade`, `bar` | event kind | required | `quote` |
| `data.streams[].bar_interval` | integer | tag of the bar interval; required for bars, refused otherwise | none | `1` |
| `data.streams[].continuity` | one of `native`, `ingress_counter` | who numbers the records: the source, or the adapter (continuity from the adapter to the node only) | required | `native` |
| `data.streams[].generation` | integer | initial stream generation | required | `1` |
| `data.streams[].baseline_sequence` | integer | sequence number already seen; the next record is one above | required | `0` |
| `data.streams[].max_clock_skew` | integer | nanoseconds an event time may be ahead of its receive time, flagged | `0` | `1000000` |
| `data.streams[].venue` | string | venue whose session calendar governs a quote or trade stream, with the instrument's listing; refused for bars; required for quotes and trades | none | `XNAS` |
| `data.streams[].max_age` | integer | nanoseconds: a quote or trade this old or older in an open session is stale (positive); refused for bars; required for quotes and trades | none | `1000000000` |
| `data.streams[].bar_schedule` | integer | id of the calendar's expected-bar schedule of a bar stream; refused for quotes and trades; required for bars | none | `1` |
| `data.streams[].bar_grace` | integer | nanoseconds after an expected bar's close by which it must have arrived; bars only | `0` | `2000000000` |
| `data.streams[].bounds` | object | inclusive limits of an acceptable record | required | see below |
| `data.streams[].bounds.min_price` | string | lowest price, exact decimal | required | `1` |
| `data.streams[].bounds.max_price` | string | highest price, exact decimal | required | `1000` |
| `data.streams[].bounds.max_quantity` | string | largest quantity or bar volume, exact decimal | required | `10000` |
| `data.references` | array | the reference price of each instrument, at most one each; may be empty | required | see below |
| `data.references[].instrument` | string | instrument id | required | `ACME` |
| `data.references[].source` | integer | source of the supplying stream; there is no fallback | required | `1` |
| `data.references[].field` | one of `midpoint`, `trade_price`, `bar_close` | price taken: two-sided quote midpoint, trade price or bar close | required | `midpoint` |
| `data.references[].bar_interval` | integer | bar interval; required for `bar_close`, refused otherwise | none | `1` |
| `projections-postgres.enabled` | boolean | whether the composition runs the projector | `false` | `true` |
| `projections-postgres.batch` | integer | most journal records the projector applies in one transaction; a larger turn is applied alone (positive) | `500` | `500` |
| `projections-postgres.statement_timeout_ms` | integer | milliseconds bounding each projector statement; zero is refused (positive) | required | `10000` |
| `projections-postgres.audit` | object | the audit log | `{"enabled": false, "export_head": null, "kinds": ["approval", "approval_disposition", "hold", "operator_command", "control_finding", "control_decision", "manifest", "notice"], "max_lag": null}` | `{"enabled": true, "max_lag": 1000}` |
| `projections-postgres.audit.enabled` | boolean | whether the composition runs the audit log | `false` | `true` |
| `projections-postgres.audit.export_head` | string | file the chain head is appended to; none exports nothing | `null` | `/var/log/node/audit-head` |
| `projections-postgres.audit.kinds` | array | kinds recorded; the list is fixed and a narrower one is refused | `["approval", "approval_disposition", "hold", "operator_command", "control_finding", "control_decision", "manifest", "notice"]` | `["approval", "approval_disposition", "hold", "operator_command", "control_finding", "control_decision", "manifest", "notice"]` |
| `projections-postgres.audit.max_lag` | integer | most journal positions the log may be behind before it is a finding; required when the log is enabled (positive) | `null` | `1000` |
| `strategy.registrations` | array | the registered strategies, in ascending tag order; may be empty, which is observation-only operation | required | see below |
| `strategy.registrations[].tag` | integer | compact identity of the strategy; unique | required | `1` |
| `strategy.registrations[].implementation` | string | name of the implementation the application composes for the tag; not empty | required | `mean-reversion` |
| `strategy.registrations[].version` | integer | version of the implementation | required | `1` |
| `strategy.registrations[].state_schema_version` | integer | version of the layout of the strategy's state bytes; a snapshot of another version is refused | required | `1` |
| `strategy.registrations[].accounts` | array | venue and account pairs the strategy may trade in; not empty | required | `[{"venue": "XNAS", "account": "main"}]` |
| `strategy.registrations[].accounts[].venue` | string | venue id | required | `XNAS` |
| `strategy.registrations[].accounts[].account` | string | account id | required | `main` |
| `strategy.registrations[].instruments` | array | instrument ids the strategy may trade and receives data for; not empty | required | `["ACME"]` |
| `strategy.registrations[].closing_auction` | boolean | whether the strategy may propose closing-auction orders | `false` | `true` |
| `strategy.registrations[].parameters` | object | immutable text parameters of the implementation | `{}` | `{"depth": "5"}` |
| `strategy.registrations[].capacity` | object | what the strategy may hold, reserved at startup | required | see below |
| `strategy.registrations[].capacity.state_bytes` | integer | bytes of the strategy's own state (positive) | required | `64` |
| `strategy.registrations[].capacity.pending` | integer | order facts waiting for a deferred callback (positive) | required | `8` |
| `strategy.registrations[].capacity.timers` | integer | timers the strategy owns, besides its notification timer (positive, below 65535) | required | `2` |
| `strategy.registrations[].capacity.emissions` | integer | most requests of one callback: intents, timers, holds and refusals (positive) | required | `8` |
| `risk.capacity` | object | limits checked at startup | required | see below |
| `risk.capacity.reservations` | integer | most working-order reservations held at once; a full table refuses a new order (positive) | required | `1024` |
| `risk.capacity.positions` | integer | most `(strategy, instrument)` pairs with booked totals (positive) | required | `256` |
| `risk.capacity.windows` | array | usage windows, at most one per scope; may be empty | required | see below |
| `risk.capacity.windows[].scope` | one of `node`, `account`, `strategy`, `instrument` | what the window covers; it needs the fields named for it, and no others | required | `node` |
| `risk.capacity.windows[].venue` | string | venue id; for `account` | none | `V1` |
| `risk.capacity.windows[].account` | string | account id; for `account` | none | `A1` |
| `risk.capacity.windows[].strategy` | integer | strategy registration number; for `strategy` | none | `1` |
| `risk.capacity.windows[].instrument` | string | instrument id; for `instrument` | none | `ACME` |
| `risk.capacity.windows[].retention` | integer | nanoseconds an admission stays; the longest window that can be asked about (positive) | required | `60000000000` |
| `risk.capacity.windows[].entries` | integer | most unexpired admissions; a full window refuses, nothing is evicted (positive) | required | `10000` |
| `risk.policy_version` | integer | version recorded in every proof, naming the rules it was checked under | required | `1` |
| `risk.policies` | array | the rules, applied in scope order (node first) then rule number; not empty | required | see below |
| `risk.policies[].rule` | integer | rule number, unique; named in every refusal it causes | required | `1` |
| `risk.policies[].scope` | one of `node`, `account`, `strategy`, `instrument` | what the rule covers; it needs the same fields as a window of that scope, and no others | required | `node` |
| `risk.policies[].venue` | string | venue id; for `account` | none | `V1` |
| `risk.policies[].account` | string | account id; for `account` | none | `A1` |
| `risk.policies[].strategy` | integer | strategy registration number; for `strategy` | none | `1` |
| `risk.policies[].instrument` | string | instrument id; for `instrument` | none | `ACME` |
| `risk.policies[].instruments` | array | instruments the rule covers; an order for an instrument no rule covers is refused (not empty) | required | `["ACME"]` |
| `risk.policies[].allowed_order_types` | array | order kinds allowed; empty denies every order | required | `["limit"]` |
| `risk.policies[].allowed_phases` | array | execution phases allowed; empty denies every order | required | `["continuous"]` |
| `risk.policies[].position_rule` | one of `long_only`, `long_short` | `long_only` keeps the position at or above zero even if every open sell fills | required | `long_only` |
| `risk.policies[].max_position` | string | largest absolute position per instrument, zero or above | required | `"1000"` |
| `risk.policies[].max_order_quantity` | string | largest quantity of one order per instrument, zero or above | required | `"100"` |
| `risk.policies[].max_order_notional` | array | largest absolute price times quantity of one order, per currency; a currency not listed allows none | required | `[{"currency": "USD", "scale": 2, "amount": "50000"}]` |
| `risk.policies[].max_order_notional[].currency` | string | currency code | required | `USD` |
| `risk.policies[].max_order_notional[].scale` | integer | decimal places the currency settles in | required | `2` |
| `risk.policies[].max_order_notional[].amount` | string | decimal number, zero or above: largest absolute order value in the currency | required | `"50000"` |
| `risk.policies[].period` | object | caps on the admissions of the rolling window `(now - window, now]` plus this order: `window` in nanoseconds (positive, kept by a usage window of the same scope), `quantity` per instrument, `notional` per currency like `max_order_notional` | required | `{"window": 60000000000, "quantity": "500", "notional": [{"currency": "USD", "scale": 2, "amount": "100000"}]}` |
| `risk.policies[].period.window` | integer | nanoseconds of the rolling window; positive and kept by a usage window of the same scope | required | `60000000000` |
| `risk.policies[].period.quantity` | string | decimal number: most quantity admitted per instrument in the window, this order included | required | `"500"` |
| `risk.policies[].period.notional` | array | most absolute order value admitted per currency in the window; a currency not listed allows none | required | see below |
| `risk.policies[].period.notional[].currency` | string | currency code | required | `USD` |
| `risk.policies[].period.notional[].scale` | integer | decimal places the currency settles in | required | `2` |
| `risk.policies[].period.notional[].amount` | string | decimal number, zero or above: window total | required | `"50000"` |
| `risk.policies[].collar_distance` | string | largest absolute distance of a limit price from the reference price, zero or above | required | `"5"` |
| `risk.policies[].rate` | object | most admissions in the rolling window, this one included; `window` as in `period` | required | `{"window": 1000000000, "max": 10}` |
| `risk.policies[].rate.window` | integer | nanoseconds of the rolling window; positive and kept by a usage window of the same scope | required | `1000000000` |
| `risk.policies[].rate.max` | integer | most admissions in the window, this one included | required | `10` |
| `risk.policies[].max_exposure` | object | caps on the worst case of positions and reservations: the larger absolute endpoint of an instrument's possible position, and gross value per currency | required | `{"quantity": "1000", "notional": [{"currency": "USD", "scale": 2, "amount": "200000"}]}` |
| `risk.policies[].max_exposure.quantity` | string | decimal number: largest absolute endpoint of an instrument's possible position | required | `"1000"` |
| `risk.policies[].max_exposure.notional` | array | gross value cap per currency; a currency not listed allows none | required | see below |
| `risk.policies[].max_exposure.notional[].currency` | string | currency code | required | `USD` |
| `risk.policies[].max_exposure.notional[].scale` | integer | decimal places the currency settles in | required | `2` |
| `risk.policies[].max_exposure.notional[].amount` | string | decimal number, zero or above: gross value cap | required | `"50000"` |
| `controls.capacity` | object | limits checked at startup | required | see below |
| `controls.timer_lateness` | integer | nanoseconds a detector's timer may fire late; later than that halts the node until an operator releases it | required | `1000000000` |
| `controls.detectors` | array | read-only detectors (none when absent), each with a detective register entry that `controls` enforces; the entry holds its version, test evidence and, for a `timer` trigger, its period | none | see below |
| `controls.detectors[].id` | integer | the id of its register entry | required | `20` |
| `controls.detectors[].implementation` | string | the name of the implementation your application registers, in the register entry's version, or the built-in `cross_source_price` (version 1) | required | `my-detector` |
| `controls.detectors[].scopes` | array | what it sees and may restrict; `node` covers everything; not empty | required | `[{"scope": "node"}]` |
| `controls.detectors[].scopes[].scope` | one of `node`, `account`, `strategy`, `instrument` | as for a principal's scope | required | `node` |
| `controls.detectors[].scopes[].venue` | string | venue id; for `account` | none | `V1` |
| `controls.detectors[].scopes[].account` | string | account id; for `account` | none | `A1` |
| `controls.detectors[].scopes[].strategy` | integer | strategy registration number; for `strategy` | none | `1` |
| `controls.detectors[].scopes[].instrument` | string | instrument id; for `instrument` | none | `ACME` |
| `controls.detectors[].subscriptions` | array | any of `data`, `quality`, `accounting`, `order`, `control`; needed unless the register entry runs on a timer | none | `["quality"]` |
| `controls.detectors[].parameters` | object | immutable named strings the implementation reads | `{}` | `{"limit": "5"}` |
| `controls.detectors[].state_schema_version` | integer | version of the layout of its state; a snapshot of another is refused | required | `1` |
| `controls.detectors[].restriction` | one of `reduce_only`, `halt` | the strictest hold its findings may ask for | required | `halt` |
| `controls.detectors[].release` | one of `condition`, `operator` | how its holds are released | required | `operator` |
| `controls.detectors[].capacity` | object | preallocated storage | required | see below |
| `controls.detectors[].capacity.state_bytes` | integer | bytes of state kept for it; required for your own detector, refused for `cross_source_price`, which sizes its own | none | `64` |
| `controls.detectors[].capacity.max_findings` | integer | most outcomes of one evaluation; more fails the turn (positive; at least 2 for `cross_source_price`) | required | `4` |
| `controls.detectors[].capacity.pending_comparisons` | integer | for `cross_source_price` only, and required there: expected closes that can wait for their other bar at once; one more fails the turn (positive) | none | `4` |
| `controls.detectors[].price_comparison` | object | the built-in comparison of two sources' bars; required for `cross_source_price`, refused for any other implementation. It needs `data` in `subscriptions`, a scope that covers the instrument, an `on_fact` register entry and `state_schema_version` 1 | none | `{"sources": [1, 2], "instrument": "ACME", "bar_interval": 1, "field": "close", "threshold": "0.05", "grace": 60000000000}` |
| `controls.detectors[].price_comparison.sources` | array | two distinct source stream tags, each with a bar stream in `data.streams` of the instrument and interval, both on one bar schedule | required | `[1, 2]` |
| `controls.detectors[].price_comparison.instrument` | string | instrument id | required | `ACME` |
| `controls.detectors[].price_comparison.bar_interval` | integer | the bar interval's number | required | `1` |
| `controls.detectors[].price_comparison.field` | one of `open`, `high`, `low`, `close` | the price compared | required | `close` |
| `controls.detectors[].price_comparison.threshold` | string | decimal price distance, zero or above; a larger one is a finding, an equal one passes | required | `"0.05"` |
| `controls.detectors[].price_comparison.grace` | integer | nanoseconds after the expected close at which a pair without two usable bars is a finding | required | `60000000000` |
| `controls.approval_policy` | array | who must approve before an order is sent, per scope; the strictest of the entries covering an order applies, and an order none covers needs `each_order` (the default when absent) | none | see below |
| `controls.approval_policy[].scope` | object | what the entry covers; as for a principal's scope | required | `{"scope": "node"}` |
| `controls.approval_policy[].scope.scope` | one of `node`, `account`, `strategy`, `instrument` | as for a principal's scope | required | `node` |
| `controls.approval_policy[].scope.venue` | string | venue id; for `account` | none | `V1` |
| `controls.approval_policy[].scope.account` | string | account id; for `account` | none | `A1` |
| `controls.approval_policy[].scope.strategy` | integer | strategy registration number; for `strategy` | none | `1` |
| `controls.approval_policy[].scope.instrument` | string | instrument id; for `instrument` | none | `ACME` |
| `controls.approval_policy[].policy` | one of `each_order`, `each_activation`, `none` | `each_order` approves every order, `each_activation` the scope's current permission epoch, `none` removes this step only, never a mandatory hold or check | required | `each_activation` |
| `controls.approval_ttl` | integer | nanoseconds an approval request, and an activation it grants, lasts; positive, and required unless the policy sets `none` for the node and nothing stricter | none | `300000000000` |
| `controls.capacity.approvals` | integer | most approval requests remembered at once, decided ones included until they run out; a full table fails the turn (positive where approval is enabled) | `0` | `64` |
| `controls.capacity.holds` | integer | most ordinary holds in force at once; a full table refuses a new hold and the turn faults. The startup hold and the kernel's fault hold have slots of their own (positive) | required | `64` |
| `controls.register` | array | every control and risk rule, one entry each; it must hold each mandatory control once | required | see below |
| `controls.register[].id` | integer | the control's number, unique | required | `1` |
| `controls.register[].risk` | integer | the application's number of the risk it covers | required | `1` |
| `controls.register[].kind` | one of `preventative`, `detective` | whether it stops an action or finds a condition | required | `preventative` |
| `controls.register[].owner` | integer | tag of the accountable owner; zero is no owner and is refused | required | `7` |
| `controls.register[].enforcer` | one of `data`, `risk`, `controls`, `execution`, `portfolio` | the engine that enforces it; a mandatory control is enforced by `controls` | required | `controls` |
| `controls.register[].mandatory` | one of `startup_reconciliation`, `session`, `reference_data`, `holds`, `approval`, `command_deadline` | marks one of the six mandatory preventative controls | none | `holds` |
| `controls.register[].risk_rule` | integer | for a pre-trade rule that risk enforces: its rule number, so the register covers it; once per rule, `risk` enforcer only | none | `1` |
| `controls.register[].trigger` | one of `both_barriers`, `per_order`, `on_fact`, `timer` | when it runs | required | `both_barriers` |
| `controls.register[].period` | integer | nanoseconds between runs; for `timer` only, and required there (positive) | none | `60000000000` |
| `controls.register[].evidence_schema` | integer | number of the schema of the evidence it leaves (positive) | required | `1` |
| `controls.register[].evidence_version` | integer | version of that schema (positive) | required | `1` |
| `controls.register[].version` | integer | the implementation version that is configured | required | `3` |
| `controls.register[].required` | boolean | whether activation needs a passing test of `version`; mandatory controls always do | required | `true` |
| `controls.register[].last_test` | object | the last test of one version of the control; absent is not tested | none | see below |
| `controls.register[].last_test.test` | integer | the test's identity | required | `9` |
| `controls.register[].last_test.version` | integer | the control version it tested; a pass for another version is not evidence | required | `3` |
| `controls.register[].last_test.passed` | boolean | the result | required | `true` |
| `controls.register[].last_test.at` | integer | when it ran, Unix nanoseconds | required | `1700000000000000000` |
| `controls.principals` | array | authenticated principals and their rights; there is no unauthenticated fallback, and one must be able to release a hold at node scope | required | see below |
| `controls.principals[].tag` | integer | the principal's tag, unique | required | `1` |
| `controls.principals[].roles` | array | any of `approve_order`, `activate`, `release_hold`, `halt_cancel`, `attest_accounting`; not empty | required | `["release_hold"]` |
| `controls.principals[].scopes` | array | where the roles apply; `node` covers every scope, any other only itself; not empty | required | `[{"scope": "node"}]` |
| `controls.principals[].scopes[].scope` | one of `node`, `account`, `strategy`, `instrument` | what the scope covers; it needs the fields named for it, and no others | required | `node` |
| `controls.principals[].scopes[].venue` | string | venue id; for `account` | none | `V1` |
| `controls.principals[].scopes[].account` | string | account id; for `account` | none | `A1` |
| `controls.principals[].scopes[].strategy` | integer | strategy registration number; for `strategy` | none | `1` |
| `controls.principals[].scopes[].instrument` | string | instrument id; for `instrument` | none | `ACME` |
| `execution.id_namespace` | string | start of every command id; 1 to 15 visible ASCII characters | required | `node-a` |
| `execution.command_ttl` | integer | longest a command may live, nanoseconds (at least one millisecond) | required | `5000000000` |
| `execution.capacity` | object | limits reserved at startup | required | see below |
| `execution.capacity.orders` | integer | most orders held, closed ones included until they may be reclaimed (positive) | required | `10000` |
| `execution.capacity.report_rows` | integer | most order and execution rows of one order report that are staged; more makes the report incomplete (positive) | required | `10000` |
| `execution.capacity.report_step` | integer | most rows and orders of an order report compared in one turn; the rest follows in later turns (positive) | required | `100` |
| `execution.capacity.sweep_step` | integer | most orders of a kill's sweep that one turn requests cancels for; the rest follows in later turns (positive) | required | `100` |
| `execution.ledger` | object | the memory of applied executions | required | see below |
| `execution.ledger.capacity` | integer | most executions remembered within the retention (positive) | required | `100000` |
| `execution.ledger.retention` | integer | nanoseconds from its execution time an execution is remembered; an older one is refused (positive) | required | `86400000000000` |
| `execution.closed_order_retention` | integer | nanoseconds a closed order is kept after anything about it was last taken, and so how late a fee for it may be confirmed; at least `execution.ledger.retention` ([when it leaves](docs/architecture.md#reclaiming-closed-orders)) | `null` | `604800000000000` |
| `execution.venues` | array | the declared behaviour of each venue, each once; a venue not listed guarantees nothing, so no command to it is found safe to send again | none | `[{"venue": "V1", "behaviour": {"duplicate_send": "idempotent"}}]` |
| `execution.venues[].venue` | string | venue id | required | `V1` |
| `execution.venues[].behaviour` | object | what the venue guarantees; copy the venue's `orders_client.behaviour` | required | `{"duplicate_send": "refused", "absence_is_final": true}` |
| `execution.venues[].behaviour.duplicate_send` | one of `idempotent`, `refused` | how a repeated command id is answered; only `idempotent` makes a resend safe, since a refusal of a second send would read as a refusal of the command | required | `idempotent` |
| `execution.venues[].behaviour.absence_is_final` | boolean | a command the venue has not seen can never take effect later, which makes a resend safe | `false` | `true` |
| `portfolio.books` | array | one book per venue and account; not empty | required | see below |
| `portfolio.books[].venue` | string | venue id | required | `XNAS` |
| `portfolio.books[].account` | string | account id | required | `main` |
| `portfolio.books[].opening_cash` | array | the cash the book opens with, one entry per currency; an empty list is zero cash | required | `[{"currency": "USD", "scale": 2, "amount": "10000"}]` |
| `portfolio.books[].opening_cash[].currency` | string | currency code | required | `USD` |
| `portfolio.books[].opening_cash[].scale` | integer | decimal places the currency settles in | required | `2` |
| `portfolio.books[].opening_cash[].amount` | string | decimal number; may be negative | required | `"10000"` |
| `portfolio.books[].limits` | object | what the book may hold, reserved at startup | required | see below |
| `portfolio.books[].limits.positions` | integer | most instruments with a position, flat ones included (positive) | required | `100` |
| `portfolio.books[].limits.lots_per_position` | integer | most open FIFO lots in one position (positive) | required | `64` |
| `portfolio.books[].limits.currencies` | integer | most cash currencies, opening ones included (positive) | required | `4` |
| `portfolio.books[].accounting_sources` | array | which input sources may report which fees, cash movements and execution confirmations of the book; an empty list accepts none | required | `[{"source": 2, "kinds": ["fee", "deposit"]}]` |
| `portfolio.books[].accounting_sources[].source` | integer | source tag the input port gives its inputs; each once per book | required | `2` |
| `portfolio.books[].accounting_sources[].kinds` | array | what the source may report, of `fee`, `deposit`, `withdrawal`, `interest`, `dividend`, `charge`, `confirmation`, `foreign_evidence`; not empty, each once; `confirmation` only alone | required | `["fee", "deposit"]` |
| `portfolio.accounting_capacity` | integer | most fees and cash movements each book remembers; none is evicted (positive) | required | `10000` |
| `portfolio.waiting_fee_capacity` | integer | most fees each book holds waiting for their execution (positive, at most `accounting_capacity`) | required | `100` |
| `portfolio.fee_execution_grace` | integer | nanoseconds from its first admission a fee may wait for its execution before it is overdue and its account is asked to halt (positive) | required | `60000000000` |
| `portfolio.report_max_age` | integer | nanoseconds from a report's cutoff its agreement lasts; at the end the account is asked to halt unless a later report agreed (positive) | required | `300000000000` |
| `portfolio.capacity` | object | what each book reserves for reports, and the work of one turn | required | see below |
| `portfolio.capacity.report_rows` | integer | most position, cash and execution rows of one report together (positive); a longer report is incomplete | required | `1000` |
| `portfolio.capacity.comparison_step` | integer | most comparison steps of one turn; the rest continues in later turns (positive) | required | `100` |
| `portfolio.capacity.foreign_evidence` | integer | most executions a book keeps foreign evidence for; none is evicted (positive) | required | `100` |
| `orders_client` | object | the client of the connector's order interface | required | see below |
| `orders_client.endpoint` | string | the connector's order interface; `https`, or `http` to a loopback address | required | `http://127.0.0.1:9000` |
| `orders_client.auth` | object | how the client authenticates | required | `{"token_file": "/srv/example/connector.token"}` |
| `orders_client.auth.token_file` | string | file holding the bearer token, not readable by group or others; read once at start | required | `/srv/example/connector.token` |
| `orders_client.send_timeout` | integer | milliseconds bounding one place, modify or cancel call, and the access check at start; above zero | required | `5000` |
| `orders_client.access` | one of `read_only`, `read_write` | access the connector is expected to report; a mismatch stops startup | required | `read_write` |
| `orders_client.query_timeout` | integer | milliseconds bounding everything done for one query, retries and `busy` waits included; above zero | required | `10000` |
| `orders_client.query_endpoint` | string | the connector's execution interface, which queries read (`endpoint` if absent); `https`, or `http` to a loopback address | null | `http://127.0.0.1:9002` |
| `orders_client.query_retry` | object | how a failed read of a query is tried again; a send never is | {"max_attempts": 3, "max_backoff": 30000, "min_backoff": 1000} | `{}` |
| `orders_client.query_retry.max_attempts` | integer | calls of one read, the first included; `busy` answers are not counted; above zero | 3 | `3` |
| `orders_client.query_retry.min_backoff` | integer | milliseconds no backoff or `busy` wait is shorter than; above zero | 1000 | `1000` |
| `orders_client.query_retry.max_backoff` | integer | milliseconds no backoff exceeds; at least `min_backoff` | 30000 | `30000` |
| `orders_client.behaviour` | object | what the venue behind the connector guarantees | required | `{"duplicate_send": "idempotent"}` |
| `orders_client.behaviour.duplicate_send` | one of `idempotent`, `refused` | how a command sent again under the same command id is answered | required | `idempotent` |
| `orders_client.behaviour.absence_is_final` | boolean | the connector's lookup sees every order it ever accepted, so one it does not find can never take effect | false | `false` |
| `data_client` | object | the client of the connector's data interface | null | see below |
| `data_client.endpoint` | string | the connector's data interface; `https`, or `http` to a loopback address | required | `http://127.0.0.1:9001` |
| `data_client.auth` | object | how the client authenticates | required | `{"token_file": "/srv/example/connector.token"}` |
| `data_client.auth.token_file` | string | file holding the bearer token, not readable by group or others; read once at start | required | `/srv/example/connector.token` |
| `data_client.request_timeout` | integer | milliseconds bounding one call; above zero | required | `5000` |
| `data_client.deadline` | integer | milliseconds bounding everything done for one bar of one stream, waits included; above zero | required | `300000` |
| `data_client.retry` | object | how a failed read is tried again | {"max_attempts": 3, "max_backoff": 30000, "min_backoff": 1000} | `{}` |
| `data_client.retry.max_attempts` | integer | calls of one read, the first included; `busy` answers are not counted; above zero | 3 | `3` |
| `data_client.retry.min_backoff` | integer | milliseconds no backoff or `busy` wait is shorter than; the backoff doubles from it, with jitter; above zero | 1000 | `1000` |
| `data_client.retry.max_backoff` | integer | milliseconds no backoff exceeds; at least `min_backoff` | 30000 | `30000` |
| `data_client.streams` | array | the bar streams to ask for; at least one | required | see below |
| `data_client.streams[].source` | integer | source tag the bars carry | required | `1` |
| `data_client.streams[].instrument` | string | instrument id | required | `ACME` |
| `data_client.streams[].revision` | integer | instrument definition the bars are built under | required | `1` |
| `data_client.streams[].bar_interval` | integer | interval identity of the node's data stream | required | `1` |
| `data_client.streams[].bar_schedule` | integer | calendar bar schedule of daily bars | required | `1` |
| `data_client.streams[].delay` | integer | milliseconds after a bar's close before it is asked for | 0 | `600000` |
| `data_client.streams[].conid` | integer | the connector's contract id | required | `1001` |
| `data_client.streams[].symbol` | string | symbol the connector must report for the contract | required | `ACME` |
| `data_client.streams[].exchange` | string | exchange asked | "SMART" | `SMART` |
| `data_client.streams[].bars_of` | one of `adjusted_last`, `trades`, `midpoint` | what the bars report | "adjusted_last" | `trades` |
| `data_client.streams[].date_offset_minutes` | integer | minutes added to a bar's close before its UTC date is taken as the connector's date | 0 | `-300` |
| `session` | object | the liveness link to the connector | null | see below |
| `session.endpoint` | string | the Unix socket the connector accepts the session on | required | `/srv/example/run/connector.sock` |
| `session.heartbeat` | integer | milliseconds between heartbeats, in whole seconds from 1000 to 3600000 | required | `5000` |
| `session.timeout` | integer | milliseconds bounding the logon of each connection, from 1000 to 300000 | required | `10000` |
| `session.venue` | string | the venue whose status the facts report | required | `V1` |
| `session.source` | integer | source tag the facts carry | required | `4` |
| `session.node_id` | string | the node's session id | "node" | `node` |
| `session.connector_id` | string | the connector's session id; not `node_id` | "connector" | `connector` |
| `notify.url` | string | where notices are posted; https, or http only to a loopback address | required | `http://127.0.0.1:8080/notices` |
| `notify.timeout` | integer | milliseconds to wait for one post to be answered (positive) | required | `5000` |
| `notify.min_severity` | one of `info`, `warning`, `critical` | notices below this severity are not posted | "warning" | `warning` |
| `notify.token_file` | string | path of a file holding the bearer token the receiver expects, read once at start | none | `/run/secrets/notify-token` |
| `approval.listen` | string | address and port the endpoint listens on; loopback only (put a TLS proxy in front for others) | required | `127.0.0.1:8471` |
| `approval.principals` | array | the signing credentials; the node's `controls.principals` still decides rights | required | see below |
| `approval.principals[].name` | string | what a request names in `approval-credential`; distinct | required | `operator-a` |
| `approval.principals[].key_file` | string | file holding the base64 of the 32-byte Ed25519 public key, writable by its owner only, read once at start | required | `/srv/example/operator-a.pub` |
| `approval.principals[].principal_tag` | integer | the node's tag for the principal | required | `1` |
| `approval.principals[].scopes` | array | the scopes a request of this credential may name; `node` lets it name any | required | `[{"scope": "node"}]` |
| `approval.principals[].scopes[].scope` | one of `node`, `account`, `strategy`, `instrument` | as in `controls.principals` | required | `account` |
| `approval.principals[].scopes[].venue` | string | venue id; for `account` | none | `V1` |
| `approval.principals[].scopes[].account` | string | account id; for `account` | none | `A1` |
| `approval.principals[].scopes[].strategy` | integer | strategy registration number; for `strategy` | none | `1` |
| `approval.principals[].scopes[].instrument` | string | instrument id; for `instrument` | none | `ACME` |
| `approval.max_age` | integer | longest accepted age of a signed request, milliseconds (positive, at most 365 days); it does not bound how long the decision is valid | `60000` | `60000` |
| `approval.validity` | integer | milliseconds after its signing for which a decision that states no `valid_until_ms` is valid (positive, at most 365 days) | `300000` | `300000` |
| `approval.publisher` | string | the `source` of the envelopes; the `name` of the endpoint's entry in `facts.publishers` | required | `approvals` |
| `approval.subject` | string | subject the envelopes are published on; the broker must permit it to the endpoint alone | required | `facts.approvals` |
| `approval.broker` | object | the message broker | required | `{"urls": ["nats://127.0.0.1:4222"]}` |
| `approval.broker.urls` | array | message broker addresses, as `facts.urls` | required | `["nats://127.0.0.1:4222"]` |
| `approval.broker.user` | string | broker user name; without it the secret is used as a token | none | `approvals` |
| `approval.broker.secret_file` | string | file holding the password or token, readable by its owner only | none | `/run/secrets/approvals` |
| `approval.publish_timeout` | integer | milliseconds to wait for the broker to confirm a publish (positive) | `5000` | `5000` |
| `facts.urls` | array | message broker addresses, `tls://`; `nats://` only to loopback, and no credentials in an address | required | `["nats://127.0.0.1:4222"]` |
| `facts.stream` | string | JetStream stream the publishers write to; it must exist | required | `FACTS` |
| `facts.consumer` | string | durable consumer name; created or updated on connect | required | `node` |
| `facts.publishers` | array | the publishers; no two share a name or overlap in subjects | required | `[{"name": "connector", "subject": "facts.connector", "source_tag": 1}]` |
| `facts.publishers[].name` | string | the `source` of its envelopes | required | `connector` |
| `facts.publishers[].subject` | string | subject it publishes on, itself or below; the broker must permit it to this publisher alone | required | `facts.connector` |
| `facts.publishers[].source_tag` | integer | the node's tag for it | required | `1` |
| `facts.unknown_source_tag` | integer | tag under which a delivery on another subject is parked; no publisher may have it | `0` | `0` |
| `facts.max_deliveries` | integer | failed attempts before a delivery is parked (positive) | `5` | `5` |
| `facts.ack_wait` | integer | milliseconds before an unacknowledged delivery returns (positive) | required | `30000` |
| `facts.user` | string | broker user name; without it the secret is used as a token | none | `node` |
| `facts.secret_file` | string | file holding the password or token, readable by its owner only | none | `/run/secrets/facts` |
| `closes.path` | string | the CSV file of closes | required | `/srv/example/closes.csv` |
| `closes.source_tag` | integer | source tag the bars carry; no other stream and no data reference may use it | required | `3` |
| `closes.instruments` | object | instrument id of each symbol the file may name; not empty, no instrument twice | required | `{"ACME": "ACME"}` |
| `closes.field` | string | column that holds the closing price | required | `close` |
| `closes.poll_interval` | integer | milliseconds between two reads of the file; above zero | 60000 | `60000` |
| `closes.max_rows` | integer | most rows the file may hold, the header not counted; above zero | required | `10000` |
| `example-strategies.journal` | object | room of the in-memory journal of a backtest run | required | see below |
| `example-strategies.journal.turns` | integer | most turns the run may commit | required | `512` |
| `example-strategies.journal.bytes` | integer | room for their encoded documents, in bytes | required | `4194304` |
| `example-strategies.journal.obligations` | integer | most commands the run may send | required | `64` |
| `example-strategies.parameters` | object | text parameters of a `moving_average_crossover` registration, `strategy.registrations[].parameters` | required | see below |
| `example-strategies.parameters.venue` | string | venue of the account to trade | required | `V1` |
| `example-strategies.parameters.account` | string | account to trade; the registration must list it | required | `A1` |
| `example-strategies.parameters.instrument` | string | instrument to trade; the registration must list it | required | `ACME` |
| `example-strategies.parameters.fast` | string | closes in the fast mean, at least 1 | required | `2` |
| `example-strategies.parameters.slow` | string | closes in the slow mean, more than `fast` | required | `4` |
| `example-strategies.parameters.quantity` | string | quantity to buy, an exact decimal above zero | required | `10` |
| `example-strategies.parameters.session` | string | session of the calendar whose continuous phase the orders are for | required | `1` |
| `example-strategies.parameters.occurrence` | string | occurrence of that session | required | `1` |
| `example-strategies.parameters.order_ttl` | string | nanoseconds an order may work, above zero | required | `15000000000` |
| `example-strategies.reversion_parameters` | object | text parameters of a `midpoint_mean_reversion` registration, `strategy.registrations[].parameters` | required | see below |
| `example-strategies.reversion_parameters.venue` | string | venue of the account to trade | required | `V1` |
| `example-strategies.reversion_parameters.account` | string | account to trade; the registration must list it | required | `A1` |
| `example-strategies.reversion_parameters.instrument` | string | instrument to trade; the registration must list it | required | `ACME` |
| `example-strategies.reversion_parameters.window` | string | quote midpoints in the mean, at least 2 | required | `4` |
| `example-strategies.reversion_parameters.tick` | string | price of one tick, an exact decimal above zero | required | `0.01` |
| `example-strategies.reversion_parameters.ticks` | string | ticks the ask must be more than below the mean to buy, at least 0 | required | `2` |
| `example-strategies.reversion_parameters.quantity` | string | quantity to buy, an exact decimal above zero | required | `10` |
| `example-strategies.reversion_parameters.session` | string | session of the calendar whose continuous phase the orders are for | required | `1` |
| `example-strategies.reversion_parameters.occurrence` | string | occurrence of that session | required | `1` |
| `example-strategies.reversion_parameters.order_ttl` | string | nanoseconds an order may work, above zero | required | `3000000000` |

An example of the whole `data` section:

```json
{
  "capacity": {"instruments": 10, "revisions": 2, "streams": 20},
  "streams": [
    {"source": 1, "instrument": "ACME", "revision": 1, "kind": "quote",
     "continuity": "native", "generation": 1, "baseline_sequence": 0,
     "venue": "XNAS", "max_age": 1000000000,
     "bounds": {"min_price": "1", "max_price": "1000", "max_quantity": "10000"}}
  ],
  "references": [{"instrument": "ACME", "source": 1, "field": "midpoint"}]
}
```

An example of the `strategy` section:

```json
{
  "registrations": [
    {"tag": 1, "implementation": "mean-reversion", "version": 1, "state_schema_version": 1,
     "accounts": [{"venue": "XNAS", "account": "main"}], "instruments": ["ACME"],
     "parameters": {"depth": "5"},
     "capacity": {"state_bytes": 64, "pending": 8, "timers": 2, "emissions": 8}}
  ]
}
```

An example of the whole `portfolio` section:

```json
{
  "books": [
    {"venue": "XNAS", "account": "main",
     "opening_cash": [{"currency": "USD", "scale": 2, "amount": "10000"}],
     "limits": {"positions": 100, "lots_per_position": 64, "currencies": 4},
     "accounting_sources": [{"source": 2, "kinds": ["fee", "deposit", "withdrawal"]}]}
  ],
  "accounting_capacity": 10000,
  "waiting_fee_capacity": 100,
  "fee_execution_grace": 60000000000,
  "report_max_age": 300000000000,
  "capacity": {"report_rows": 1000, "comparison_step": 100, "foreign_evidence": 100}
}
```

An example of the whole `risk` section:

```json
{
  "capacity": {
    "reservations": 1024,
    "positions": 256,
    "windows": [{"scope": "node", "retention": 60000000000, "entries": 10000}]
  },
  "policy_version": 1,
  "policies": [{
    "rule": 1, "scope": "node", "instruments": ["ACME"],
    "allowed_order_types": ["limit"], "allowed_phases": ["continuous"],
    "position_rule": "long_only", "max_position": "1000", "max_order_quantity": "100",
    "max_order_notional": [{"currency": "USD", "scale": 2, "amount": "50000"}],
    "period": {"window": 60000000000, "quantity": "500",
               "notional": [{"currency": "USD", "scale": 2, "amount": "100000"}]},
    "collar_distance": "5", "rate": {"window": 60000000000, "max": 10},
    "max_exposure": {"quantity": "1000", "notional": [{"currency": "USD", "scale": 2, "amount": "200000"}]}
  }]
}
```

An example of the `controls` section (the register is shortened here; a real one
lists all six mandatory controls):

```json
{
  "capacity": {"holds": 64, "approvals": 64},
  "timer_lateness": 1000000000,
  "approval_policy": [
    {"scope": {"scope": "node"}, "policy": "each_order"},
    {"scope": {"scope": "strategy", "strategy": 1}, "policy": "each_activation"}
  ],
  "approval_ttl": 300000000000,
  "detectors": [
    {"id": 20, "implementation": "my-detector", "scopes": [{"scope": "node"}],
     "subscriptions": ["quality"], "state_schema_version": 1, "restriction": "halt",
     "release": "operator", "capacity": {"state_bytes": 64, "max_findings": 4}}
  ],
  "register": [
    {"id": 1, "risk": 1, "kind": "preventative", "owner": 7, "enforcer": "controls",
     "mandatory": "holds", "trigger": "both_barriers", "evidence_schema": 1,
     "evidence_version": 1, "version": 3, "required": true,
     "last_test": {"test": 9, "version": 3, "passed": true, "at": 1700000000000000000}},
    {"id": 10, "risk": 2, "kind": "preventative", "owner": 7, "enforcer": "risk",
     "risk_rule": 1, "trigger": "per_order", "evidence_schema": 2, "evidence_version": 1,
     "version": 1, "required": false},
    {"id": 20, "risk": 3, "kind": "detective", "owner": 7, "enforcer": "controls",
     "trigger": "on_fact", "evidence_schema": 3, "evidence_version": 1, "version": 1,
     "required": false}
  ],
  "principals": [{"tag": 1, "roles": ["release_hold", "approve_order", "activate"], "scopes": [{"scope": "node"}]}]
}
```

An example of the `approval` section ([`approval-http`](rust/crates/approval-http/README.md)):

```json
{
  "listen": "127.0.0.1:8471",
  "principals": [
    {"name": "operator-a", "key_file": "/srv/example/operator-a.pub", "principal_tag": 1,
     "scopes": [{"scope": "node"}]}
  ],
  "publisher": "approvals",
  "subject": "facts.approvals",
  "broker": {"urls": ["nats://127.0.0.1:4222"]}
}
```

An example of `journal` and of each strategy's parameters, as JSON
([`example-strategies`](rust/crates/example-strategies/README.md)):

```json
{
  "journal": {"turns": 512, "bytes": 4194304, "obligations": 64},
  "parameters": {"venue": "V1", "account": "A1", "instrument": "ACME", "fast": "2", "slow": "4",
                 "quantity": "10", "session": "1", "occurrence": "1", "order_ttl": "15000000000"},
  "reversion_parameters": {"venue": "V1", "account": "A1", "instrument": "ACME", "window": "4",
                           "tick": "0.01", "ticks": "2", "quantity": "10", "session": "1",
                           "occurrence": "1", "order_ttl": "3000000000"}
}
```

## Deployment

These are libraries: there is nothing to deploy. A program depends on them at a pinned release,
by release tag or by `rev` as in the quick start, and commits its `Cargo.lock`. The minimum supported
Rust version is 1.97 (edition 2024); `rust/rust-toolchain.toml` pins the toolchain this
repository is built and tested with. `session-uds` needs a Unix platform and Tokio.

## Contributing

How to build, test and propose a change is in [`CONTRIBUTING.md`](CONTRIBUTING.md). CI also
fails, on pull requests and on `main`, when git tracks build output (anything inside a folder
named `target*` or `node_modules`, or an `*.o`, `*.rlib` or `*.rmeta` file) or a file larger
than 5 MB. It names the paths; run `just tracked-files` to run the check and its tests
locally.

## Stability

Until 1.0 there is no stable API: a minor version may change any public item, and the
changelog says how. The public API is what the generated documentation shows. `rust_decimal`'s
`Decimal` appears in public signatures, so its major version is part of this crate's.

## Roadmap

| Release | Adds | State |
|---|---|---|
| v0.1.0 | `money`, `session`, `session-uds` | released |
| v0.2.0 | `ids`, `contracts`, `orders`, `portfolio`, `outbox`, `venue-access`; the [base types](docs/architecture.md#base-types) and the CI checks of the decision turn | in progress |
| later | the node: clock, bus, cache, journal | planned |
| later | the engines: data, strategy, risk, controls, execution, portfolio | planned |
| later | proof: a simulated venue, replay and backtests, example strategies | planned |
| later | adapters: IBKR, a connector link, a Postgres store, notices, approvals, an audit log | planned |

The later steps come in this order; their version numbers are not assigned yet. Details are in
[Order of work](docs/architecture.md#order-of-work).

## Licence

Licensed under the Apache License, Version 2.0 (see `LICENSE` and `NOTICE`).
