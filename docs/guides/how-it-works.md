# How it works

A **node** is one program with one event loop: it takes in market data, runs a strategy, checks
what the strategy asks for, sends the orders that pass to a **venue** (where they trade) and keeps
the books. The decisions are made by six **engines**, in a fixed chain, and only an order that
clears both checks, risk and controls, reaches the venue:

```mermaid
flowchart LR
  data --> strategy --> risk --> controls --> execution --> portfolio
```

In v0.8.0, [`node-app`](../../rust/crates/node-app/README.md) runs this chain for a data-only
node, without strategies, which can
[publish the data facts](../../rust/crates/node-app/README.md#data-publication), and for your
strategies in [shadow](../../rust/crates/node-app/README.md#run-the-full-profile-in-shadow),
where no order command is sent. [Collect bars with PostgreSQL](data-only.md) to see how it
recovers from a missed close. To exercise a strategy without a venue, backtest an
[example strategy](../../rust/crates/example-strategies/README.md) against the simulated
venue. Trading at a real venue still requires your own program and a **connector**,
a separate process that holds the broker's session.

- **data** checks each market-data event and keeps the latest accepted ones.
- **strategy** is your code. It reads those and its own orders and positions, and asks for orders.
- **risk** decides whether one order is within its limits, and reserves its worst case in the
  same step.
- **controls** decides whether trading may go ahead. It places **holds**, which stop new orders or
  allow only ones that reduce a position, and by default waits for an operator's approval of each
  order.
- **execution** owns each order's life, from the send to the last fill.
- **portfolio** keeps positions and cash from the fills.

The order is enforced by types: only risk can make a passed order, only controls can turn it into
a cleared one, and execution records a new order only from what controls made: a cleared order,
or one that waits for approval. Cancels need neither.

## One turn

The node handles one input at a time. That step is a **turn**: it works on a copy of the state,
and its result is first written to the **journal**, the ordered record of what came in and what
was decided. Only after that write does the node keep the new state and send anything out. A fill
that comes back from the venue is a new input, booked before anyone else hears of it. A node
starts halted. A turn that fails is discarded, and the node halts.

The engines do no I/O. Everything outside goes through a **port**, an interface the node owns,
and an **adapter** implements it. The [node](../../rust/crates/node/README.md) and
[node runtime](../../rust/crates/node-runtime/README.md) pages give the exact rules, and
[`docs/architecture.md`](../architecture.md) the design behind them.

## Building blocks

The [crates](crates.md) fall into five groups. Your program picks the ones it needs:

```mermaid
flowchart TB
  subgraph program["your program"]
    base["base types<br/>money, instruments, clock, ids,<br/>market-data, contracts, orders,<br/>portfolio, venue-access"]
    node["node<br/>node, node-runtime, node-app,<br/>journal, cache, bus, timers"]
    engines["engines<br/>data, strategy, risk,<br/>controls, execution, portfolio"]
    adapters["adapters<br/>storage, connector link,<br/>price files, approvals,<br/>notices"]
    proof["proof<br/>sim-venue, venue-contract,<br/>backtest, example-strategies"]
    base ~~~ node ~~~ engines ~~~ adapters ~~~ proof
  end
```

Four of the crates are described further here.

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
