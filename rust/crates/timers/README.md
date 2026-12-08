# timers

A bounded heap of one-shot timers and immutable trading calendars for a synchronous decision
kernel. It does no I/O and reads no
clock: the caller passes `now`. This crate has no stable Rust API yet and is not published
separately; the workspace's version policy applies.

```rust
use clock::Timestamp;
use std::time::Duration;
use timers::{TimerError, TimerId, Timers};

let now = Timestamp::from_unix_millis(1_000);
let mut timers = Timers::try_new(8)?;
let id = TimerId::new(1);
timers.schedule_after(id, Duration::from_secs(5), now)?;
assert_eq!(timers.next_due(now), None);

let later = Timestamp::from_unix_millis(6_000);
let fired = timers.next_due(later).expect("the timer is due");
assert_eq!(fired.timer_id, id);
timers.consume(fired, later)?;
// A firing is good once.
assert_eq!(timers.consume(fired, later), Err(TimerError::Stale));
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Rules

- **Capacity** is required (`Timers::try_new`, no default) and its memory is reserved there.
  Nothing allocates afterwards. A full heap refuses a new id and evicts nothing.
- **One timer per id.** Scheduling an id that is armed replaces its deadline.
- **Deadlines** are later than the `now` of the call that sets them. `schedule_after` refuses a
  delay that overflows the timestamp range instead of saturating.
- **Generations** come from one counter for the whole heap, so a number is never used twice: a
  firing taken before its timer was cancelled or replaced is refused as `Stale`, even if the
  same id has been scheduled again.
- **Order** is `(deadline, timer_id, generation)`. `next_due` returns the first armed timer in
  that order without removing it; `consume` removes it after checking its id, generation,
  deadline and that it is due. A timer is one-shot: to repeat, schedule the next deadline.
- **Suspension** keeps a timer whose firing failed, so that it is not selected again and again.
  It keeps its slot. `schedule` and `cancel` refuse it; only `rearm` arms it again, with a new
  generation. Deciding when that is safe belongs to the caller.

Lookup by id (replace, cancel, consume, suspend, rearm) takes time linear in the number of
timers held; `next_due` and `next_deadline` take constant time.

## State banks

A kernel that keeps committed and working state holds one `Timers` in each, built with the same
capacity, and restores one from the other with `copy_from`, which copies the generation counter
too. Select due timers from the committed one, so that a timer takes effect only after the turn
that scheduled it commits.

This crate stores nothing. To save timers, take `iter` and `last_generation`; `restore` loads them
into a heap with room for them and refuses a repeated id or generation, or a generation that is
zero or later than the last one given out. It finds repeats by sorting a copy and comparing
neighbours, in O(n log n) time. Call it outside a turn: it is allowed to allocate.

## Calendars

A `Calendar` says when each session stream is open. You supply it: there is no calendar
provider, time-zone database or holiday service. Resolve holidays, breaks, early closes, local
time and daylight saving to UTC before building it.

```rust
use clock::Timestamp;
use ids::{InstrumentId, VenueId};
use timers::{Calendar, Interval, Listing, SessionId, SessionIntervals, Status};

let at = Timestamp::from_unix_millis;
let span = |start, end| Interval { start: at(start), end: at(end) };
let venue = VenueId::new("XEXA")?;
let instrument = InstrumentId::new("EXAMPLE")?;
let regular = SessionId::new(1);
let calendar = Calendar::new(
    1, // your version of this data
    span(0, 10_000), // coverage
    vec![SessionIntervals { id: regular, intervals: vec![span(1_000, 4_000), span(5_000, 8_000)] }],
    vec![Listing { venue, instrument, session: regular }],
)?;

let schedule = calendar.schedule_for(&venue, &instrument).expect("listed");
assert_eq!(schedule.status(at(1_000)), Status::Open);
assert_eq!(schedule.status(at(4_000)), Status::Closed);
assert_eq!(schedule.status(at(10_000)), Status::Unknown);
let next = schedule.next_boundary(at(4_000)).expect("covered");
assert_eq!((next.at, next.status), (at(5_000), Status::Open));
# Ok::<(), Box<dyn std::error::Error>>(())
```

- **Intervals** and the coverage are half-open, `[start, end)`. Within one session stream the
  intervals are given in time order, do not overlap (one may start where another ends) and lie
  within the coverage. Different streams may overlap. A stream without intervals is closed
  throughout the coverage.
- **Listings** give each instrument at a venue one session stream; several may share it.
- **Outside the coverage** the status is `Unknown`, not open or closed. An unlisted instrument
  has no schedule. What to do in either case belongs to the caller.
- **Boundaries** are interval starts and ends and the coverage's own. `next_boundary` returns
  the first one later than the time given, and `None` from the end of the coverage on. To learn
  that the coverage has run out, schedule a timer at `coverage().end`.
- **Immutable:** a calendar cannot be changed once built. `version`, `coverage`, `schedules`
  and `listings` return everything it holds, so it can be recorded and rebuilt.
- **Memory:** building may allocate, and its size follows the data supplied; lookups take
  logarithmic time and do not allocate.

### Expected bars

`Calendar::with_bars` adds the bars you expect, so that a missing one can be told from a holiday.
A bar schedule has your id, the session stream it belongs to and each bar's open and close time.
Nothing is derived from a period: give no bars for a holiday, and the shortened ones for an early
close.

```rust
use clock::Timestamp;
use std::time::Duration;
use timers::{BarIntervals, BarScheduleId, Calendar, Interval, SessionId, SessionIntervals};

let at = Timestamp::from_unix_nanos;
let span = |start, end| Interval { start: at(start), end: at(end) };
let session = SessionId::new(1);
let daily = BarScheduleId::new(1);
// A full day, a holiday and a short day.
let days = vec![span(100, 180), span(300, 340)];
let calendar = Calendar::new(
    1,
    span(0, 400),
    vec![SessionIntervals { id: session, intervals: days.clone() }],
    vec![],
)?
.with_bars(vec![BarIntervals { id: daily, session, intervals: days }])?;

let bars = calendar.bar_schedule(daily).expect("given");
let grace = Duration::from_nanos(5);
assert_eq!(bars.previous_bar(at(250)), Some(span(100, 180)));
assert_eq!(bars.next_bar(at(250)), Some(span(300, 340)));
// The short day's bar must have arrived five nanoseconds after it closes.
assert_eq!(bars.last_due(at(344), grace), Some(span(100, 180)));
assert_eq!(bars.last_due(at(345), grace), Some(span(300, 340)));
assert_eq!(bars.next_due(at(340), grace), Some(span(300, 340)));
// Outside the coverage nothing is known.
assert_eq!(bars.previous_bar(at(400)), None);
# Ok::<(), timers::CalendarError>(())
```

- **Bars** of one schedule are given in time order and do not overlap. Each opens and closes in
  its session's open time; one may span a break, so a daily bar can cover a day with a lunch
  break. Several schedules may share a session.
- **Closes:** `previous_bar(at)` is the last bar closing at or before `at`, `next_bar(after)` the
  first closing later.
- **Grace** is yours to choose and is passed in. A bar falls due at its close plus the grace,
  that instant included: `last_due` is the last bar that is due, `next_due` the first that is
  not yet, whose deadline is `bar.end.plus(grace)`.
- **Coverage:** every lookup returns `None` at a time outside it. `None` also means that the
  coverage holds no such bar, so never read it as "no bar is due".
- `bar_schedules` returns everything given, to record and rebuild with the rest of the calendar.

### Execution phases

`Calendar::with_phases` adds, for each session occurrence, when each execution phase trades and
takes orders. A `PhaseId` names the session stream, your number for the occurrence and the phase
(`Continuous` or `ClosingAuction`); orders carry the same value.

```rust
use clock::Timestamp;
use timers::{
    Calendar, ExecutionPhase, Interval, PhaseId, PhaseIntervals, SessionId, SessionIntervals,
};

let at = Timestamp::from_unix_nanos;
let span = |start, end| Interval { start: at(start), end: at(end) };
let session = SessionId::new(1);
let auction = PhaseId { session, occurrence: 1, phase: ExecutionPhase::ClosingAuction };
let calendar = Calendar::new(
    1,
    span(0, 400),
    vec![SessionIntervals { id: session, intervals: vec![span(100, 200)] }],
    vec![],
)?
.with_phases(vec![PhaseIntervals {
    id: auction,
    execution: span(210, 220),
    entry: span(190, 210),
    cut_off: at(205),
}])?;

let record = calendar.phase(auction).expect("given");
assert!(record.admits_entry(at(204)));
assert!(!record.admits_entry(at(205)));
assert!(record.executes_at(at(210)));
// Nothing stands in for a phase that was not given.
let continuous = PhaseId { phase: ExecutionPhase::Continuous, ..auction };
assert_eq!(calendar.phase(continuous), None);
# Ok::<(), timers::CalendarError>(())
```

| `PhaseIntervals` field | Type | Meaning | Default | Example |
|---|---|---|---|---|
| `id` | `PhaseId` | session stream, occurrence number and phase | required | session 1, occurrence 1, `ClosingAuction` |
| `execution` | `Interval` | when orders of the phase may execute | required | `[210, 220)` |
| `entry` | `Interval` | when the venue takes orders for it, with any collection period | required | `[190, 210)` |
| `cut_off` | `Timestamp` | the venue's submission cut-off; no order is submitted at or after it | required | `205` |

- **Intervals** are half-open, not empty and within the coverage. Entry starts no later than
  execution does and ends no later, and `entry.start < cut_off <= entry.end`.
- **Occurrences:** each phase of an occurrence is given once. For one session stream and phase,
  a higher occurrence number executes after the lower one's execution has ended.
- **Continuous** execution starts and ends in its stream's open time. It may span a break, and
  `executes_at` is false during it; `admits_entry` follows the entry interval alone. A closing
  auction may execute outside the stream's open time.
- **Unknown or unsupported:** a phase that was not given has no record, and `phase_for` also
  returns `None` for an instrument not listed in that stream. Never use another phase instead.
  Instruments that support different phases need different session streams.
- **Cut-off:** it ends submission only; `executes_at` stays true for a resting order.
- **Lookups** hand out references to the calendar's own records and never copy one: a
  `PhaseRecord` owns its session breaks and is not `Clone`.
- `phases` returns every record, and `PhaseRecord::intervals` what it was built from, to record
  with the calendar's version and rebuild it.
