# How it works

The design of the node (its engines, ports, trading state, journal and base types) is in
[`docs/architecture.md`](../architecture.md). Events pass through a fixed chain, and only what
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
[`session` README](../../rust/crates/session/README.md).

**session-uds.** The transport owns everything with side effects: the socket and its directory
checks, the peer's uid, the JSON codec, deadlines, reconnects and shutdown. It gets timestamps
through `clock::Clock` (a `RealClock` by default). It turns bytes and time into `session` events
and performs the actions `step` returns. Another transport can drive `session` the same way.
