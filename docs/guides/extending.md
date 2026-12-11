# Extending

The project's crates take what differs between programs through constructors, configuration and
interfaces. An extension point is a Rust trait: you write the code, and the crates call it. Each
trait's rules are in its crate's documentation.

## Decisions

- [`Strategy`](../../rust/crates/strategy-engine/README.md): what your program wants to trade. The
  [example strategies](../../rust/crates/example-strategies/README.md) show two.
- `Detector` ([`controls-engine`](../../rust/crates/controls-engine/src/detector.rs)): a check that
  only reads the node's state and reports what it finds.
- [`Engines`](../../rust/crates/node/README.md): how your engines are put together into one node.

## The outside world

An adapter is the code that connects the node to a system outside it.

- `OrdersPort` ([`node-runtime`](../../rust/crates/node-runtime/README.md)): sends orders to a venue.
- `VenueQueries` ([`node-runtime`](../../rust/crates/node-runtime/README.md)): asks the venue what
  became of an order. It owes a bound on the questions outstanding at the venue
  (`QueryAdmission` keeps it), no question dropped, the number waiting, and for every question
  its answer or a fault that names it, with an indication if faults are lost. A fault never means
  the order is absent.
- `DispatchGuard` ([`node`](../../rust/crates/node/README.md#dispatch-guard)): may hold a command back
  just before it is sent.
- [`VenueHarness`](../../rust/crates/venue-contract/README.md): lets the contract tests check your
  venue adapter.
- [`Journal`](../../rust/crates/journal/README.md#storage-port) and its related traits: where the
  node's ordered record is stored.
- `PoisonHandler` ([`inbox`](../../rust/crates/inbox/README.md)): keeps a message that cannot be
  applied and tells an operator.
- `AppCodec` ([`session-uds`](../../rust/crates/session-uds/README.md)): how your messages are written
  on the socket.
- [`Clock`](../../rust/crates/clock/README.md): where the time comes from.
