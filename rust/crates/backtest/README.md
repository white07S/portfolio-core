# backtest

Reads a recorded market-data history from files, refusing before any run starts what it
cannot place unambiguously, and runs it through a node and a simulated venue, writing the node's
journal, which it can then check by replaying it and [report on](#the-report). This crate is a
library and names no strategy; [`example-strategies`](../example-strategies/README.md#the-tool-example-backtest)
has a command-line tool that does all of it for its examples.

```rust,no_run
let recording = backtest::read_recording(std::path::Path::new("history"))?;
println!("{} events", recording.events.len());
# Ok::<(), backtest::Refusal>(())
```

## Format

A recording is a directory with a header and up to three CSV files, one per event kind. The
CSV files are read with the `csv` crate; the column names must match exactly, in this order.
Prices, sizes and quantities are exact decimal text; times are whole nanoseconds since the Unix
epoch. A file that is absent has no events of that kind.

`recording.json` names what the files may use:

```json
{
  "version": 1,
  "instruments": ["AAA", "BBB"],
  "sources": [
    {"tag": 1, "name": "feed-one", "continuity": "native"},
    {"tag": 2, "name": "adjusted", "continuity": "ingress_counter", "bar_price_step": "0.001"}
  ]
}
```

| Setting | Meaning |
|---|---|
| `version` | The format version. Only `1` exists. |
| `instruments` | Every instrument id the files may name; none twice. |
| `sources[].tag` | A source tag from 0 to 65535; none twice. |
| `sources[].name` | The feed's name, for people. |
| `sources[].continuity` | `native`: each event of the source has a `sequence`. `ingress_counter`: none has, the run numbers them. The same words as the data engine's stream setting. |
| `sources[].bar_price_step` | Optional positive decimal string. If supplied, it must equal the step in the node manifest for every recorded bar of this source. |

Set [`data.streams[].bar_price_step`](../data-engine/README.md#adjusted-bars) in the node
manifest just as for live data. The recording header can check that choice before the first
turn. Omitting the header field leaves the manifest in force. Strategies see the bars, but
the simulated venue never fills orders on them. Supply a separate stream for references.

| File | Columns |
|---|---|
| `quotes.csv` | `source,instrument,event_time,sequence,bid_price,bid_size,ask_price,ask_size` |
| `trades.csv` | `source,instrument,event_time,sequence,price,quantity,aggressor` |
| `bars.csv` | `source,instrument,event_time,sequence,open_time,open,high,low,close,volume` |

A quote side with neither price nor size is empty. `aggressor` is `buy`, `sell` or `unknown`.
For a bar, `event_time` is its close and `open_time` must be earlier. A recording carries no
receive time: the reader sets it equal to the event time.

## Accounting files

A recording may also hold the accounting inputs of the book, in the formats the
[`accounting-file`](../accounting-file/README.md) crate reads, and no other:

| File | Holds |
|---|---|
| `movements.csv` | cash movements and conversions (`id,kind,currency,amount,effective_at,evidence`, and `counter_currency,counter_amount` for a conversion), each taken when simulated time reaches its `effective_at` |
| `adoptions.csv` | the positions the account held at the start (`evidence,instrument,quantity,cost,owner`) |

They are not read with the market data: `read_recording` only notes which of them are there, and
`run` reads them when it starts, so a file changed in between changes the run. A recording without
them runs as it always did and writes the same journal. With either, the run's settings must have
`accounting` (see [the run's settings](#configuration)): the source tag the run delivers them
under, which the book must bind for `adoption` and for the cash kinds the file holds.

A run checks the files in two places, and goes on without a row in neither:

- **Before the first turn.** `accounting_file::read_movements` and `read_adoptions` read each file
  whole, and one row they refuse refuses the run. They check the form of every row, that the source
  is bound for `adoption` or for some cash kind, a movement's currency against the book's opening
  cash, and each adoption on a scratch book, with the instrument's lot grid and the book's limits.
  A recording's movements lie between `start` and its last event, both included: one dated earlier
  or later refuses the run.
- **When a row reaches the book.** The book checks what the readers cannot: that the source is bound
  for this movement's cash kind, that an adoption's owner is a strategy registered for the account
  and instrument, and that it has room for the movement. Movements get no scratch book, and they
  share `portfolio.accounting_capacity` with fees. A row the book does not take fails the run,
  naming the movement's id or the adoption's evidence, and so do adoptions still undelivered when
  the recording ends, because at no point of it could the start-up hold be released.

## Refusals

The first problem stops the read and names the file and row (the line of the file; the column
names are row 1): a missing column, a number that does not parse or is out of range, a source
or instrument not in the header, a `sequence` that is missing for a `native` source or present
for an `ingress_counter` one, a quote side with only half its fields, an event time that goes
backwards or a sequence that does not increase within a stream (source, instrument and kind).
The reader never sorts or repairs. The data engine checks whether each price fits the stream's
grid and whether a bar's high is at least its low.

Events from the three files are merged by event time; equal times keep file order, quotes then
trades then bars.

## A run

A backtest is an ordinary live-mode node over a simulated clock, with `sim-venue` behind its
orders port. You give it the recording, the node's setup, the run's settings, your strategies
and a new journal:

```rust,ignore
let manifest = setup.manifest(stream, manifest_id, strategy_id, build_id);
let journal = journal::MemoryStore::new(Codec::new(limits), &manifest, capacity)?;
let finished = backtest::run(Backtest {
    recording: &recording,
    node: &setup,
    settings: &settings,
    script: sim_venue::Script::new(),   // the venue's faults, if any
    strategies: vec![(StrategyTag(1), strategy)],
    detectors: &[],
    journal,
    runtime,                            // node_runtime::Config with the manifest's ids
    strategy_id,
    build_id,
})
.await?;
```

`tests/run.rs` is a complete example with made-up settings.

- **Order of events.** Simulated time advances to the earliest of the next recorded event, the
  next due timer, the next thing the venue does and the next cash movement. At one time, timers
  run first, then the venue's reports, then cash movements in the file's order (by effective
  time), then recorded events in the recording's order: a movement is in the book before the
  strategy sees the data of its instant. Nothing reads a real clock or a random source.
- **Start.** The run starts the node at `start` and reports the venue session connected. After
  the first event with which every instrument's reference is usable (or closed), it sends
  `Reconcile` for the account and then releases the start-up hold, as `operator`. A recording's
  adoptions are delivered just before that `Reconcile`: the book takes them only while the hold
  has not been released, and before an instrument has a reference, risk would hold the account
  for an adopted position of it, for want of a value. The venue holds no cash and no position of
  the account, so the report is completed from the book (its cash as the movements so far left it,
  and its adopted positions) and says that its positions and cash are complete.
- **A movement while the report is awaited.** The report arrives `latency` after the `Reconcile`.
  A movement dated in between is booked after the report's cutoff, so the report does not agree
  and the release is refused. The run tries again at its next input, and no order is sent for
  what a strategy sees before the release, the data of that input included. Date a movement
  outside that span if the first orders matter.
- **End.** After the last event the run goes on until the venue has nothing left to report and
  no order of it is working, which is at the latest the last order deadline. Timers alone do
  not keep it going.
- **Dispatch.** Guarded as in live, by the production chain's
  [dispatch guard](../node/README.md#dispatch-guard). A held command goes back to the node, a
  place closes as `NeverSent`, and the run goes on. A run sends a command at the simulated time
  it was committed, so a hold comes from what changed in between, such as the outcome of an
  earlier send halting the account.
- **Limits.** One book, one account, and the instruments named in `instruments` traded at one
  simulated venue. A strategy that asks for an
  approval is never answered, and with the audit log enabled the start-up hold stays, as a run
  has neither an approver nor a monitor. Report agreements age: set
  `portfolio.report_max_age` longer than the recording.

## The manifest and replay

The journal's manifest (`RunManifest`) records what the node was built from: the node's
capacities, each engine's section exactly as given (`execution.venues` included, and the risk
policies and strategy registrations as parts of theirs), whether the audit log is enabled and
under which source tag, the instrument definitions and the trading calendar.

To replay a journal, read its manifest and call
`NodeSetup::from_manifest(&manifest).replay(journal, strategies, detectors, runtime,
strategy_id, build_id, from)`. It composes the node and makes the manifest the journal must
record from that one setup, so a setup that differs from the run's in any of these settings is
refused, and so is a turn that comes out differently.

## The self-check

`Finished::verify` replays the journal the run just wrote, from genesis and from a snapshot it
takes half way through, and requires of both every recorded output and the state the run ended
in (`Finished::state`). It only reads the journal. It is a library call, with no setting; run it
in your tests:

```rust,ignore
finished
    .verify(Verify {
        node: &setup,
        strategies: || vec![(StrategyTag(1), strategy())],   // made anew for each replay
        detectors: &[],
        runtime: &runtime,
        strategy_id,
        build_id,
    })
    .await?;
```

The same recording, setup, settings, strategies and build also write the same journal, byte
for byte.

The crate's own tests hold the production chain to this under the venue's
[scripted faults](../sim-venue/README.md#scripted-faults): refused, unknown, late and delayed
commands, partial, repeated and conflicting executions, early and overdue fees, a lost session
and a cancel that loses to a fill. Each run is also restarted from a snapshot taken at every
turn end (`src/run/tests/faults.rs`).

## The report

`report` reads a run's journal, from its first turn to its committed end, and needs nothing else
of the run: no recording, setup, settings or strategy. `Report::write` writes four files into the
directory you name, replacing files of the same names:

```rust,ignore
let made = backtest::report(&mut journal, limits).await?;   // the journal's limits
made.write(std::path::Path::new("report"))?;
```

Nothing is run again. The manifest gives the book's opening cash and the reference settings, and
each turn's input, facts and commands give the rest:

- an order's terms are those of its place command, or of its approval request while it has none;
- cash, positions, realized profit and fees are the balances recorded after each booking, and the
  cost of an open position is its adopted cost plus the notional bought, less the notional sold,
  plus its realized profit; a currency the book only adopted in has an opening cash of 0;
- a reference price is the latest admitted observation of the configured stream, eligible by the
  data engine's own rule over the defects and freshness last recorded for it.

The journal is only read, and the report has no setting. It does not check that the journal
replays; [the self-check](#the-self-check) does.

Amounts are exact decimal text, trailing zeros dropped. A turn is the journal's turn number and a
time is nanoseconds since the Unix epoch. An empty CSV cell means there is no such value. Every
file has its header row, even with no rows.

`orders.csv` has one row per order the node recorded, in the order they appeared:

| Column | Meaning |
|---|---|
| `client_order_id`, `command_id` | The order's id, and that of the command that placed it; empty if none was issued. |
| `venue`, `account`, `instrument`, `side`, `limit`, `quantity` | The order's terms at the end of the turn in which it first appeared. |
| `filled` | The quantity filled after the last change. |
| `first_status`, `first_turn`, `last_status`, `last_turn` | `waiting_for_approval`, `pending_new`, `working`, `partially_filled`, `filled`, `cancelled`, `rejected` or `never_sent`, and the turn that made it so. |
| `refusal_code` | The venue's reject code, or the node's code for an order it closed as `never_sent` or `rejected`. |
| `changes` | Every status change as `turn:status`, joined by `;`. |

`fills.csv` has one row per booked execution: `execution_id`, `client_order_id`, `instrument`,
`side`, `quantity`, `price`, `notional`, `currency`, `fee` (the fees applied to it, empty if none
was), `turn` and `time`.

`book.csv` has, after each turn that changed the book, one row for each currency of its cash, or
for each open position in it: `turn`, `time`, `currency`, `instrument` and `position` (empty when
flat), `cash`, `reference_price`, `valuation_basis` and `equity`. Equity is the cash plus each
position at its instrument's reference price by the data engine's eligibility rules at that time;
it and `cash` are the currency's, so they repeat on the rows of its positions;
`valuation_basis` is the configured reference field (`midpoint`, `trade_price` or `bar_close`).
With a position and no eligible price, `reference_price` is empty, and so is `equity` while any
position of the currency has none: there is no fallback.

`summary.json` is described by [`summary.schema.json`](summary.schema.json). `schema_version`
is `1` and covers the CSV columns too. It holds the number of `turns`, `orders` by last status,
`refusals` (the node's rejections by code, also of an order that was never recorded; a refused
fee or other accounting input is not among them),
`venue_rejections` by the venue's code, and for each currency, with no conversion between them:

| Figure | Meaning |
|---|---|
| `opening_cash`, `ending_cash` | The book's cash before the first turn and after the last. |
| `filled_quantity`, `filled_notional` | Bought (`buy`) and sold (`sell`). The quantity adds units of whatever instruments were traded in the currency, which are not alike; read it as a count of units only for one instrument. |
| `turnover` | The notional bought and sold together. It is an amount, not a ratio. |
| `fees` | The fees applied to the book. |
| `realized_profit` | Before fees, as the book keeps it. |
| `unrealized_profit`, `ending_equity` | The final book at the latest eligible reference price of the run, each position at its own; null with a position that never had one. |
| `valued_at`, `valuation_basis` | The time and basis of that price; null when flat. With several positions: the oldest of their times, and the basis if they share one, else null. |
| `positions` | When more than one instrument was booked in the currency, or more than one position is open: each open position's `instrument`, `quantity`, `unrealized_profit`, `valued_at` and `valuation_basis`, by instrument. Left out otherwise, so a run of one instrument writes what it always did. |
| `max_drawdown` | The largest fall of equity from its highest so far, starting at the opening cash, over every turn at which equity is known, not only those in `book.csv`. Cash taken out counts as a fall: a withdrawal, and a conversion out of the currency, which lowers that currency's equity. |

No figure needs floating point, so there is no Sharpe figure or other ratio.

## Configuration

Nothing has a default value, and only the run's `accounting` may be left out. `NodeSetup` holds `settings` (`NodeSettings`), `definitions` and
`calendar`:

| Setting | Meaning |
|---|---|
| `settings.node` | `messages`, `outputs`, `timers`, `timer_burst_limit` (may be null) and `timer_late_after` (nanoseconds), as `node::NodeConfig` and `StateConfig` take them. |
| `settings.audit_monitor` | The source tag of the audit log's monitor, or null while it is off. |
| `settings.data`, `strategy`, `risk`, `controls`, `execution`, `portfolio` | The engine's section of the node's settings, as the repository's configuration reference describes it. |
| `definitions[]` | `revision` and its `instruments`: `id`, `tick`, `lot`, `min_notional` (decimal text), `currency`, `scale`, `any_price_sign` and `ticks` (as `TickTable::parse` reads it). |
| `calendar` | `version`, `coverage`, `sessions`, `listings`, `bar_schedules` and `phases`, as `timers::Calendar` takes them. Times are nanoseconds since the Unix epoch; an interval is `{"start", "end"}`. |

`RunSettings` is the run's own table:

| Setting | Meaning |
|---|---|
| `start` | When the node starts, in nanoseconds since the Unix epoch; before the first event. |
| `instruments` | The instruments the simulated venue trades, each with a stream and a definition; none twice. A recording may hold more; events of others reach the node, and the venue is handed them and ignores them. |
| `participation` | As `sim-venue`'s setting, decimal text, for each instrument. |
| `fees` | `per_unit`, `rate`, `minimum` (decimal text) and `timing`: `"with_fill"`, `{"after": ns}` or `{"before": ns}`. |
| `latency` | Nanoseconds from when the venue reports something to when the node receives it; may be 0. The outcome of a send is immediate. |
| `operator` | The principal tag the run reconciles and releases with; it needs the `release_hold` role at node scope. |
| `operator_source`, `venue_source`, `fee_source` | The source tags of the operator's commands, the venue's reports and its fees. The book must bind `fee_source` for `fee`. |
| `accounting` | Optional, needed only when the recording has `movements.csv` or `adoptions.csv`: `source` (the tag they are delivered under) and `max_rows` (the most rows either file may hold). |

The fixtures in `tests/fixtures` are made up.
