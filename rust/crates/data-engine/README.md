# data-engine

The one admission path for market data. It does no I/O and reads no clock: you pass the source
bound to the ingress that delivered a record, the processing time and the record. It checks the
record, keeps the latest accepted observation of each configured stream in a bounded
`cache::State`, and writes the outcome to your `Output`. Nothing allocates after construction. An
observation is not permission to trade.

An `Observation` is a `market-data` quote, trade or bar (a bar names its interval) with the
instrument revision, stream generation and sequence number. A stream is a source, instrument and
event kind. Its `Continuity` is declared: `Native` sequence numbers come from the source;
`IngressCounter` numbers come from the adapter and say nothing about loss upstream.

## Checks

They run in this order and never sort, repair or round a record. A refused record does not move
the cursor or replace the latest observation. "Hold" is a request for a halt of the instrument,
or of the node if the instrument is not configured.

| Check | Outcome |
|---|---|
| source, stream, instrument, revision | `UnknownSource`, `WrongSource`, `UnknownInstrument`, `UnknownStream`, `UnknownRevision`; hold |
| shape, price sign and grid, quantity lot (not bar volume) | `InvalidShape`: also a crossed quote, or a bar without `open_time` before its close and `low` ≤ `open`, `close` ≤ `high` |
| configured inclusive bounds | `DataBounds` |
| same sequence as the latest, same contents (receive time aside) | `DuplicateData` |
| same sequence, other contents | `DuplicateConflict`; hold |
| lower sequence, or another generation | `OutOfOrder`; hold |
| skipped sequence numbers | accepted with `GAP` and the missing range; hold |
| event time before the latest | `TimeRegression`; hold |
| a bar whose open and close time are not an expected bar of the calendar, also one outside its coverage | `UnexpectedBar` |
| a bar at the latest close time | `BarRevisionUnsupported` |
| received after `now`, or event time beyond receive time plus `max_clock_skew` | `FutureData`; hold |
| event time ahead within the skew | accepted with `CLOCK_SKEW` |
| a quote with a side missing | accepted with `ONE_SIDED` |
| a quote or trade at or past `max_age` in an open session | accepted as `Stale`; hold |
| a quote or trade in a closed session | accepted as `Closed`; no hold |
| a recovery that is not a later generation | `StaleGeneration` |

`GAP`, `CONFLICT`, `OUT_OF_ORDER` and `MISSING_BAR` stay with the stream: a later good record does
not clear them. Only a [recovery](#recovery) does.

## Adjusted bars

By default the instrument's tick and tick table apply. For a series adjusted for splits or
dividends, set `bar_price_step` on its entry in `data.streams`. For example, with `"0.005"`,
an open of `10.015` is valid even on an instrument with a cent tick, while `10.016` is off
the stream's grid. The step must be positive decimal text that fits a `Price` exactly (up to
nine decimal places). All four prices must be exact multiples and still satisfy the instrument's
sign rule and the stream's bounds. Quotes and trades refuse the setting.

Strategies receive these bars as usual. Startup refuses a `data.references` entry for such a
stream, even when the step equals the current tick. For a cross-source comparison, use two
streams on the instrument grid or two with the same explicit step and the same adjustment basis.

Restore checks the latest stored bar against the current manifest. To change or remove
`bar_price_step` on a journal you already use, start a new stream.

## Quality over time

Whether an observation is current depends on a `timers::Calendar` you load at startup: its
sessions, listings and expected bars are authoritative, and the engine infers no weekday or
holiday. Each verdict is a `Freshness`:

| Stream | `Current` | `Stale` | `Closed` | `Unknown` | `NoData` |
|---|---|---|---|---|---|
| quote, trade | session open and age below `max_age` | session open and age at or above `max_age` | the stream's session is closed | the time is outside the calendar's coverage | no observation |
| bar | no expected bar that closes after the latest one has reached its grace deadline | otherwise | never: a closed session keeps the last completed bar | outside the coverage | no bar yet |

Closure alone is neither stale nor a defect, and asks for no hold; at reopening the age is
computed again. A quote or trade stream gives no reference while closed, a bar stream does.
`Stale` quotes and trades, `Unknown` and a missed bar each ask for a hold (`Cause::Stale`,
`Cause::CalendarUnavailable`, `Cause::MissingBar`). Only `Cause::Stale` ends by itself:
`DataState::stale_cleared` says whether an instrument's quote and trade streams still show it.

An expected bar is the calendar's interval: the same open and close time. Any other bar is
refused, so it never replaces an expected one. A stream owes every expected bar of its schedule,
also before its first one. A bar that is not there by its close plus `bar_grace` is
`MISSING_BAR`, even if it comes later. One that a later bar overtakes can no longer be admitted,
because close times only move forward; it too becomes `MISSING_BAR` at its deadline, not before
(`Entry::overtaken` remembers it until then). A stream that starts part-way through the
calendar's coverage therefore reports a miss at its first check; start it with a
[recovery](#recovery) once you have a complete baseline. A bar that arrives at the very time of
its deadline counts as present if its input is processed before the timer, as the node's
recorded order decides.

Silence is noticed through one timer. `admit`, `recover` and `check` ask for it with
`Output::timer`, only when its deadline changes: the first time after `now` at which an age
expires, a session opens or closes, or a bar falls due. Call `check` when it fires, and once at
start. It judges every stream at the time you pass, reports each change as a `QualityChange`
and is idempotent, so a late or repeated timer cannot let a stale observation through.

Give the engine a due timer before any input of a later time. A timer and an input of the same
time may go in either order: an input given first counts as arriving before the deadline. A
timer that is due, or that was armed again with `timer_rearmed` after a failed check, stays asked
for until `check` has run: `admit` and `recover` judge only their own stream, so they neither move
nor cancel it. A late timer does not hide a bar their own
stream had already missed: both record that first.
`DataState::freshness` and `reference` compute the verdict afresh from the calendar, so a
decision never relies on the last report.

## Recovery

`recover` starts a later generation of a stream from a complete baseline record. The baseline
passes the checks of any record except its sequence number: it must name a later generation than
the stream's, and its event time must not go back. It becomes the latest observation, the cursor
moves to its sequence and the unresolved defects are cleared and reported in `Recovered`, with one
exception. A bar stream is judged for overdue closes at the recovery's time, as `check` judges it.
If a close later than the baseline's has reached its grace deadline, the stream has `MISSING_BAR`:
a miss already open stays open, is not reported as cleared and asks for no second hold, and
otherwise the recovery records the miss and asks for `Cause::MissingBar`. A later baseline that
brings the bar clears it. Where the calendar cannot judge the stream at that time, as after its
coverage has ended, the freshness is `Unknown`: a miss already open stays open, whatever the
baseline brings, and the baseline is judged for no new miss, as `check` records none there. The
stream is first judged as it stood just before the recovery, so a miss that no check has recorded
is recorded and then cleared or kept like any other, also when the timer was armed again later
after a failed check. A
refused recovery (`StaleGeneration`, or any other refusal) leaves the defects in place. For an
`IngressCounter` stream the baseline establishes continuity from the adapter to the node, and
claims nothing about the upstream feed.

## Reference prices

`DataState::reference` returns the price of the one configured stream, without fallback, if its
observation is of the selected revision, has no defect and is current at the time you pass. A
midpoint needs both sides and must be exact in a `Price`; it need not be on the tick grid.
Continuity does not matter.

```rust
use std::sync::Arc;

use data_engine::{DataConfig, DataState, Revision, Settings, Unusable};
use ids::InstrumentId;
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::Currency;
use rust_decimal::Decimal;
use timers::{Calendar, Interval};

# fn settings() -> Settings {
#     serde_json::from_str(r#"{"capacity":{"instruments":1,"revisions":1,"streams":1},
#     "streams":[{"source":1,"instrument":"ACME","revision":1,"kind":"quote",
#     "continuity":"native","generation":1,"baseline_sequence":0,
#     "venue":"XTST","max_age":1000000000,
#     "bounds":{"min_price":"1","max_price":"100","max_quantity":"10"}}],
#     "references":[{"instrument":"ACME","source":1,"field":"midpoint"}]}"#).unwrap()
# }
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let id = InstrumentId::new("ACME")?;
let tick = Decimal::new(1, 2);
let usd = Currency::new("USD", 2)?;
let instrument = Instrument {
    id,
    spec: InstrumentSpec::new(tick, Decimal::ONE, Decimal::ZERO, usd, PriceSign::Positive)?,
    tick_table: TickTable::flat(tick)?,
};
// The resolved calendar: one session stream with ACME listed at the venue `XTST`.
let at = clock::Timestamp::from_unix_nanos;
let session = ids::SessionId::new(1);
let calendar = Calendar::new(
    1,
    Interval { start: at(0), end: at(1_000_000_000_000) },
    vec![timers::SessionIntervals {
        id: session,
        intervals: vec![Interval { start: at(0), end: at(500_000_000_000) }],
    }],
    vec![timers::Listing { venue: ids::VenueId::new("XTST")?, instrument: id, session }],
)?;
let config = DataConfig {
    settings: settings(), // the `data` section of your configuration
    revisions: Arc::from([Revision {
        revision: 1,
        instruments: InstrumentSet::new(vec![instrument])?,
    }]),
    calendar: Arc::new(calendar),
};
let state = <DataState as cache::State>::try_new(&config)?;
assert_eq!(state.reference(&id, at(1)), Err(Unusable::NoObservation));
# Ok(())
# }
```

`admit` takes a record, `select_revision` another preloaded definition of an instrument, `check`
a timer or the start, and `recover` a baseline. The [`node`](../node/README.md) crate implements
`Output` for its data emitter, arms the engine's timer and saves the partition in snapshots. The
settings are listed in the [configuration reference](../../../README.md#configuration-reference).
