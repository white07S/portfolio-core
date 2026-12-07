# clock

Nanosecond UTC timestamps and a single source of time, with no dependencies or async runtime.
The session and transport share this crate so consumers need no transport dependency to use time.

`Timestamp` is a `Copy` value holding signed 64-bit nanoseconds since the Unix epoch, covering
approximately 1677–2262. `from_unix_nanos` and `unix_nanos` preserve every bit. The compatible
millisecond methods saturate on construction and round down on output, including negative
timestamps. Duration addition saturates; elapsed time is zero when the earlier value is later.

`Clock::now` supplies time to a caller, which passes it into decision code. `RealClock` anchors
wall time once and advances by monotonic elapsed time. It does not follow subsequent wall-clock
corrections or re-anchor against drift. `SimulatedClock` moves only when explicitly advanced;
a backwards advance returns `BackwardsTime` and leaves it unchanged.

```rust
use clock::{Clock, SimulatedClock, Timestamp};

let start = Timestamp::from_unix_nanos(1_000_000_001);
let mut clock = SimulatedClock::new(start);
let next = Timestamp::from_unix_nanos(1_000_000_002);
clock.advance_to(next)?;
assert_eq!(clock.now(), next);
assert!(clock.advance_to(start).is_err());
assert_eq!(next.unix_millis(), 1_000);
# Ok::<(), clock::BackwardsTime>(())
```

Sleeping, scheduling and runtime deadlines belong to the caller, outside this crate. A clock
implementation must return nondecreasing timestamps. The trait imposes no threading bound;
callers such as `session-uds` can require `Send + Sync` when sharing it across tasks.
