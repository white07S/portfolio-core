# sim-venue

A simulated venue for tests and backtests: a synchronous state machine with no I/O and no async
runtime. It takes commands and recorded market events, each with the simulated time `now`, and
returns the facts a venue would report, each with the time it becomes visible. Nothing here
reads a clock, a file or a random source, so a run is repeatable.

This is the matching core, its adapter to the node's orders port, and a fee schedule. Scripted
faults are a separate step and are not part of it yet.

## Use

```rust,ignore
let config = sim_venue::Config::new(scope, instrument, spec, participation, fees)?;
let mut venue = sim_venue::SimVenue::new(config);

let reply = venue.on_command(now, command)?;      // outcome and reports
let reports = venue.on_quote(now, &quote)?;       // fills of resting orders
let reports = venue.on_bar(now, &bar, closes)?;   // bar fills, closing auction
let reports = venue.poll(now);                    // deadlines
```

## The orders port

`SimOrders` wraps a `SimVenue` and implements `node_runtime::OrdersPort<orders::Command>`. A
command sent through the port is taken at the adapter's current time; its outcome comes back
from `poll_result` as `Transport::Called`. What the venue reports (order events and executions)
is queued as `node::VenueFact`s in `TimedFacts`, each for the time it becomes visible. The
caller owns time and delivery:

```rust,ignore
let mut orders = sim_venue::SimOrders::new(venue, start);
orders.set_session(Some(session));               // new orders are taken for this session
orders.on_quote(now, &quote)?;                   // or on_bar; time moves to `now`
orders.advance(now);                             // deadlines
while let Some((at, fact)) = orders.facts().pop_due(now) { /* deliver as an input */ }
```

`facts().next_at()` is when the earliest queued fact becomes visible, for a driver that merges
sources by time. A `SimError` stops the adapter (`broken()` holds it): later commands are
answered as not sent. The adapter passes the `venue-contract` suite.

`set_session` names the session the venue takes new orders for; a place for another session is
refused with `NotPermitted`. With none named (the default of a new venue) every session is
accepted.

## Configuration

There are no defaults; every setting is given.

| Setting | Meaning |
|---|---|
| `scope` | The venue and account named on every execution. |
| `instrument` | The one instrument the venue trades; events for others are ignored. |
| `spec` | The instrument's `InstrumentSpec`: tick, lot and minimum notional. Orders off its grids are refused. |
| `fees` | The `FeeSchedule`, below. |
| `participation` | Share of a bar's volume, in `(0, 1]`, that orders filling on an ordinary bar may take in total (rounded down to the lot). Closing-auction fills do not use it. |

## Fees

Every execution is charged under the `FeeSchedule` given to `Config::new`; there is no default,
so a run without fees says so with a schedule of zeros. Each execution gets one `portfolio::ExecutionFee`, the book's own input,
carrying its own fee id and evidence id (numbered with the execution) and the execution's id,
in the instrument's settlement currency. An order owes `per_unit` for each unit filled plus `rate` of the notional filled, and at least
`minimum` once it has a fill; an execution is charged what that total grows by, so the charges of
an order add up to its fee, exact and unrounded (a later fill can be charged zero). `SimVenue` reports it as `Report::Fee`; `SimOrders` queues
it in `fees()`, a `TimedFacts<ExecutionFee>`, apart from the venue facts. A driver merges the
two queues by visible time and takes a fact before a fee when the times are equal.

| Setting | Meaning |
|---|---|
| `per_unit` | Fixed amount per unit filled, not negative. |
| `rate` | Share of the filled notional, not negative. |
| `minimum` | Least an order owes once it has a fill, charged once per order, not negative. |
| `timing` | `WithFill`: visible with the execution, after it. `After(d)`: `d` after it. `Before(d)`: `d` above zero before it; the execution report is held back by `d`, so the fee reaches the book first and waits for its execution. |

## Fill rules

Only limit orders are accepted; a market order is refused with `NotPermitted`.

- **Quotes.** A buy limit at or above the ask fills at the ask, a sell limit at or below the bid
  fills at the bid, for at most the size shown on that side. The rest rests. A resting order is
  checked against every later quote and fills at that quote's price, never at its own limit. A
  quote's size is shared by the orders that fill against it. A side with no quote cannot fill.
  There is no price improvement, queue position or market impact. Trades are not used.
- **Bars.** An order is eligible for bars that opened at or after its placement. A buy fills when
  the bar's low reaches its limit, at the open if the open is at or below the limit and otherwise
  at the limit; a sell is symmetric on the high. Together the orders filled this way take at most
  `participation` of the bar's volume, oldest order first, so large orders fill over several bars.
- **Phases.** A closing-auction order is not filled by quotes or ordinary bars. On the bar the
  caller names as its session's closing bar it fills in full at the close if the close satisfies
  its limit (a buy at or below it, a sell at or above it); otherwise it waits for its deadline.
- **Deadline.** A working order whose `deadline_ms` has come is cancelled (`Cancelled`). A command
  that arrives at or after its own deadline is refused with `TooLate`.
- **Grids.** A place off the tick grid is refused with `InvalidPrice`, off the lot grid or below
  the minimum notional with `InvalidQuantity`. A repeated client order id is refused with `Other`.
- **Modify and cancel.** A cancel of a working order reports `Cancelled` then `CommandConfirmed`;
  of an order that is done, `TooLate`; of an unknown one, `UnknownOrder`. A modify may change the
  quantity (total, above what has filled), the limit and the deadline, not the phase.
