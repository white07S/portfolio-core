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

**venue-access** (new in the unreleased workspace) takes the connection's `Access`: `read_only`,
the default, or `read_write` ([table](rust/crates/venue-access/README.md#configuration-and-startup)).

Parse configuration strings with `str::parse::<venue_access::Access>()`; anything else returns
`InvalidAccess`. Before serving requests, compare the configured mode to the actual mode
reported by the venue with `configured.check_reported(reported)?`. A mismatch refuses startup
and names both values. Do not construct place, modify or cancel operations at all in read-only
mode; construct them only for a checked read-write connection. Safety gates remain separate
code rules, including allowing cancels while a read-write connection's gate is closed. The
[`venue-access` README](rust/crates/venue-access/README.md) contains tested configuration and
route-construction examples. The type does not itself enforce the application's route wiring.

**session** takes `Config::new(me, role, timeouts)`
([options and bounds](rust/crates/session/README.md#configuration)).

**session-uds** takes `TransportConfig::default()` and its `with_*` methods
([options and bounds](rust/crates/session-uds/README.md#configuration)).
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

### Configuration reference

The settings below are read with serde, and unknown keys are refused. Each crate's schema,
`config-schema.json`, gives every setting's type, default, bounds and meaning; the documentation
site shows each schema as a settings page. [`docs/guides/example-manifest.json`](docs/guides/example-manifest.json) has an example of
every setting, one section per key. Each section is an example on its own: together they are not
the setup of one node. CI validates the sections, and the settings examples in the documents,
against the schemas.

**data-engine** takes `DataConfig`: the [`data` settings](rust/crates/data-engine/config-schema.json),
the instrument definitions of each revision and the resolved `timers::Calendar` whose
sessions, listings and expected bars judge each stream's age
([rules](rust/crates/data-engine/README.md)).

**risk-engine** takes `Settings`: the [`risk` settings](rust/crates/risk-engine/config-schema.json);
`Settings::config` builds the partition's capacities and `Settings::policies` the rules;
both reject what cannot work.

**connector-client** takes the [`orders_client`, `data_client` and `session` settings](rust/crates/connector-client/config-schema.json) as
`ConnectorClientSettings`; `OrdersClient::connect` takes its `orders_client` section, `DataClient::start` its `data_client` section,
`LivenessClient::start` its `session` section, and each refuses what cannot work ([details](rust/crates/connector-client/README.md)). `OrdersClient::connect` also refuses an
`orders_client.behaviour` that `execution.venues` does not repeat for the venue.

**closes-file** takes the [`closes` settings](rust/crates/closes-file/config-schema.json) as
`ClosesSettings`; `ClosesSource::start` also takes the node's data state, and refuses a
source tag that a data reference names ([details](rust/crates/closes-file/README.md)).

**controls-engine** takes the [`controls` settings](rust/crates/controls-engine/config-schema.json) (register, principals, capacities,
detectors and approvals); `Settings::config` validates the register and the
principals and takes the risk rules the register must cover and your detector implementations, and a register that lacks a mandatory control, or has a required control without a
passing test of its configured version, is refused.

**projections-postgres** takes [`enabled`, `batch`, `statement_timeout_ms` and `audit`](rust/crates/projections-postgres/config-schema.json) as `Settings`
([details](rust/crates/projections-postgres/README.md)).

**facts-nats** takes the [`facts` settings](rust/crates/facts-nats/config-schema.json) as
`FactsSettings` ([details](rust/crates/facts-nats/README.md)).

**approval-http** takes the [`approval` settings](rust/crates/approval-http/config-schema.json) as
`ApprovalSettings` ([details](rust/crates/approval-http/README.md)).

**strategy-engine** takes the [`strategy` settings](rust/crates/strategy-engine/config-schema.json)
([rules](rust/crates/strategy-engine/README.md)). The application supplies the
implementations; the settings only register them.

**portfolio-engine** takes the [`portfolio` settings](rust/crates/portfolio-engine/config-schema.json)
([rules](rust/crates/portfolio-engine/README.md)).

**execution-engine** takes the [`execution` settings](rust/crates/execution-engine/config-schema.json)
([rules](rust/crates/execution-engine/README.md)).

**notify-http** takes the [`notify` settings](rust/crates/notify-http/config-schema.json)
([details](rust/crates/notify-http/README.md)).

**example-strategies** takes the [`journal`, `parameters` and `reversion_parameters` settings](rust/crates/example-strategies/config-schema.json)
([details](rust/crates/example-strategies/README.md)).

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
