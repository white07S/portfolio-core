# timers

A bounded heap of one-shot timers for a synchronous decision kernel. It does no I/O and reads no
clock: the caller passes `now`. This crate has no stable Rust API yet and is not published
separately; the workspace's version policy applies. Calendars are not part of it yet.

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
that scheduled it commits. Writing the timers to durable storage is not provided here.
