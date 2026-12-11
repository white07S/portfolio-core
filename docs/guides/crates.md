# The crates

The node is being built. What you can use today are its first building blocks:

- `cache`: generic state banks with bounded restoration and borrowed partition read/write
  handles ([API and examples](../../rust/crates/cache/README.md));
- `timers`: a bounded heap of one-shot timers with generations and suspension, driven by the
  time you pass in, and validated trading calendars that you supply ([API and examples](../../rust/crates/timers/README.md));
- `journal`: versioned durable records, turn framing, manifests and snapshots with a bounded
  JSON codec, the storage port and an in-memory store ([API and examples](../../rust/crates/journal/README.md));
- `node`: the node's closed message sets, fixed-size errors, composed state and restricted
  engine emitters, and the turn with both controls barriers ([API and examples](../../rust/crates/node/README.md));
- `node-runtime`: the commit runner: bounded ingress, one pending turn, and state installed and
  outputs released only after the journal commit; recorded-input replay with output and state
  equivalence checks ([API and examples](../../rust/crates/node-runtime/README.md));
- `money`: exact fixed-point prices and quantities, decimal cash, and checked arithmetic;
- `instruments`: venue tick, lot and minimum-notional rules, plus the immutable startup set
  ([API and examples](../../rust/crates/instruments/README.md));
- `clock`: nanosecond UTC timestamps and real or simulated clocks without an async runtime
  ([API and examples](../../rust/crates/clock/README.md));
- `bus`: a fixed-capacity message queue and frozen subscription sets
  ([API and examples](../../rust/crates/bus/README.md));
- `session`: a FIX-style session (logon, heartbeats, sequence and sending-time checks, logout)
  as a pure state machine;
- `session-uds`: a bounded Unix-socket transport and JSON codec that runs `session` between two
  processes on one machine;
- `ids`: fixed-size identifiers, one type per kind, that never allocate;
- `data-engine`: market-data admission: validators in a fixed order, a bounded cache of the latest
  observations, calendar-aware freshness, recovery and eligible reference prices ([API and rules](../../rust/crates/data-engine/README.md));
- `strategy-engine`: restricted strategy callbacks: a bounded state per registered strategy, owned
  timers and a coded emitter that refuses what a strategy may not ask for
  ([API and rules](../../rust/crates/strategy-engine/README.md));
- `controls-engine`: the control register (validated at start, with test evidence), scoped holds
  with their release rules and prerequisites, read-only finding-only detectors, the mandatory
  checks at both barriers and the evidence of each decision;
- `portfolio-engine`: one bounded book per venue account in the node's state, booked through the
  one fill path, with the accounting fact of each booked fill
  ([API and rules](../../rust/crates/portfolio-engine/README.md));
- `execution-engine`: each order's life in the node's state, opaque place and cancel commands
  with stable ids and deadlines, the one fill path, delivery outcomes, venue queries, order
  reports and the retry decision; nothing is sent yet
  ([API and rules](../../rust/crates/execution-engine/README.md));
- `market-data`: fixed-size bar, quote and trade events with a common typed header
  ([API and examples](../../rust/crates/market-data/README.md));
- `contracts`: the event envelope, its version rule and the first events, including the order
  commands and execution events;
- `orders`: typed order commands, each naming its execution phase and session occurrence, and a
  deterministic order lifecycle with no I/O, including the local states of an order that waits
  for approval or was never sent;
  `ExecutionLedger::copy_from` copies or restores retained executions and recorded time into
  reserved storage without allocating. Construct both ledgers with the same capacity and
  retention horizon; journal replay uses the separate, allocating `restore` method;
- `portfolio`: exact FIFO fill accounting, execution deduplication and explicit venue
  reconciliation ([API and examples](../../rust/crates/portfolio/README.md));
- `projections-postgres`: rebuildable read-side tables of positions, orders, executions, fees
  and holds, a hash-chained audit log with its check command and the monitor that holds trading
  while it is unhealthy, and the projectors that fill them
  from the journal ([tables and roles](../../rust/crates/projections-postgres/README.md));
- `journal-postgres`: exclusive PostgreSQL journal writer, atomic append with inbox receipts and
  delivery projection into the outbox, bounded reads and atomic snapshots ([API and migrations](../../rust/crates/journal-postgres/README.md));
- `facts-nats`: a connector's facts from NATS JetStream into the node's inbox bridge, each bound
  to its publisher, with what cannot be applied parked ([rules and setup](../../rust/crates/facts-nats/README.md));
- `approval-http`: the approvals port over HTTP: signed, expiring operator requests become
  approval envelopes on the message broker ([request and security](../../rust/crates/approval-http/README.md));
- `inbox`: transactional receipts, duplicate/conflict outcomes, commit-before-acknowledge
  sequencing and poison parking hooks ([API and examples](../../rust/crates/inbox/README.md));
- `outbox`: events written with your state and relayed to a broker afterwards
  ([API and examples](../../rust/crates/outbox/README.md));
- `venue-access`: read-only and read-write connection modes with a startup agreement check.
- `venue-contract`: the contract suite a venue adapter runs in its own tests: a `VenueHarness` to
  implement, a declared `Behaviour`, and checks for ids, fills, limit prices, cancel and refusal
  ([API and example](../../rust/crates/venue-contract/README.md));
- `connector-wire`: the message types of a broker connector's HTTP interfaces (orders,
  read-only execution and market data), with exact decimals, `deny_unknown_fields` and a version
  path;
- `connector-client`: the orders port over HTTP to a broker connector, with the result mapping
  that decides what is unknown, a liveness link that reports a lost connector session as a
  fact, and a fake connector for tests
  ([contract](../../rust/crates/connector-client/README.md));
- `closes-file`: daily closes read from a CSV file as a second, reference-only bar source for the
  price comparison; it never supplies a valuation, risk or order price
  ([file format and rules](../../rust/crates/closes-file/README.md));
- `ibkr-mapping`: pure mapping from Interactive Brokers records to the connector wire types:
  decimals, request pacing, trading hours and history windows, with made-up fixtures; no I/O;
- `sim-venue`: a simulated venue's matching core for tests and backtests: quote and bar fill
  rules, partial fills, closing auctions and deadlines ([rules](../../rust/crates/sim-venue/README.md));
- `example-strategies`: a moving-average crossover on bars and a mean reversion on the quote
  midpoint, each with a made-up configuration, and the tool that backtests them: from `rust/`,
  `cargo run -p example-strategies -- run <recording> <settings> <journal> --verify`
  ([strategies, settings and tool](../../rust/crates/example-strategies/README.md)).
