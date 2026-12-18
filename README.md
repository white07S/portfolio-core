# Portfolio Core

A framework in Rust for building a **trading node**: one process that takes in market data, runs
your strategy (the code that decides what to trade), checks its orders against risk limits and
controls, sends them to a venue (the exchange or broker that takes orders) and keeps the books.
The same node is meant to run on recorded data (replay), in practice runs (paper and shadow)
and for real (live), differing only in adapters (the code that connects it to outside systems)
and configuration.

It is a set of libraries, not a ready-made trading program. The strategies it ships are examples,
and the crates are not on crates.io.

**v0.8.0** includes the node, its six engines, a simulated venue with backtests and
adapters. [`node-app`](rust/crates/node-app/README.md) runs a data-only node with PostgreSQL,
which can publish its data facts to NATS JetStream. It also runs the full profile in
[shadow](rust/crates/node-app/README.md#run-the-full-profile-in-shadow): your strategies run and
no order command is sent. Strategies can record their decisions, a holding can be left out of a book
by configuration and every lot has an opening time. Every stream of this release is a new stream.
There is no stable API before 1.0. [The crates](docs/guides/crates.md) lists what you can use, and
[Not built yet](docs/architecture.md#not-built-yet) what is missing.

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

### Collect bars with PostgreSQL

[Run the data-only example](docs/guides/data-only.md) to collect bars from a fake connector,
inspect the startup hold and recover a missing close and a pending notice after restart.
The example needs no broker or NATS server.

### Use the crates

The crates are not on crates.io. Depend on them by release tag, and use the same tag for all:

```toml
[dependencies]
money = { git = "https://github.com/white07S/portfolio-core", tag = "v0.8.0" }
instruments = { git = "https://github.com/white07S/portfolio-core", tag = "v0.8.0" }
session = { git = "https://github.com/white07S/portfolio-core", tag = "v0.8.0" }
rust_decimal = "1.43"
```

**Upgrading from v0.7.0:** every stream is a new stream, in every profile, and the read-side
tables move to schema version 4. The API has breaking changes. Read the
[v0.8.0 notes](CHANGELOG.md#080) first.

From an earlier version, read the notes of each release in between, oldest first:
the [price and quantity changes](CHANGELOG.md#price-and-quantity-migration-from-v010)
from v0.1.0, then [v0.3.0](CHANGELOG.md#030), [v0.4.0](CHANGELOG.md#040),
[v0.5.0](CHANGELOG.md#050), [v0.6.0](CHANGELOG.md#060), [v0.7.0](CHANGELOG.md#070) and [v0.8.0](CHANGELOG.md#080).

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

Events pass through a fixed chain of engines, the parts of the node that each make one kind of
decision. The data engine admits market data, the strategy says what it wants, risk checks it
against limits, controls checks that it is permitted, execution follows each order and portfolio
keeps the books. Only what clears both checks reaches the venue:

```mermaid
flowchart LR
  data --> strategy --> risk --> controls --> execution --> portfolio
```

[How it works](docs/guides/how-it-works.md) shows how the
building blocks fit into a program of your own, and the
[architecture](docs/architecture.md) describes the design of the node.

## Configuration

Settings are values passed to constructors; each refuses a value outside its bounds with an
error naming the option, and nothing is rounded or clamped.

**venue-access** takes the connection's `Access`: `read_only`,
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
([rules](rust/crates/data-engine/README.md)). For adjusted bars, set
`data.streams[].bar_price_step` to a positive decimal string such as `"0.001"`.
Omitting it keeps the instrument grid. Only streams on the instrument grid can supply a reference.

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

**accounting-file** takes the [`movements`, `adoptions` and `classifications` settings](rust/crates/accounting-file/config-schema.json) as
`MovementsSettings`, `AdoptionsSettings` and `ClassificationsSettings`. `MovementsSource::start` and
`ClassificationsSource::start` also take the `portfolio` settings and the runner's clock, and
refuse a book they do not find or one that does not bind the source tag for their kind (for
movements also one with no opening cash). The kinds of a movements file are the cash movements
and `conversion`, cash of one currency turned into cash of another; a book binds a source for
each in `accounting_sources`. `AdoptionsSource::start` takes the `portfolio` settings
and the node's instrument set, reads its file once and refuses it whole with the line at fault
([details](rust/crates/accounting-file/README.md)).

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

**operator-http** takes the [`operator` settings](rust/crates/operator-http/config-schema.json) as
`OperatorSettings` ([details](rust/crates/operator-http/README.md)).

**strategy-engine** takes the [`strategy` settings](rust/crates/strategy-engine/config-schema.json)
([rules](rust/crates/strategy-engine/README.md)). The application supplies the
implementations. Set the boolean `strategy.registrations[].record` to `true` to
[keep a strategy's decisions](rust/crates/strategy-engine/README.md#recording-a-decision)
in the journal. It defaults to `false` for each registration.

**portfolio-engine** takes the [`portfolio` settings](rust/crates/portfolio-engine/config-schema.json)
([rules](rust/crates/portfolio-engine/README.md)).

**execution-engine** takes the [`execution` settings](rust/crates/execution-engine/config-schema.json)
([rules](rust/crates/execution-engine/README.md)).

**notify-http** takes the [`notify` settings](rust/crates/notify-http/config-schema.json)
([details](rust/crates/notify-http/README.md)).

**example-strategies** takes the [`journal`, `parameters` and `reversion_parameters` settings](rust/crates/example-strategies/config-schema.json)
([details](rust/crates/example-strategies/README.md)).

## Deployment

These are libraries: there is nothing to deploy. Your program depends on them at a pinned
release. [Deployment](docs/guides/deployment.md) says how to pin them and what they need.

## Extending

You add your own strategy, checks and connections to outside systems by implementing the
project's Rust traits (interfaces): for example `Strategy`, `Detector`, `OrdersPort` and the
journal's storage port. [Extending](docs/guides/extending.md) lists the extension points.

## Versioning

Releases have semantic version numbers (`major.minor.patch`). Until 1.0 a minor version may
change any public item, and the [changelog](CHANGELOG.md) says how. See
[Stability](docs/guides/stability.md) and the [Roadmap](docs/guides/roadmap.md).

## Contributing

[Contributing](docs/guides/contributing.md) says how to build, test and propose a change, and
what CI refuses.

## Licence

Licensed under the Apache License, Version 2.0 (see `LICENSE` and `NOTICE`).
