//! The quality lifecycle: calendar-aware age, closed status, expected-bar deadlines and recovery.
//! History, live and replay are compared through the node, in its tests.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test by panicking"
)]
#![allow(dead_code, reason = "the made-up configuration is shared with other tests")]
#![allow(clippy::indexing_slicing, reason = "an index out of range fails the test")]

mod common;

use cache::{State, Write};
use clock::Timestamp;
use common::*;
use data_engine::{
    Cause, DataState, Defects, Freshness, Observation, QualityChange, Refusal, SettingsError, StreamKey,
    StreamKind, Unusable, Value, admit, check, recover, reference_price,
};
use market_data::{Quote, SourceTag};

fn state() -> DataState {
    DataState::try_new(&config()).unwrap()
}

fn feed(state: &mut DataState, bound: u16, now: i64, observation: &Observation) -> Vec<Out> {
    let mut sink = Sink(Vec::new());
    let Ok(()) = admit(
        Write::new(state),
        SourceTag::new(bound),
        at(now),
        observation,
        &mut sink,
    );
    sink.0
}

fn tick(state: &mut DataState, now: i64) -> Vec<Out> {
    let mut sink = Sink(Vec::new());
    let Ok(()) = check(Write::new(state), at(now), &mut sink);
    sink.0
}

fn heal(state: &mut DataState, bound: u16, now: i64, baseline: &Observation) -> Vec<Out> {
    let mut sink = Sink(Vec::new());
    let Ok(()) = recover(
        Write::new(state),
        SourceTag::new(bound),
        at(now),
        baseline,
        &mut sink,
    );
    sink.0
}

/// `into`, restored from what `from` saves.
fn restored(mut into: DataState, from: &DataState) -> DataState {
    into.restore(
        from.revisions(),
        from.streams().map(|stream| (stream.key, *stream.entry)),
        from.armed(),
        from.rearmed(),
    )
    .unwrap();
    into
}

/// Only the quote and trade streams, for tests of age: a configured bar stream owes its bars.
fn age_state() -> DataState {
    let mut settings = settings();
    settings.streams.truncate(2);
    DataState::try_new(&config_of(settings)).unwrap()
}

fn key(source: u16, kind: StreamKind) -> StreamKey {
    StreamKey {
        source: SourceTag::new(source),
        instrument: acme(),
        kind,
    }
}

fn quote_stream() -> StreamKey {
    key(1, StreamKind::Quote)
}

fn bar_stream() -> StreamKey {
    key(2, StreamKind::Bar(data_engine::BarInterval(1)))
}

fn without_timers(outputs: Vec<Out>) -> Vec<Out> {
    outputs
        .into_iter()
        .filter(|out| !matches!(out, Out::Timer(_)))
        .collect()
}

fn timer(outputs: &[Out]) -> Option<Option<Timestamp>> {
    outputs.iter().rev().find_map(|out| match out {
        Out::Timer(deadline) => Some(*deadline),
        Out::Admitted(_)
        | Out::Revision(_)
        | Out::Refused(_)
        | Out::Hold(..)
        | Out::Quality(_)
        | Out::Recovered(_) => None,
    })
}

fn freshness(outputs: &[Out]) -> Freshness {
    match outputs.first() {
        Some(Out::Admitted(admitted)) => admitted.freshness,
        Some(Out::Quality(QualityChange { freshness, .. })) => *freshness,
        other => panic!("no verdict: {other:?}"),
    }
}

#[test]
fn a_quote_is_stale_at_exactly_max_age_in_an_open_session() {
    for (now, expected, holds) in [
        (10 + 999, Freshness::Current, false),
        (10 + 1000, Freshness::Stale, true),
    ] {
        let mut state = state();
        let mut observation = quote(101, 10, "10", "10.02");
        // Received later than the event, as a delayed record is.
        observation.value = data_engine::Value::Quote(market_data::Quote::new(
            header(1, 10, now),
            level("10"),
            level("10.02"),
        ));
        let outputs = without_timers(feed(&mut state, 1, now, &observation));
        assert_eq!(freshness(&outputs), expected);
        assert_eq!(outputs.contains(&Out::Hold(Some(acme()), Cause::Stale)), holds);
    }
}

#[test]
fn closure_is_not_staleness_and_reopening_recomputes_the_age() {
    let mut state = age_state();
    // Fresh near the close.
    let outputs = feed(&mut state, 1, 99_500, &quote(101, 99_500, "10", "10.02"));
    assert_eq!(freshness(&outputs), Freshness::Current);
    assert_eq!(state.reference(&acme(), at(99_600)), Ok(price("10.01")));

    // The session closes: a closed status, no hold, no price.
    let closed = tick(&mut state, 100_000);
    assert_eq!(freshness(&closed), Freshness::Closed);
    assert!(
        !closed.iter().any(|out| matches!(out, Out::Hold(..))),
        "{closed:?}"
    );
    assert_eq!(
        state.reference(&acme(), at(150_000)),
        Err(Unusable::NotFresh(Freshness::Closed))
    );
    // Silence through the closure raises nothing.
    assert_eq!(without_timers(tick(&mut state, 150_000)), []);

    // At reopening the old quote is far past `max_age` before any proposal can use it.
    assert_eq!(
        state.reference(&acme(), at(200_000)),
        Err(Unusable::NotFresh(Freshness::Stale))
    );
    let reopened = tick(&mut state, 200_000);
    assert_eq!(freshness(&reopened), Freshness::Stale);
    assert!(reopened.contains(&Out::Hold(Some(acme()), Cause::Stale)));

    // A record admitted while closed is `Closed`, however old its event.
    let mut other = age_state();
    let outputs = feed(&mut other, 1, 150_000, &quote(101, 100, "10", "10.02"));
    assert_eq!(freshness(&outputs), Freshness::Closed);
    assert!(!outputs.iter().any(|out| matches!(out, Out::Hold(..))));
}

#[test]
fn silence_past_expiry_is_noticed_by_the_timer_once() {
    let mut state = age_state();
    let outputs = feed(&mut state, 1, 10, &quote(101, 10, "10", "10.02"));
    // The next change is the expiry; the engine asks for exactly that timer.
    assert_eq!(timer(&outputs), Some(Some(at(1010))));
    assert_eq!(state.armed(), Some(at(1010)));
    assert_eq!(state.next_deadline(at(10)), Some(at(1010)));

    // A timer that fires early or twice changes nothing.
    assert_eq!(tick(&mut state, 1009), []);

    let fired = tick(&mut state, 1010);
    assert_eq!(freshness(&fired), Freshness::Stale);
    assert!(fired.contains(&Out::Hold(Some(acme()), Cause::Stale)));
    // After the expiry the next change is the close of the session.
    assert_eq!(timer(&fired), Some(Some(at(100_000))));
    assert_eq!(tick(&mut state, 1010), []);

    // A late timer gives the same verdict as a punctual one.
    let mut late = state_with_quote();
    assert_eq!(freshness(&tick(&mut late, 5000)), Freshness::Stale);
}

fn state_with_quote() -> DataState {
    let mut state = age_state();
    feed(&mut state, 1, 10, &quote(101, 10, "10", "10.02"));
    state
}

#[test]
fn a_time_outside_the_calendar_is_unknown_and_holds() {
    let mut state = state_with_quote();
    let outputs = tick(&mut state, 400_000);
    assert_eq!(freshness(&outputs), Freshness::Unknown);
    assert!(outputs.contains(&Out::Hold(Some(acme()), Cause::CalendarUnavailable)));
    assert_eq!(
        state.reference(&acme(), at(400_000)),
        Err(Unusable::NotFresh(Freshness::Unknown))
    );
    // Not a closed holiday: a second look reports nothing new.
    assert_eq!(without_timers(tick(&mut state, 400_001)), []);
}

#[test]
fn an_input_at_the_first_instant_of_the_coverage_is_not_judged_before_it() {
    let unavailable = Out::Hold(Some(acme()), Cause::CalendarUnavailable);
    let mut recorded = age_state();
    tick(&mut recorded, 0);
    let mut recovered = age_state();
    tick(&mut recovered, 0);
    let mut next = quote(1, 0, "10", "10.02");
    next.generation = 8;

    let admitted = feed(&mut recorded, 1, 0, &quote(101, 0, "10", "10.02"));
    let healed = heal(&mut recovered, 1, 0, &next);
    assert_eq!(cleared(&healed), Defects::NONE);
    for outputs in [admitted, healed] {
        assert_eq!(freshness(&outputs), Freshness::Current);
        assert!(!outputs.contains(&unavailable), "{outputs:?}");
    }
}

#[test]
fn expected_bars_have_a_grace_deadline() {
    let mut state = state();
    let first = bar(1, 0, 10, ["10", "10.01", "10", "10.01"]);
    let outputs = feed(&mut state, 2, 10, &first);
    // A completed expected bar is the reference at once, within its grace window.
    assert_eq!(freshness(&outputs), Freshness::Current);
    assert_eq!(timer(&outputs), Some(Some(at(12))));
    assert_eq!(
        state.reference_stream(&acme()).map(|s| s.key),
        Some(quote_stream())
    );

    // Equal to the deadline, the bar is present: only the timer moves.
    let fired = tick(&mut state, 12);
    assert_eq!(without_timers(fired.clone()), []);
    assert_eq!(state.freshness(&bar_stream(), at(12)), Some(Freshness::Current));
    assert_eq!(timer(&fired), Some(Some(at(22))));

    // Just before the next deadline the preceding bar is still current; at it, the bar is missed.
    assert_eq!(without_timers(tick(&mut state, 21)), []);
    let missed = tick(&mut state, 22);
    assert_eq!(freshness(&missed), Freshness::Stale);
    assert!(missed.contains(&Out::Hold(Some(acme()), Cause::MissingBar)));
    let entry = state.stream(&bar_stream()).unwrap().entry;
    assert!(entry.defects.contains(Defects::MISSING_BAR));
    assert_eq!(entry.changed_at, Some(at(22)));

    // A late arrival is accepted, but the miss stays recorded and nothing is held twice.
    let late = bar(2, 10, 20, ["10", "10.01", "10", "10.01"]);
    let outputs = feed(&mut state, 2, 25, &late);
    let Some(Out::Admitted(admitted)) = outputs.first() else {
        panic!("{outputs:?}")
    };
    assert!(admitted.defects.contains(Defects::MISSING_BAR));
    assert!(!outputs.iter().any(|out| matches!(out, Out::Hold(..))));
    assert_eq!(
        state.stream(&bar_stream()).unwrap().entry.defects,
        Defects::MISSING_BAR
    );
}

fn bar_entry(state: &DataState) -> data_engine::Entry {
    *state.stream(&bar_stream()).unwrap().entry
}

const PRICES: [&str; 4] = ["10", "10.01", "10", "10.01"];

#[test]
fn a_stream_that_never_starts_misses_its_first_expected_bar() {
    let mut state = state();
    assert_eq!(timer(&tick(&mut state, 0)), Some(Some(at(12))));
    assert_eq!(without_timers(tick(&mut state, 11)), []);

    let missed = tick(&mut state, 12);
    assert!(missed.contains(&Out::Hold(Some(acme()), Cause::MissingBar)));
    assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
    assert_eq!(bar_entry(&state).freshness, Freshness::NoData);

    // A later bar does not hide the miss.
    feed(&mut state, 2, 20, &bar(1, 10, 20, PRICES));
    assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
}

#[test]
fn a_bar_that_skips_an_expected_one_records_the_miss() {
    // The first record, and one after a delivered bar, with no check in between.
    for earlier in [false, true] {
        let mut state = state();
        let mut sequence = 1;
        if earlier {
            feed(&mut state, 2, 10, &bar(sequence, 0, 10, PRICES));
            sequence += 1;
        }
        let (open, close) = if earlier { (20, 30) } else { (10, 20) };
        let outputs = feed(&mut state, 2, close, &bar(sequence, open, close, PRICES));
        assert!(outputs.contains(&Out::Hold(Some(acme()), Cause::MissingBar)));
        assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
    }
}

#[test]
fn a_bar_off_the_calendar_is_refused_and_keeps_the_expected_one() {
    let mut state = state();
    feed(&mut state, 2, 10, &bar(1, 0, 10, PRICES));
    let kept = bar_entry(&state);

    // Another interval, and the expected close with another open time.
    for (open, close) in [(10, 19), (11, 20)] {
        let outputs = feed(&mut state, 2, close, &bar(2, open, close, PRICES));
        assert!(matches!(
            outputs[..],
            [Out::Refused(rejection)] if rejection.reason == Refusal::UnexpectedBar
        ));
        assert_eq!(bar_entry(&state), kept);
    }
    // The preceding expected bar stays current until the next one's deadline.
    assert_eq!(without_timers(tick(&mut state, 21)), []);
    assert_eq!(state.freshness(&bar_stream(), at(21)), Some(Freshness::Current));
    let missed = tick(&mut state, 22);
    assert!(missed.contains(&Out::Hold(Some(acme()), Cause::MissingBar)));

    // A recovery takes only an expected bar too.
    let mut baseline = bar(1, 11, 20, PRICES);
    baseline.generation = 2;
    assert!(matches!(
        heal(&mut state, 2, 23, &baseline)[0],
        Out::Refused(rejection) if rejection.reason == Refusal::UnexpectedBar
    ));
}

/// A grace longer than a bar, so that a later bar can arrive before an earlier one is due.
fn long_grace() -> DataState {
    let mut settings = settings();
    settings.streams[2].bar_grace = 15;
    settings.references = serde_json::from_value(serde_json::json!([
        {"instrument": "ACME", "source": 2, "field": "bar_close", "bar_interval": 1}
    ]))
    .unwrap();
    DataState::try_new(&config_of(settings)).unwrap()
}

#[test]
fn an_overtaken_bar_is_missed_at_its_deadline_not_before() {
    let mut state = long_grace();
    // `[0, 10]` is due at 25; `[10, 20]` overtakes it at 20.
    let outputs = feed(&mut state, 2, 20, &bar(1, 10, 20, PRICES));
    assert!(!outputs.iter().any(|out| matches!(out, Out::Hold(..))));
    assert_eq!(timer(&outputs), Some(Some(at(25))));
    assert_eq!(bar_entry(&state).defects, Defects::NONE);
    assert_eq!(without_timers(tick(&mut state, 24)), []);
    assert_eq!(state.reference(&acme(), at(24)), Ok(price("10.01")));
    // Even before the timer is processed.
    assert_eq!(
        state.reference(&acme(), at(25)),
        Err(Unusable::Defective(Defects::MISSING_BAR))
    );

    let mut copy = long_grace();
    copy.copy_from(&state);
    let restored = restored(long_grace(), &state);
    assert_eq!(bar_entry(&restored), bar_entry(&state));
    let missed = tick(&mut copy, 25);
    assert!(missed.contains(&Out::Hold(Some(acme()), Cause::MissingBar)));
    assert_eq!(bar_entry(&copy).defects, Defects::MISSING_BAR);
    assert_eq!(bar_entry(&copy).overtaken, None);

    // The next record at the deadline records it as well.
    let outputs = feed(&mut state, 2, 30, &bar(2, 20, 30, PRICES));
    assert!(outputs.contains(&Out::Hold(Some(acme()), Cause::MissingBar)));
    assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
}

#[test]
fn a_recovery_forgets_an_overtaken_bar() {
    let mut settings = settings();
    // `[0, 10]` is due at 35.
    settings.streams[2].bar_grace = 25;
    let mut state = DataState::try_new(&config_of(settings)).unwrap();
    feed(&mut state, 2, 20, &bar(1, 10, 20, PRICES));
    let mut baseline = bar(1, 20, 30, PRICES);
    baseline.generation = 2;
    heal(&mut state, 2, 30, &baseline);
    assert_eq!(bar_entry(&state).overtaken, None);
    tick(&mut state, 35);
    assert_eq!(bar_entry(&state).defects, Defects::NONE);
}

#[test]
fn a_bar_that_arrives_at_its_deadline_before_the_timer_is_present() {
    let mut state = state();
    feed(&mut state, 2, 10, &bar(1, 0, 10, ["10", "10.01", "10", "10.01"]));
    tick(&mut state, 12);
    // Input first at the equal time of 22.
    let outputs = feed(&mut state, 2, 22, &bar(2, 10, 20, ["10", "10.01", "10", "10.01"]));
    assert_eq!(freshness(&outputs), Freshness::Current);
    assert_eq!(state.stream(&bar_stream()).unwrap().entry.defects, Defects::NONE);
    assert_eq!(without_timers(tick(&mut state, 22)), []);

    // The other order: the timer first records the miss, then the bar is late.
    let mut other = DataState::try_new(&config()).unwrap();
    feed(&mut other, 2, 10, &bar(1, 0, 10, ["10", "10.01", "10", "10.01"]));
    tick(&mut other, 12);
    tick(&mut other, 22);
    feed(&mut other, 2, 22, &bar(2, 10, 20, ["10", "10.01", "10", "10.01"]));
    assert_eq!(
        other.stream(&bar_stream()).unwrap().entry.defects,
        Defects::MISSING_BAR
    );
}

#[test]
fn a_bar_reference_survives_a_closed_session_and_ages_with_the_expected_close() {
    let mut settings = settings();
    settings.streams[2].bar_schedule = Some(2);
    settings.references = serde_json::from_value(serde_json::json!([
        {"instrument": "ACME", "source": 2, "field": "bar_close", "bar_interval": 1}
    ]))
    .unwrap();
    let mut state = DataState::try_new(&config_of(settings)).unwrap();
    let daily = bar(1, 0, 100_000, ["10", "10.01", "10", "10.01"]);
    feed(&mut state, 2, 100_001, &daily);

    // Through the night, and the closed session, the daily close stays current.
    for now in [100_002, 150_000, 250_000, 300_001] {
        assert_eq!(state.reference(&acme(), at(now)), Ok(price("10.01")), "{now}");
    }
    // The next expected close is 300000; with grace 2, its deadline is 300002.
    assert_eq!(
        tick(&mut state, 150_000)
            .iter()
            .filter(|o| matches!(o, Out::Hold(..)))
            .count(),
        0
    );
    let missed = tick(&mut state, 300_002);
    assert!(missed.contains(&Out::Hold(Some(acme()), Cause::MissingBar)));
    assert_eq!(
        state.reference(&acme(), at(300_002)),
        Err(Unusable::Defective(Defects::MISSING_BAR))
    );
}

#[test]
fn recovery_starts_a_new_generation_and_clears_what_a_good_record_cannot() {
    let mut state = state();
    feed(&mut state, 1, 10, &quote(101, 10, "10", "10.02"));
    let gap = feed(&mut state, 1, 20, &quote(104, 20, "10", "10.02"));
    assert!(gap.contains(&Out::Hold(Some(acme()), Cause::Gap)));
    feed(&mut state, 1, 30, &quote(105, 30, "10", "10.02"));
    assert!(
        state
            .stream(&quote_stream())
            .unwrap()
            .entry
            .defects
            .contains(Defects::GAP)
    );

    // The same generation, or an earlier one, is not a recovery.
    let mut same = quote(1, 40, "10", "10.02");
    same.generation = 7;
    let outputs = heal(&mut state, 1, 40, &same);
    assert!(matches!(
        outputs[0],
        Out::Refused(rejection) if rejection.reason == Refusal::StaleGeneration
    ));
    assert!(
        state
            .stream(&quote_stream())
            .unwrap()
            .entry
            .defects
            .contains(Defects::GAP)
    );

    // A baseline from the past does not become the reference.
    let mut old = quote(1, 5, "10", "10.02");
    old.generation = 8;
    let outputs = heal(&mut state, 1, 40, &old);
    assert!(matches!(
        outputs[0],
        Out::Refused(rejection) if rejection.reason == Refusal::TimeRegression
    ));

    let mut baseline = quote(1, 40, "10", "10.04");
    baseline.generation = 8;
    let outputs = heal(&mut state, 1, 40, &baseline);
    let Some(Out::Recovered(recovered)) = outputs.iter().find(|out| matches!(out, Out::Recovered(_))) else {
        panic!("{outputs:?}")
    };
    assert_eq!(
        (recovered.generation, recovered.sequence, recovered.cleared),
        (8, 1, Defects::GAP)
    );
    let entry = state.stream(&quote_stream()).unwrap().entry;
    assert_eq!(
        (entry.generation, entry.sequence, entry.defects),
        (8, 1, Defects::NONE)
    );
    assert_eq!(entry.missing, None);
    assert_eq!(state.reference(&acme(), at(41)), Ok(price("10.02")));

    // Records of the old generation are now out of order; the new one continues.
    let mut next = quote(2, 50, "10", "10.02");
    next.generation = 8;
    assert!(matches!(feed(&mut state, 1, 50, &next)[0], Out::Admitted(_)));
    assert!(matches!(
        feed(&mut state, 1, 60, &quote(106, 60, "10", "10.02"))[0],
        Out::Refused(rejection) if rejection.reason == Refusal::OutOfOrder
    ));
}

#[test]
fn recovery_clears_a_missed_bar_and_checks_the_baseline_like_any_record() {
    let mut state = state();
    feed(&mut state, 2, 10, &bar(1, 0, 10, ["10", "10.01", "10", "10.01"]));
    tick(&mut state, 22);
    assert!(
        state
            .stream(&bar_stream())
            .unwrap()
            .entry
            .defects
            .contains(Defects::MISSING_BAR)
    );
    let mut baseline = bar(1, 10, 20, ["10", "10.01", "10", "10.01"]);
    baseline.generation = 2;
    // Bound to another source, the baseline is refused with a halt, as any record would be.
    let refused = heal(&mut state, 1, 23, &baseline);
    assert!(matches!(
        refused[0],
        Out::Refused(rejection) if rejection.reason == Refusal::WrongSource
    ));
    let outputs = heal(&mut state, 2, 23, &baseline);
    assert!(outputs.iter().any(|out| matches!(
        out,
        Out::Recovered(recovered) if recovered.cleared == Defects::MISSING_BAR
    )));
    assert_eq!(state.stream(&bar_stream()).unwrap().entry.defects, Defects::NONE);
}

fn baseline(generation: u32, open: i64, close: i64) -> Observation {
    let mut baseline = bar(1, open, close, PRICES);
    baseline.generation = generation;
    baseline
}

fn cleared(outputs: &[Out]) -> Defects {
    outputs
        .iter()
        .find_map(|out| {
            if let Out::Recovered(recovered) = out {
                Some(recovered.cleared)
            } else {
                None
            }
        })
        .unwrap()
}

fn missing_bar_holds(outputs: &[Out]) -> usize {
    let hold = Out::Hold(Some(acme()), Cause::MissingBar);
    outputs.iter().filter(|out| **out == hold).count()
}

/// A bar stream with `[0, 10]` admitted and `[10, 20]`, due at 22, missed by a check.
fn with_an_open_miss() -> DataState {
    let mut state = state();
    feed(&mut state, 2, 10, &bar(1, 0, 10, PRICES));
    tick(&mut state, 22);
    state
}

#[test]
fn a_recovery_before_the_deadline_clears_the_miss_and_arms_it() {
    let mut state = state();
    // `[0, 10]` was missed at 12; the next close, 20, is due at 22.
    tick(&mut state, 12);
    let outputs = heal(&mut state, 2, 21, &baseline(2, 0, 10));
    assert_eq!(cleared(&outputs), Defects::MISSING_BAR);
    assert_eq!(missing_bar_holds(&outputs), 0);
    assert_eq!(bar_entry(&state).defects, Defects::NONE);
    assert_eq!(state.armed(), Some(at(22)));
    assert_eq!(missing_bar_holds(&tick(&mut state, 22)), 1);
}

#[test]
fn a_recovery_does_not_clear_an_open_miss_while_a_due_bar_is_missing() {
    // At the deadline of `[20, 30]` and past it.
    for now in [32, 35] {
        let mut state = with_an_open_miss();
        let outputs = heal(&mut state, 2, now, &baseline(2, 10, 20));
        assert_eq!(cleared(&outputs), Defects::NONE);
        assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
        // The timer due at 32 has not been served: it stays, and its check asks for the next.
        assert_eq!(timer(&outputs), None);
        // The miss is still the open one: no second hold, now or at a check.
        assert_eq!(missing_bar_holds(&outputs), 0);
        let fired = tick(&mut state, now);
        assert_eq!(missing_bar_holds(&fired), 0);
        assert_eq!(timer(&fired), Some(Some(at(42))));
    }
}

#[test]
fn a_recovery_records_a_miss_that_no_check_has_seen() {
    let mut state = state();
    feed(&mut state, 2, 10, &bar(1, 0, 10, PRICES));
    // `[20, 30]` is due at 32, and the baseline ends with `[10, 20]`.
    let outputs = heal(&mut state, 2, 32, &baseline(2, 10, 20));
    assert!(
        outputs.iter().any(|out| {
            matches!(out, Out::Admitted(admitted) if admitted.defects == Defects::MISSING_BAR)
        })
    );
    assert_eq!(missing_bar_holds(&outputs), 1);
    assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
    // The timer asked for at 12 is overdue and stays until its check.
    assert_eq!(timer(&outputs), None);
    let fired = tick(&mut state, 32);
    assert_eq!(missing_bar_holds(&fired), 0);
    assert_eq!(timer(&fired), Some(Some(at(42))));
}

#[test]
fn a_recovery_that_brings_the_due_bar_late_clears_the_miss() {
    let mut state = with_an_open_miss();
    let outputs = heal(&mut state, 2, 35, &baseline(2, 20, 30));
    assert_eq!(cleared(&outputs), Defects::MISSING_BAR);
    assert_eq!(missing_bar_holds(&outputs), 0);
    assert_eq!(bar_entry(&state).defects, Defects::NONE);
}

#[test]
fn a_recovery_the_calendar_cannot_judge_keeps_an_open_miss_and_records_none() {
    // The coverage ends at 400000. `[90, 100]`, the last expected bar, was due at 102.
    for (open, close) in [(80, 90), (90, 100)] {
        let mut state = state();
        tick(&mut state, 102);
        let outputs = heal(&mut state, 2, 400_000, &baseline(2, open, close));
        assert_eq!(cleared(&outputs), Defects::NONE);
        assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
        assert_eq!(missing_bar_holds(&outputs), 0);
    }

    // No check has seen a miss. The calendar could still judge just before 400000, so a recovery
    // there records one first; a later recovery has nothing it can judge.
    for (now, holds, defects) in [(400_000, 1, Defects::MISSING_BAR), (400_001, 0, Defects::NONE)] {
        let mut unrecorded = state();
        let outputs = heal(&mut unrecorded, 2, now, &baseline(2, 80, 90));
        assert_eq!(bar_entry(&unrecorded).defects, defects, "at {now}");
        assert_eq!(missing_bar_holds(&outputs), holds, "at {now}");
    }
}

#[test]
fn a_repair_of_the_due_bar_follows_the_record_of_its_miss() {
    let mut state = state();
    let first = heal(&mut state, 2, 23, &baseline(2, 0, 10));
    assert_eq!(missing_bar_holds(&first), 1);
    assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
    let repair = heal(&mut state, 2, 24, &baseline(3, 10, 20));
    assert_eq!(cleared(&repair), Defects::MISSING_BAR);
    assert_eq!(bar_entry(&state).defects, Defects::NONE);
}

#[test]
fn the_calendar_bindings_are_checked_at_startup() {
    type Change = fn(&mut data_engine::Settings);
    let cases: [(Change, SettingsError); 6] = [
        (
            |s| s.streams[0].venue = None,
            SettingsError::Freshness { stream: 0 },
        ),
        (
            |s| s.streams[0].max_age = Some(0),
            SettingsError::Freshness { stream: 0 },
        ),
        (
            |s| s.streams[0].bar_schedule = Some(1),
            SettingsError::Freshness { stream: 0 },
        ),
        (
            |s| s.streams[2].max_age = Some(5),
            SettingsError::Freshness { stream: 2 },
        ),
        (
            |s| s.streams[0].venue = Some(ids::VenueId::new("OTHER").unwrap()),
            SettingsError::Calendar { stream: 0 },
        ),
        (
            |s| s.streams[2].bar_schedule = Some(9),
            SettingsError::Calendar { stream: 2 },
        ),
    ];
    for (change, error) in cases {
        let mut settings = settings();
        change(&mut settings);
        assert_eq!(DataState::try_new(&config_of(settings)).unwrap_err(), error);
    }
}

#[test]
fn checking_recovering_and_copying_do_not_allocate() {
    let mut source = state();
    let mut sink = Sink(Vec::with_capacity(64));
    feed(&mut source, 1, 10, &quote(101, 10, "10", "10.02"));
    feed(&mut source, 2, 10, &bar(1, 0, 10, ["10", "10.01", "10", "10.01"]));
    let mut target = state();
    let mut baseline = quote(1, 40, "10", "10.04");
    baseline.generation = 8;
    let info = allocation_counter::measure(|| {
        target.copy_from(&source);
        for now in [12, 22, 1010, 150_000, 200_000, 450_000] {
            let Ok(()) = check(Write::new(&mut target), at(now), &mut sink);
        }
        let Ok(()) = recover(
            Write::new(&mut target),
            SourceTag::new(1),
            at(450_000),
            &baseline,
            &mut sink,
        );
        let _ = target.next_deadline(at(450_000));
        let _ = target.reference(&acme(), at(450_000));
    });
    assert_eq!(info.count_total, 0);
    assert!(!sink.0.is_empty());
}

/// A stream with no freshness rule is refused for that only after its defects and quote sides.
#[test]
fn a_missing_freshness_rule_is_the_last_refusal() {
    let side = level("100");
    let quote = |ask| Value::Quote(Quote::new(header(1, 1, 1), side, ask));
    let judge = |ask, defects| reference_price(&quote(ask), defects, None);

    assert_eq!(
        judge(side, Defects::CONFLICT),
        Err(Unusable::Defective(Defects::CONFLICT))
    );
    assert_eq!(judge(None, Defects::ONE_SIDED), Err(Unusable::OneSided));
    assert_eq!(judge(side, Defects::NONE), Err(Unusable::NotConfigured));
}

/// The bar stream has its first bar; `[10, 20]` is missing and falls due at 22, where the timer
/// is armed and not yet served.
fn a_miss_due_at_22() -> DataState {
    let mut state = state();
    feed(&mut state, 2, 10, &bar(1, 0, 10, PRICES));
    tick(&mut state, 12);
    assert_eq!(state.armed(), Some(at(22)));
    state
}

/// A record and a recovery of the quote stream at `now`.
fn inputs_of_another_stream(now: i64) -> [(&'static str, DataState, Vec<Out>); 2] {
    let mut fed = a_miss_due_at_22();
    let record = feed(&mut fed, 1, now, &quote(101, now, "10", "10.02"));
    let mut healed = a_miss_due_at_22();
    let mut baseline = quote(1, now, "10", "10.02");
    baseline.generation = 8;
    let recovery = heal(&mut healed, 1, now, &baseline);
    [("record", fed, record), ("recovery", healed, recovery)]
}

#[test]
fn another_streams_input_does_not_move_a_due_timer() {
    for now in [22, 25, 32, 40] {
        for (input, mut state, outputs) in inputs_of_another_stream(now) {
            assert_eq!(timer(&outputs), None, "{input} at {now}");
            assert_eq!(state.armed(), Some(at(22)), "{input} at {now}");
            assert_eq!(bar_entry(&state).defects, Defects::NONE);

            let fired = tick(&mut state, now);
            // At the deadline itself the newest due bar is the missing one.
            assert!(
                fired.contains(&Out::Hold(Some(acme()), Cause::MissingBar)),
                "{input} at {now}: {fired:?}"
            );
            assert_eq!(bar_entry(&state).defects, Defects::MISSING_BAR);
            assert!(timer(&fired).flatten().is_some_and(|next| next > at(now)));

            let healed = heal(&mut state, 2, now, &baseline(2, 10, 20));
            // At 32 and later `[20, 30]` is due as well, which this baseline does not bring.
            assert_eq!(
                cleared(&healed).contains(Defects::MISSING_BAR),
                now < 32,
                "{input} at {now}: {healed:?}"
            );
        }
    }
}

#[test]
fn a_recovery_before_the_late_timer_finds_the_miss_on_record() {
    for (input, mut state, _) in inputs_of_another_stream(25) {
        let healed = heal(&mut state, 2, 25, &baseline(2, 10, 20));
        assert!(
            healed.contains(&Out::Hold(Some(acme()), Cause::MissingBar)),
            "{input}: {healed:?}"
        );
        assert_eq!(cleared(&healed), Defects::MISSING_BAR, "{input}");
        assert_eq!(timer(&healed), None, "{input}");
        // The check the timer was asked for still runs, and asks for the next one.
        assert_eq!(timer(&tick(&mut state, 25)), Some(Some(at(32))), "{input}");
    }
}

#[test]
fn a_recovery_at_the_deadline_before_the_timer_brings_the_bar_in_time() {
    let mut state = a_miss_due_at_22();
    let healed = heal(&mut state, 2, 22, &baseline(2, 10, 20));
    assert!(
        !healed.iter().any(|out| matches!(out, Out::Hold(..))),
        "{healed:?}"
    );
    assert_eq!(bar_entry(&state).defects, Defects::NONE);
    assert_eq!(state.armed(), Some(at(22)));
}

#[test]
fn a_timer_armed_again_at_the_next_instant_is_not_moved_later() {
    let mut state = a_miss_due_at_22();
    // The check at 22 failed, and the caller armed its timer again after 25.
    data_engine::timer_rearmed(Write::new(&mut state), at(26));
    // A copy and a restored state remember that too.
    let mut copy = self::state();
    copy.copy_from(&state);
    let restored = restored(self::state(), &state);
    for mut state in [state, copy, restored] {
        let outputs = feed(&mut state, 1, 25, &quote(101, 25, "10", "10.02"));
        assert_eq!(timer(&outputs), None);
        assert_eq!(state.armed(), Some(at(26)));
        assert!(tick(&mut state, 26).contains(&Out::Hold(Some(acme()), Cause::MissingBar)));
        assert!(!state.rearmed());
    }
}

#[test]
fn a_recovery_after_a_timer_armed_again_later_finds_the_miss_on_record() {
    // The check due at 22 failed, and the caller armed its timer again at 26.
    for now in [25, 26] {
        let mut state = a_miss_due_at_22();
        data_engine::timer_rearmed(Write::new(&mut state), at(26));
        let healed = heal(&mut state, 2, now, &baseline(2, 10, 20));
        assert_eq!(missing_bar_holds(&healed), 1, "at {now}: {healed:?}");
        assert_eq!(cleared(&healed), Defects::MISSING_BAR, "at {now}");
        assert_eq!(missing_bar_holds(&tick(&mut state, 26)), 0, "at {now}");
    }
}

#[test]
fn an_ordinary_deadline_at_the_next_instant_is_replaced() {
    let mut state = state_with_quote();
    let outputs = feed(&mut state, 1, 1009, &quote(102, 1009, "10", "10.02"));
    assert_eq!(timer(&outputs), Some(Some(at(2009))));
}
