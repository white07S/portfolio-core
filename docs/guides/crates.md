# The crates

A **crate** is one Rust library or program of this project. All of those below are part of
v0.7.0. [How it works](how-it-works.md) shows how they fit together.

## Trading words used here

- **venue:** where orders trade, such as an exchange or a broker;
- **fill:** the venue's report that all or part of an order traded;
- **position:** how much of an instrument an account holds;
- **tick:** the smallest step between two valid prices (with a tick of 0.01, 10.02 is a valid
  price and 10.025 is not);
- **lot:** the smallest step between two valid quantities (with a lot of 100, an order for 200 is
  valid and one for 250 is not);
- **notional:** price times quantity; the **minimum notional** is the smallest an order may be
  worth;
- **FIFO** (first in, first out): a fill that reduces a position closes the oldest holdings first,
  which decides the profit or loss it books;
- **reconciliation:** comparing your records with what the venue reports and dealing with the
  differences;
- **market data:** a **trade** is one deal done at the venue, a **quote** the best prices currently
  offered to buy and sell, and a **bar** a summary of the prices over a period.

## Base types

The values and rules the rest is built from.

- `money`: exact fixed-point prices and quantities, decimal cash, and checked arithmetic;
- `instruments`: venue tick, lot and minimum-notional rules, plus the immutable startup set
  ([API and examples](../../rust/crates/instruments/README.md));
- `clock`: nanosecond UTC timestamps and real or simulated clocks without an async runtime
  ([API and examples](../../rust/crates/clock/README.md));
- `ids`: fixed-size identifiers, one type per kind, that never allocate;
- `market-data`: fixed-size bar, quote and trade events with a common typed header
  ([API and examples](../../rust/crates/market-data/README.md));
- `contracts`: the event envelope, its version rule and the first events, including the order
  commands, execution events and the data facts a node publishes;
- `orders`: typed order commands and a deterministic order lifecycle with no I/O, including the
  local states of an order that waits for approval or was never sent;
- `portfolio`: exact FIFO fill accounting, execution deduplication and explicit venue
  reconciliation ([API and examples](../../rust/crates/portfolio/README.md));
- `venue-access`: read-only and read-write connection modes with a startup agreement check.

## Node

The event loop, its state and its journal (the ordered record of what came in and what was
decided).

- `node`: the node itself: its fixed set of message types and errors, its state, and the turn
  (the handling of one input), with the six engines wired in a chain; the strategy is told only of
  node and strategy holds, and the checks of controls run when an order is cleared and again before
  it leaves ([API and examples](../../rust/crates/node/README.md));
- `node-runtime`: runs the node: a bounded queue of inputs, one turn at a time, and the new state and
  outputs released only after the journal has stored the turn; sends committed order commands
  after a last check; replays recorded inputs and compares outputs and state ([API and examples](../../rust/crates/node-runtime/README.md));
- [`node-app`](../../rust/crates/node-app/README.md) runs a data-only node, or the full profile
  in shadow, with the shipped adapters. It validates configuration, migrates PostgreSQL schemas and supervises inputs,
  projections, audit checks and notices, and can
  [publish the data facts](../../rust/crates/node-app/README.md#data-publication). Use the
  validated configuration to
  [read a stopped node's journal](../../rust/crates/node-app/README.md#read-a-stopped-nodes-journal).
  Try the [data-only example](data-only.md).
- `journal`: versioned durable records, turn framing, manifests and snapshots with a bounded
  JSON codec, the storage port (the interface a store implements) and an in-memory store ([API and examples](../../rust/crates/journal/README.md));
- `cache`: generic state banks with bounded restoration and borrowed partition read/write
  handles ([API and examples](../../rust/crates/cache/README.md));
- `bus`: a fixed-capacity message queue and frozen subscription sets
  ([API and examples](../../rust/crates/bus/README.md));
- `timers`: a bounded heap of one-shot timers with generations and suspension, driven by the
  time you pass in, and validated trading calendars that you supply ([API and examples](../../rust/crates/timers/README.md)).

## Engines

The six steps of the [chain](how-it-works.md). They do no I/O.

- `data-engine`: market-data admission: validators in a fixed order, a bounded cache of the latest
  observations, calendar-aware freshness, recovery and reference prices (an instrument's price taken
  from the one stream you configure for it, as a quote midpoint, trade price or bar close; there is
  none while that observation is missing or unusable) ([API and rules](../../rust/crates/data-engine/README.md));
- `strategy-engine`: restricted strategy callbacks: a bounded state per registered strategy, owned
  timers and a coded emitter that refuses what a strategy may not ask for
  ([API and rules](../../rust/crates/strategy-engine/README.md));
- `risk-engine`: the limits on each order (instrument, position, cash, size, price, rate and
  exposure), checked in one step with the reservation of its worst case, and a report of limits
  that have since been broken ([API and rules](../../rust/crates/risk-engine/src/lib.rs));
- `controls-engine`: the register of controls (validated at start, with test evidence), holds on the
  node, an account, a strategy or an instrument with their release rules, approvals, the kill
  switch (halt, then cancel working orders), detectors that only report findings, the checks before an order leaves and the
  evidence of each decision ([API and rules](../../rust/crates/node/README.md#controls));
- `execution-engine`: each order's life in the node's state, place and cancel commands
  with stable ids and deadlines, the one fill path, delivery outcomes, venue queries, order
  reports, the kill switch's cancels and the retry decision; it only stages commands, which
  `node-runtime` sends
  ([API and rules](../../rust/crates/execution-engine/README.md));
- `portfolio-engine`: one bounded book (positions and cash) per venue account in the node's state, booked
  through the one fill path, with the accounting fact of each booked fill
  ([API and rules](../../rust/crates/portfolio-engine/README.md)).

## Adapters

What connects the node to things outside it, through ports (interfaces the node owns).

- `journal-postgres`: exclusive PostgreSQL journal writer, atomic append with inbox receipts and
  delivery projection into the outbox, bounded reads, atomic snapshots and an
  [offline reader](../../rust/crates/journal-postgres/README.md#inspect-an-existing-stream-offline)
  ([API and migrations](../../rust/crates/journal-postgres/README.md));
- `projections-postgres`: rebuildable read-side tables of positions, orders, executions, fees
  and holds, a hash-chained audit log (each record sealed with the one before it) with its check command and the monitor that holds trading
  while it is unhealthy, and the projectors that fill them
  from the journal ([tables and roles](../../rust/crates/projections-postgres/README.md));
- `outbox`: events written with your state and relayed to a broker afterwards
  ([API and examples](../../rust/crates/outbox/README.md));
- `inbox`: receipts for incoming messages, written in your transaction so that each is applied
  once, with outcomes for duplicates and conflicts, acknowledgement only after the commit, and
  hooks that set aside a message that cannot be applied ([API and examples](../../rust/crates/inbox/README.md));
- `session`: a session in the style of FIX, a protocol for exchanging trading messages (logon, heartbeats, sequence and sending-time checks, logout)
  as a pure state machine;
- `session-uds`: a bounded Unix-socket transport and JSON codec that runs `session` between two
  processes on one machine ([protocol](../../rust/crates/session/README.md));
- `connector-wire`: the message types of a broker connector's HTTP interfaces (orders,
  read-only execution and market data), with exact decimals, `deny_unknown_fields` and a version
  path ([the account answer](../../rust/crates/connector-wire/README.md));
- `connector-client`: the node's clients of a broker connector (the separate process that holds a
  broker's session): sending orders over HTTP, with the rules that decide when an outcome is
  unknown, asking the venue about them and about the account's positions and cash, daily bars, a liveness link that reports a lost session,
  and a fake connector for tests
  ([contract](../../rust/crates/connector-client/README.md));
- `facts-nats`: a connector's facts from NATS JetStream into the node's inbox bridge, each bound
  to its publisher, with what cannot be applied parked ([rules and setup](../../rust/crates/facts-nats/README.md));
- `closes-file`: daily closes read from a CSV file as a second, reference-only bar source for the
  price comparison; it never supplies a valuation, risk or order price
  ([file format and rules](../../rust/crates/closes-file/README.md));
- `accounting-file`: accounting inputs read from CSV files: deposits, withdrawals, interest,
  dividends and charges as the cash movements of one book, and conversions of cash between two of
  its currencies, each with the evidence it rests on, so
  that the book's cash follows the account; the lots an account already holds, adopted once when
  the node's stream opens; and decisions about executions the node does not know
  ([file format and rules](../../rust/crates/accounting-file/README.md));
- `ibkr-mapping`: pure mapping from Interactive Brokers records to the connector wire types:
  decimals, the account's ledger of each currency, request pacing, trading hours and history
  windows, with made-up fixtures; no I/O ([the ledger](../../rust/crates/ibkr-mapping/README.md));
- `approval-http`: the approvals port over HTTP: signed, expiring operator requests become
  approval envelopes on the message broker ([request and security](../../rust/crates/approval-http/README.md));
- `operator-http`: the operator port over HTTP: signed, expiring operator commands (halt, kill,
  cancel, reconcile, release a hold) become command envelopes on the message broker
  ([request and security](../../rust/crates/operator-http/README.md));
- `signed-http`: what `approval-http` and `operator-http` share: the signature, age and nonce
  rules, the loopback-only server and the publish to the broker;
- `notify-http`: sends each of the node's notices to a URL you configure, as one JSON document;
  the node never waits for it ([contract](../../rust/crates/notify-http/README.md)).

## Proof

What tests the node and your parts without a venue.

- `sim-venue`: a simulated venue for tests and backtests: quote and bar fill rules, partial
  fills, closing auctions (one price for the orders left to the end of the day), deadlines, fees, scripted faults and the orders and query ports ([rules](../../rust/crates/sim-venue/README.md));
- `venue-contract`: the contract suite a venue adapter runs in its own tests: a `VenueHarness` to
  implement, a declared `Behaviour`, and checks for ids, fills, limit prices, cancel and refusal
  ([API and example](../../rust/crates/venue-contract/README.md));
- `backtest`: runs a recorded market-data history through a node and a simulated venue, checks
  the journal by replaying it and writes a report from it
  ([format and report](../../rust/crates/backtest/README.md));
- `example-strategies`: a moving-average crossover on bars and a mean reversion on the quote
  midpoint (halfway between the offered buy and sell prices), each with a made-up configuration, and the tool that backtests them: from `rust/`,
  `cargo run -p example-strategies -- run <recording> <settings> <journal> --verify`
  ([strategies, settings and tool](../../rust/crates/example-strategies/README.md)).
