# sim-venue

A simulated venue for tests and backtests: a synchronous state machine with no I/O and no async
runtime. It takes commands and recorded market events, each with the simulated time `now`, and
returns the facts a venue would report, each with the time it becomes visible. Nothing here
reads a clock, a file or a random source, so a run is repeatable.

This is the matching core, its adapter to the node's orders and query ports, a fee schedule and
scripted faults.

## Use

```rust,ignore
let config = sim_venue::Config::new(scope, instrument, spec, participation, fees)?;
// or, for several instruments: Config::with_markets(scope, vec![Market::new(instrument, spec, participation)?, ..], fees)?
let mut venue = sim_venue::SimVenue::new(config);

let reply = venue.on_command(now, command)?;      // outcome and reports
let reports = venue.on_quote(now, &quote)?;       // fills of resting orders
let reports = venue.on_bar(now, &bar, closes)?;   // bar fills, closing auction
let reports = venue.poll(now)?;                   // deadlines, late arrivals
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
orders.advance(now);                             // deadlines, late arrivals
while let Some((at, fact)) = orders.facts().pop_due(now) { /* deliver as an input */ }
```

`facts().next_at()` is when the earliest queued fact becomes visible, for a driver that merges
sources by time; `fees()` and `answers()` are queued the same way. `next_due()` is when time
alone next does something, a deadline or a late command: advance to it. A `SimError` stops the adapter (`broken()` holds it): later commands are
answered as not sent. The adapter passes the `venue-contract` suite.

`set_session` names the session the venue takes new orders for; a place for another session is
refused with `NotPermitted`. With none named (the default of a new venue) every session is
accepted.

## Queries

A node that does not know what became of a command, or wants an order report, records a
`node_runtime::Query`. `SimOrders` implements `node_runtime::VenueQueries` for it, and
`SimVenue::on_query` is the same answer from the core. Answers come from everything the venue
holds, facts not yet visible or lost with a dropped link included. Asking changes no order and
is not counted by the script.

```rust,ignore
use node_runtime::VenueQueries;

orders.ask(query);                               // as of the adapter's current time
while let Poll::Ready(part) = orders.poll_answer(&mut context) { /* deliver part.fact */ }
```

| Question | Answer |
|---|---|
| `Query::Command` | If the venue received the command: the order's acknowledgement, new terms for a modify, executions and cancellation, then the command's confirmation or refusal. A modify's terms are told only while the order is open and no later modify replaced them. A refused place is answered with its rejection. Otherwise `CommandNotFound` with the time of the question. |
| `Query::Report` | A row for each open order, a row for each execution since `since`, then the end marker with the row count, complete for orders and executions. It reports no positions and no cash, and says neither is complete. For another account: no rows, nothing complete. |

While the link is down the answer waits for its return, and the question stays outstanding. At
most 8 (`with_query_limit` changes it) are outstanding; further ones wait, `waiting()` says how
many, and they are asked when time reaches the link's return. A stopped venue answers nothing,
and `failed_queries()` names the questions.

## Configuration

There are no defaults; every setting is given.

| Setting | Meaning |
|---|---|
| `scope` | The venue and account named on every execution. |
| `markets` | The instruments the venue trades, each a `Market` (`Config::new` makes one): none twice, at least one. Quotes and bars of other instruments are ignored; a place for another is refused with `UnknownInstrument`. |
| `spec` | Of a market, its instrument's `InstrumentSpec`: tick, lot and minimum notional. Orders off its grids are refused. |
| `fees` | The `FeeSchedule`, below. |
| `participation` | Of a market, the share of a bar's volume, in `(0, 1]`, that its orders filling on an ordinary bar may take in total (rounded down to its lot). Closing-auction fills do not use it. |

## Several instruments

One venue trades all of them; it is not a composite of one venue for each. Each instrument has
its own resting orders, last quote (and the size left on it), bar budget, grids and
participation, and a quote or bar fills only the orders for its instrument. Everything else
belongs to the venue: client order ids are unique across instruments, executions are
numbered `sim-1`, `sim-2`, ... and fees `sim-fee-1`, `sim-fee-2`, ... in the order they are
made, a script's command counters count every command, and the link, session and queries are the venue's. An execution carries its
instrument and that instrument's settlement currency. The fee schedule is one for the venue; its
`per_unit` and `minimum` are amounts in each instrument's own currency. A venue of one
instrument behaves as before.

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

## Scripted faults

A venue that never misbehaves proves little, so faults come from an explicit `Script`: a list of
`(Match, Action)` entries, evaluated in command order. There is no random fault injection; a
script can be reviewed, and a failing test names the command that triggered it. A script is empty
unless you add one (`SimVenue::script`, `SimOrders::script`, which append).

```rust,ignore
let script = sim_venue::Script::new()
    .on(Match::Command(3), Action::Unknown { applied: true })   // the third command
    .on(Match::Order(order_id), Action::Delay(Duration::from_secs(5)));
venue.script(script);
```

`Match::Command(n)` is the `n`th command the venue takes (from 1, counting every command);
`Match::Place(n)` is the `n`th place command, whatever came between;
`Match::Order(id)` is the first command naming that client order id. Each entry fires once; a
command triggers at most one entry, the earliest in the script. `Action` is `non_exhaustive`.

| Action | What the venue does |
|---|---|
| `Reject(code)` | Refuses the command at delivery with `code`; nothing is taken. |
| `Unknown { applied }` | Answers `Unknown`. With `applied` the command took effect; without, it did not. A query tells which, as does `SimVenue::applied(command_id)`. |
| `Late(d)` | Answers `Unknown`; the command reaches the venue `d` later, at the first call at or after that time, and is judged then. Until then a query answers "not found" and a report does not list it. |
| `Delay(d)` | Makes the reports this command causes visible `d` later, so later facts overtake them. |
| `PartialFills(sizes)` | Cuts the order's fills into these sizes, in order; a size larger than a fill carries over to the next; the last piece of a fill is what remains. |
| `Duplicate(d)` | Repeats the order's next execution, identical, `d` later. Its fee is not repeated. |
| `Conflict(d)` | Repeats the order's next execution `d` later under the same execution id but one lot more. |
| `FeeBeforeFill(lead)` | Makes the order's next execution visible `lead` after its fee (`lead` above zero). |
| `Disconnect(d)` | Reports the session lost (`VenueFact::SessionStatus`, `connected: false`) and recovered `d` later. Reports that would become visible in between are not delivered; `SimVenue::lost` keeps them for a reconciliation answer. |
| `CancelRace` | For a cancel of a working order: the order fills in full at its limit first and the cancel is refused as `TooLate`. Any other command is unaffected. |

`PartialFills`, `Duplicate`, `Conflict` and `FeeBeforeFill` arm the order the command names (a
place, modify or cancel) for its next fills. A `Delay` applies to the facts of the command, not
to the outcome the adapter returns, which is immediate. The `venue-contract` crate has one check per
action (`run_faults`, and for `Late` `run_recovery`), driven through `VenueHarness::inject`.
