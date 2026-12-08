use std::time::Duration;

use clock::Timestamp;
use timers::{CapacityTooLarge, Entry, Generation, RestoreError, TimerError, TimerFired, TimerId, Timers};

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn id(id: u64) -> TimerId {
    TimerId::new(id)
}

fn entries(timers: &Timers) -> Vec<Entry> {
    let mut entries: Vec<_> = timers.iter().collect();
    entries.sort();
    entries
}

#[test]
fn a_timer_is_due_from_its_deadline_and_consumed_once() {
    let mut timers = Timers::try_new(1).unwrap();
    for deadline in [at(9), at(10)] {
        assert_eq!(
            timers.schedule(id(1), deadline, at(10)),
            Err(TimerError::DeadlineNotLater)
        );
    }
    assert!(timers.is_empty());
    let armed = timers.schedule(id(1), at(11), at(10)).unwrap();
    assert_eq!(timers.next_deadline(), Some(at(11)));
    assert_eq!(timers.next_due(at(10)), None);
    assert_eq!(timers.consume(armed, at(10)), Err(TimerError::NotDue));
    assert_eq!(timers.next_due(at(11)), Some(armed));
    assert_eq!(timers.next_due(at(12)), Some(armed));
    let wrong_deadline = TimerFired {
        scheduled_at: at(10),
        ..armed
    };
    let wrong_generation = TimerFired {
        generation: Generation::new(armed.generation.get() + 1),
        ..armed
    };
    let wrong_id = TimerFired {
        timer_id: id(2),
        ..armed
    };
    for wrong in [wrong_deadline, wrong_generation, wrong_id] {
        assert_eq!(timers.consume(wrong, at(12)), Err(TimerError::Stale));
    }
    assert_eq!(timers.consume(armed, at(12)), Ok(()));
    assert_eq!(timers.consume(armed, at(12)), Err(TimerError::Stale));
    assert_eq!(timers.next_deadline(), None);
}

#[test]
fn an_old_firing_cannot_consume_a_replaced_or_rescheduled_timer() {
    let mut timers = Timers::try_new(1).unwrap();
    let first = timers.schedule(id(1), at(5), at(0)).unwrap();
    // The same id and deadline, so only the generation differs.
    let second = timers.schedule(id(1), at(5), at(0)).unwrap();
    assert!(second.generation > first.generation);
    assert_eq!(timers.len(), 1);
    assert_eq!(timers.consume(first, at(5)), Err(TimerError::Stale));
    assert_eq!(timers.cancel(id(1)), Ok(Some(second)));
    assert_eq!(timers.cancel(id(1)), Ok(None));
    assert_eq!(timers.next_due(at(5)), None);
    let third = timers.schedule(id(1), at(5), at(0)).unwrap();
    assert!(third.generation > second.generation);
    for old in [first, second] {
        assert_eq!(timers.consume(old, at(5)), Err(TimerError::Stale));
        assert_eq!(timers.suspend(old), Err(TimerError::Stale));
    }
    assert_eq!(timers.next_due(at(5)), Some(third));
}

#[test]
fn equal_deadlines_fire_by_id_whatever_the_order_of_scheduling() {
    for order in [[1, 2, 3], [3, 1, 2], [2, 3, 1]] {
        let mut timers = Timers::try_new(4).unwrap();
        timers.schedule(id(0), at(20), at(0)).unwrap();
        for timer in order {
            timers.schedule(id(timer), at(10), at(0)).unwrap();
        }
        let mut fired = Vec::new();
        while let Some(timer) = timers.next_due(at(20)) {
            timers.consume(timer, at(20)).unwrap();
            fired.push(timer.timer_id.get());
        }
        assert_eq!(fired, [1, 2, 3, 0]);
    }
}

#[test]
fn a_full_heap_refuses_a_new_id_and_keeps_what_it_has() {
    let mut timers = Timers::try_new(2).unwrap();
    timers.schedule(id(1), at(5), at(0)).unwrap();
    timers.schedule(id(2), at(6), at(0)).unwrap();
    let before = entries(&timers);
    assert_eq!(
        timers.schedule(id(3), at(1), at(0)),
        Err(TimerError::CapacityReached)
    );
    assert_eq!(
        timers.schedule(id(1), at(0), at(0)),
        Err(TimerError::DeadlineNotLater)
    );
    assert_eq!(entries(&timers), before);
    timers.schedule(id(2), at(1), at(0)).unwrap();
    assert_eq!(timers.next_deadline(), Some(at(1)));

    let mut none = Timers::try_new(0).unwrap();
    assert_eq!(
        none.schedule(id(1), at(1), at(0)),
        Err(TimerError::CapacityReached)
    );
    assert_eq!(
        Timers::try_new(usize::MAX).map(|_| ()),
        Err(CapacityTooLarge { capacity: usize::MAX })
    );
}

#[test]
fn a_delay_that_overflows_is_refused() {
    let mut timers = Timers::try_new(1).unwrap();
    let max = at(i64::MAX);
    for (delay, now) in [
        (Duration::from_nanos(1), max),
        (Duration::from_nanos(2), at(i64::MAX - 1)),
        (Duration::MAX, at(0)),
    ] {
        assert_eq!(
            timers.schedule_after(id(1), delay, now),
            Err(TimerError::DeadlineOverflow)
        );
    }
    assert_eq!(
        timers.schedule_after(id(1), Duration::ZERO, at(0)),
        Err(TimerError::DeadlineNotLater)
    );
    let last = timers
        .schedule_after(id(1), Duration::from_nanos(1), at(i64::MAX - 1))
        .unwrap();
    assert_eq!(last.scheduled_at, max);
    // A delay longer than i64::MAX nanoseconds fits when it starts before the epoch.
    let long = timers
        .schedule_after(id(1), Duration::from_nanos(1 << 63), at(i64::MIN))
        .unwrap();
    assert_eq!(long.scheduled_at, at(0));
}

#[test]
fn a_suspended_timer_is_not_selected_and_only_rearm_arms_it() {
    let mut timers = Timers::try_new(2).unwrap();
    let failed = timers.schedule(id(1), at(5), at(0)).unwrap();
    let other = timers.schedule(id(2), at(7), at(0)).unwrap();
    assert_eq!(timers.rearm(id(1), at(9), at(6)), Err(TimerError::NotSuspended));
    timers.suspend(failed).unwrap();
    assert_eq!(timers.len(), 2);
    assert_eq!(timers.next_due(at(7)), Some(other));
    timers.consume(other, at(7)).unwrap();
    assert_eq!(timers.next_due(at(100)), None);
    assert_eq!(timers.next_deadline(), None);

    assert_eq!(timers.schedule(id(1), at(9), at(6)), Err(TimerError::Suspended));
    assert_eq!(timers.cancel(id(1)), Err(TimerError::Suspended));
    assert_eq!(timers.consume(failed, at(7)), Err(TimerError::Suspended));
    assert_eq!(timers.suspend(failed), Err(TimerError::Suspended));
    assert_eq!(
        timers.rearm(id(1), at(6), at(6)),
        Err(TimerError::DeadlineNotLater)
    );
    assert_eq!(
        entries(&timers),
        [Entry {
            timer: failed,
            suspended: true
        }]
    );

    let again = timers.rearm(id(1), at(9), at(6)).unwrap();
    assert!(again.generation > other.generation);
    assert_eq!(timers.consume(failed, at(9)), Err(TimerError::Stale));
    assert_eq!(timers.next_due(at(9)), Some(again));
}

#[test]
fn copying_restores_timers_suspension_and_the_generation_counter() {
    let mut committed = Timers::try_new(3).unwrap();
    let failed = committed.schedule(id(1), at(5), at(0)).unwrap();
    let armed = committed.schedule(id(2), at(6), at(0)).unwrap();
    committed.suspend(failed).unwrap();
    let mut working = Timers::try_new(3).unwrap();
    working.copy_from(&committed);
    working.consume(armed, at(6)).unwrap();
    let discarded = working.schedule(id(3), at(8), at(6)).unwrap();

    working.copy_from(&committed);
    assert_eq!(entries(&working), entries(&committed));
    assert_eq!(working.next_due(at(8)), Some(armed));
    // A discarded turn run again gets the same generation.
    assert_eq!(working.schedule(id(3), at(8), at(6)), Ok(discarded));
}

#[test]
fn firing_layout_is_within_the_message_budget() {
    // An input message, tag and sequencing included, is at most 512 bytes and 16-byte aligned.
    assert_eq!(size_of::<TimerFired>(), 24);
    assert!(align_of::<TimerFired>() <= 16);
    assert_eq!(size_of::<TimerId>(), 8);
    assert_eq!(size_of::<Generation>(), 8);
    assert_eq!(size_of::<TimerError>(), 1);
}

fn saved(timer_id: u64, generation: u64) -> Entry {
    Entry {
        timer: TimerFired {
            timer_id: id(timer_id),
            generation: Generation::new(generation),
            scheduled_at: at(10),
        },
        suspended: false,
    }
}

#[test]
fn restore_gives_the_saved_heap_and_arming_continues_its_generations() {
    let mut source = Timers::try_new(3).unwrap();
    let first = source.schedule(id(1), at(10), at(0)).unwrap();
    source.schedule(id(2), at(20), at(0)).unwrap();
    source.schedule(id(3), at(30), at(0)).unwrap();
    source.cancel(id(3)).unwrap();
    source.suspend(first).unwrap();

    let mut restored = Timers::try_new(3).unwrap();
    restored.schedule(id(9), at(1), at(0)).unwrap();
    restored.restore(source.iter(), source.last_generation()).unwrap();
    assert_eq!(entries(&restored), entries(&source));
    assert_eq!(restored.last_generation(), 3);
    assert_eq!(restored.next_deadline(), Some(at(20)));
    let next = restored.schedule(id(4), at(40), at(0)).unwrap();
    assert_eq!(next.generation, Generation::new(4));
}

#[test]
fn a_refused_restore_changes_nothing() {
    let mut timers = Timers::try_new(2).unwrap();
    timers.schedule(id(7), at(10), at(0)).unwrap();
    let before = entries(&timers);
    let cases: [(&[Entry], RestoreError); 5] = [
        (
            &[saved(1, 1), saved(2, 2), saved(3, 3)],
            RestoreError::CapacityReached,
        ),
        (&[saved(1, 1), saved(1, 2)], RestoreError::Duplicate),
        (&[saved(1, 2), saved(2, 2)], RestoreError::Duplicate),
        (&[saved(1, 0)], RestoreError::Generation),
        (&[saved(1, 6)], RestoreError::Generation),
    ];
    for (given, refusal) in cases {
        assert_eq!(timers.restore(given.iter().copied(), 5), Err(refusal));
        assert_eq!(entries(&timers), before);
        assert_eq!(timers.last_generation(), 1);
    }
}

#[test]
fn restore_takes_a_million_timers() {
    // Too many to compare every entry with every earlier one in a test run.
    const COUNT: u64 = 1 << 20;
    // Multiplying by an odd number puts the values below a power of two out of order.
    let given = |index: u64| {
        let mixed = index * 0x9E37_79B1 % COUNT;
        saved(mixed, mixed + 1)
    };
    let mut timers = Timers::try_new(usize::try_from(COUNT).unwrap()).unwrap();
    timers.restore((0..COUNT).map(given), COUNT).unwrap();
    assert_eq!(timers.len(), timers.capacity());
    assert_eq!(timers.last_generation(), COUNT);
    for index in [0, 1, COUNT / 2, COUNT - 1] {
        let entry = given(index);
        assert_eq!(
            timers
                .iter()
                .find(|held| held.timer.timer_id == entry.timer.timer_id),
            Some(entry)
        );
    }
}
