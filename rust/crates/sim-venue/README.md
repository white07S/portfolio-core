# sim-venue

A simulated venue for tests and backtests: a synchronous state machine with no I/O and no async
runtime. It takes commands and recorded market events, each with the simulated time `now`, and
returns the facts a venue would report, each with the time it becomes visible. Nothing here
reads a clock, a file or a random source, so a run is repeatable.

This is the matching core. Adapters to the node's orders port, fees and scripted faults are
separate steps and are not part of it yet.

## Use

```rust,ignore
let config = sim_venue::Config::new(scope, instrument, spec, lot, participation)?;
let mut venue = sim_venue::SimVenue::new(config);

let reply = venue.on_command(now, command)?;      // outcome and reports
let reports = venue.on_quote(now, &quote)?;       // fills of resting orders
let reports = venue.on_bar(now, &bar, closes)?;   // bar fills, closing auction
let reports = venue.poll(now);                    // deadlines
```

## Configuration

There are no defaults; every setting is given.

| Setting | Meaning |
|---|---|
| `scope` | The venue and account named on every execution. |
| `instrument` | The one instrument the venue trades; events for others are ignored. |
| `spec` | The instrument's `InstrumentSpec`: tick, lot and minimum notional. Orders off its grids are refused. |
| `lot` | The quantity step of `spec`; a bar's volume budget is rounded down to it. |
| `participation` | Share of a bar's volume, in `(0, 1]`, that orders filling on an ordinary bar may take in total (rounded down to the lot). Closing-auction fills do not use it. |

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
