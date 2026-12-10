# backtest

Reads a recorded market-data history from files, refusing before any run starts what it
cannot place unambiguously, and runs it through a node and a simulated venue, writing the node's
journal, which it can then check by replaying it. The report is not built yet. Strategies are
code, so there is no ready-made executable: [your program](#the-command-line) supplies them.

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
    {"tag": 2, "name": "feed-two", "continuity": "ingress_counter"}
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

| File | Columns |
|---|---|
| `quotes.csv` | `source,instrument,event_time,sequence,bid_price,bid_size,ask_price,ask_size` |
| `trades.csv` | `source,instrument,event_time,sequence,price,quantity,aggressor` |
| `bars.csv` | `source,instrument,event_time,sequence,open_time,open,high,low,close,volume` |

A quote side with neither price nor size is empty. `aggressor` is `buy`, `sell` or `unknown`.
For a bar, `event_time` is its close and `open_time` must be earlier. A recording carries no
receive time: the reader sets it equal to the event time.

## Refusals

The first problem stops the read and names the file and row (the line of the file; the column
names are row 1): a missing column, a number that does not parse or is out of range, a source
or instrument not in the header, a `sequence` that is missing for a `native` source or present
for an `ingress_counter` one, a quote side with only half its fields, an event time that goes
backwards or a sequence that does not increase within a stream (source, instrument and kind).
The reader never sorts or repairs. Whether a price fits an instrument's grid or a bar's high is
above its low is the data engine's admission check, not the reader's.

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
  next due timer and the next thing the venue does. At one time, timers run first, then the
  venue's reports, then recorded events in the recording's order. Nothing reads a real clock
  or a random source.
- **Start.** The run starts the node at `start` and reports the venue session connected. After
  the first event with which every instrument's reference is usable (or closed), it sends
  `Reconcile` for the account and then releases the start-up hold, as `operator`. The venue
  holds no cash, so that one report is completed with the book's opening cash.
- **End.** After the last event the run goes on until the venue has nothing left to report and
  no order of it is working, which is at the latest the last order deadline. Timers alone do
  not keep it going.
- **Limits.** One book, and one instrument traded at the venue. A strategy that asks for an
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
in (`Finished::state`). It only reads the journal and has no setting. Pass `--verify` on
[the command line](#the-command-line), or call it in your tests:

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

## The command line

Your program composes the run; `Arguments` reads its command line:

```rust,ignore
use backtest::{Arguments, Composition, Parser as _};

let finished = Arguments::parse()
    .run(Composition {
        node: &setup,
        settings: &settings,
        script: sim_venue::Script::new(),
        strategies: || vec![(StrategyTag(1), strategy())],   // made anew for the run and each replay
        detectors: &[],
        journal,
        runtime,
        strategy_id,
        build_id,
    })
    .await?;
```

```text
<program> <recording> [--verify]
```

| Argument | Meaning |
|---|---|
| `<recording>` | The directory of the recording. Required. |
| `--verify` | After the run, [check its journal](#the-self-check); a difference is an error. Off unless given. |

## Configuration

There are no defaults. `NodeSetup` holds `settings` (`NodeSettings`), `definitions` and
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
| `instrument` | The instrument the simulated venue trades. |
| `participation` | As `sim-venue`'s setting, decimal text. |
| `fees` | `per_unit`, `rate`, `minimum` (decimal text) and `timing`: `"with_fill"`, `{"after": ns}` or `{"before": ns}`. |
| `latency` | Nanoseconds from when the venue reports something to when the node receives it; may be 0. The outcome of a send is immediate. |
| `operator` | The principal tag the run reconciles and releases with; it needs the `release_hold` role at node scope. |
| `operator_source`, `venue_source`, `fee_source` | The source tags of the operator's commands, the venue's reports and its fees. The book must bind `fee_source` for `fee`. |

The fixtures in `tests/fixtures` are made up.
