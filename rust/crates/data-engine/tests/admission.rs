#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test by panicking"
)]
#![allow(clippy::indexing_slicing, reason = "an index out of range fails the test")]

mod common;

use cache::{State, Write};
use common::*;
use data_engine::{
    Admitted, Cause, DataState, Defects, Freshness, MissingRange, Observation, Refusal, Rejection,
    SettingsError, StreamKey, StreamKind, Unusable, Value, admit, select_revision,
};
use ids::InstrumentId;
use market_data::{Quote, SourceTag};

fn state() -> DataState {
    DataState::try_new(&config()).unwrap()
}

fn feed(state: &mut DataState, bound: u16, now: i64, observation: Observation) -> Vec<Out> {
    let mut sink = Sink(Vec::new());
    let Ok(()) = admit(
        Write::new(state),
        SourceTag::new(bound),
        at(now),
        &observation,
        &mut sink,
    );
    // The timer asks are tested with the quality lifecycle.
    sink.0.retain(|out| !matches!(out, Out::Timer(_)));
    sink.0
}

fn select(state: &mut DataState, bound: u16, instrument: &str, revision: u32) -> Vec<Out> {
    let mut sink = Sink(Vec::new());
    let id = InstrumentId::new(instrument).unwrap();
    let Ok(()) = select_revision(Write::new(state), SourceTag::new(bound), id, revision, &mut sink);
    sink.0
}

fn admitted(outputs: &[Out]) -> Admitted {
    match outputs.first() {
        Some(Out::Admitted(admitted)) => *admitted,
        other => panic!("not admitted: {other:?}"),
    }
}

/// The reason of a refusal and whether a hold was asked for.
fn refusal(outputs: &[Out]) -> (Refusal, bool) {
    match outputs {
        [Out::Refused(rejection)] => (rejection.reason, false),
        [Out::Refused(rejection), Out::Hold(_, Cause::Refused(reason))] => {
            assert_eq!(*reason, rejection.reason);
            (rejection.reason, true)
        }
        other => panic!("not refused: {other:?}"),
    }
}

fn quotes(state: &DataState) -> data_engine::Entry {
    *state
        .stream(&StreamKey {
            source: SourceTag::new(1),
            instrument: acme(),
            kind: StreamKind::Quote,
        })
        .unwrap()
        .entry
}

#[test]
fn identity_refusals_ask_for_a_halt_of_what_can_be_established() {
    let mut state = state();
    let good = quote(101, 10, "10", "10.02");

    let outputs = feed(&mut state, 9, 10, good);
    assert_eq!(refusal(&outputs), (Refusal::UnknownSource, true));
    assert!(matches!(outputs[1], Out::Hold(Some(id), _) if id == acme()));
    // Bound to source 2, claiming source 1.
    assert_eq!(
        refusal(&feed(&mut state, 2, 10, good)),
        (Refusal::WrongSource, true)
    );

    let mut unknown = good;
    let mut header = header(1, 10, 10);
    header.instrument = InstrumentId::new("OTHER").unwrap();
    unknown.value = Value::Quote(Quote::new(header, None, None));
    let outputs = feed(&mut state, 1, 10, unknown);
    assert_eq!(refusal(&outputs), (Refusal::UnknownInstrument, true));
    assert!(matches!(outputs[1], Out::Hold(None, _)), "the node");

    let mut stream = good;
    stream.value = Value::Quote(Quote::new(common::header(2, 10, 10), None, None));
    assert_eq!(
        refusal(&feed(&mut state, 2, 10, stream)),
        (Refusal::UnknownStream, true)
    );

    // Loaded, but not the selected one; and not loaded at all.
    for revision in [2, 3] {
        let other = Observation { revision, ..good };
        assert_eq!(
            refusal(&feed(&mut state, 1, 10, other)),
            (Refusal::UnknownRevision, true)
        );
    }
    assert_eq!(quotes(&state).latest, None);
    assert_eq!(quotes(&state).sequence, 100);
}

#[test]
fn shape_grid_and_bounds_are_refused_without_a_hold() {
    let quote_of = |bid, ask| quote(101, 10, bid, ask);
    let mut oversized = quote_of("10", "10");
    oversized.value = Value::Quote(Quote::new(
        header(1, 10, 10),
        Some((price("10"), quantity("1001"))),
        None,
    ));
    let mut odd = oversized;
    odd.value = Value::Quote(Quote::new(
        header(1, 10, 10),
        Some((price("10"), quantity("1.5"))),
        None,
    ));
    for (observation, reason) in [
        (quote_of("10.02", "10.01"), Refusal::InvalidShape),
        (quote_of("10.005", "10.01"), Refusal::InvalidShape),
        (quote_of("0.99", "10"), Refusal::DataBounds),
        (quote_of("10", "100.01"), Refusal::DataBounds),
        (oversized, Refusal::DataBounds),
        (odd, Refusal::InvalidShape),
    ] {
        assert_eq!(refusal(&feed(&mut state(), 1, 10, observation)), (reason, false));
    }
    // The bounds are inclusive, and a locked quote is not crossed.
    for (bid, ask) in [("1", "100"), ("10", "10")] {
        admitted(&feed(&mut state(), 1, 10, quote_of(bid, ask)));
    }
    for (open_time, prices) in [
        (10, ["10", "10", "10", "10"]),
        (5, ["12", "11", "10", "10"]),
        (5, ["10", "11", "10", "9"]),
        (5, ["10", "9", "11", "10"]),
    ] {
        let outputs = feed(&mut state(), 2, 10, bar(1, open_time, 10, prices));
        assert_eq!(refusal(&outputs), (Refusal::InvalidShape, false));
    }
    admitted(&feed(&mut state(), 2, 10, bar(1, 0, 10, ["10", "11", "9", "11"])));
}

#[test]
fn a_bar_step_replaces_both_tick_checks_but_keeps_sign_and_bounds() {
    let adjusted = bar(1, 0, 10, ["10.005", "10.015", "9.995", "10.005"]);
    assert_eq!(
        refusal(&feed(&mut state(), 2, 10, adjusted)),
        (Refusal::InvalidShape, false)
    );
    let mut settings = settings();
    settings.streams[2].bar_price_step = Some("0.005".to_owned().try_into().unwrap());
    settings.streams[2].bounds.min_price = "-10".into();
    let config = config_of(settings);
    let mut bars = DataState::try_new(&config).unwrap();
    for (prices, reason) in [
        (["10.001", "11", "9", "10"], Refusal::InvalidShape),
        (["10", "11.001", "9", "10"], Refusal::InvalidShape),
        (["10", "11", "9.001", "10"], Refusal::InvalidShape),
        (["10", "11", "9", "10.001"], Refusal::InvalidShape),
        (["10", "11", "-1", "10"], Refusal::InvalidShape),
        (["10", "100.005", "9", "10"], Refusal::DataBounds),
    ] {
        assert_eq!(
            refusal(&feed(&mut bars, 2, 10, bar(1, 0, 10, prices))),
            (reason, false)
        );
    }
    assert_eq!(admitted(&feed(&mut bars, 2, 10, adjusted)).observation, adjusted);
    let restore = |target: &mut DataState| {
        target.restore(
            bars.revisions(),
            bars.streams().map(|s| (s.key, *s.entry)),
            bars.armed(),
            bars.rearmed(),
        )
    };
    let mut restored = DataState::try_new(&config).unwrap();
    restore(&mut restored).unwrap();
    assert_eq!(
        restored.stream(&adjusted.stream()).unwrap().entry.latest,
        Some(adjusted)
    );
    assert!(restore(&mut state()).is_err());
}

#[test]
fn only_non_reference_bars_can_declare_an_exact_positive_step() {
    let mut document: serde_json::Value = serde_json::from_str(SETTINGS).unwrap();
    for invalid in ["", "bad", "-0.01", "0", "0.0000000001", "9223372036.854775808"] {
        document["streams"][2]["bar_price_step"] = invalid.into();
        assert!(
            serde_json::from_value::<data_engine::Settings>(document.clone()).is_err(),
            "{invalid}"
        );
    }
    document["streams"][2]["bar_price_step"] = "0.000000001".into();
    let mut settings: data_engine::Settings = serde_json::from_value(document).unwrap();
    DataState::try_new(&config_of(settings.clone())).unwrap();
    for stream in [0, 1] {
        let mut wrong_kind = settings.clone();
        wrong_kind.streams[stream].bar_price_step = settings.streams[2].bar_price_step;
        assert_eq!(
            DataState::try_new(&config_of(wrong_kind)).unwrap_err(),
            SettingsError::BarInterval { stream }
        );
    }
    settings.references[0].source = 2;
    settings.references[0].field = data_engine::FieldSetting::BarClose;
    settings.references[0].bar_interval = Some(1);
    assert_eq!(
        DataState::try_new(&config_of(settings)).unwrap_err(),
        SettingsError::UnknownReference { reference: 0 }
    );
}

#[test]
fn a_duplicate_changes_nothing_and_a_conflict_stays() {
    let mut state = state();
    let first = quote(101, 10, "10", "10.02");
    assert_eq!(admitted(&feed(&mut state, 1, 10, first)).defects, Defects::NONE);
    let before = quotes(&state);

    // The same record delivered again, received later.
    let mut again = first;
    again.value = Value::Quote(Quote::new(header(1, 10, 20), level("10"), level("10.02")));
    assert_eq!(
        refusal(&feed(&mut state, 1, 20, again)),
        (Refusal::DuplicateData, false)
    );
    assert_eq!(quotes(&state), before);

    let changed = quote(101, 10, "10", "10.03");
    assert_eq!(
        refusal(&feed(&mut state, 1, 30, changed)),
        (Refusal::DuplicateConflict, true)
    );
    let entry = quotes(&state);
    assert_eq!(entry.latest, Some(first));
    assert_eq!(entry.defects, Defects::CONFLICT);
    assert_eq!(entry.changed_at, Some(at(30)));
    // A good record does not clear it.
    let next = admitted(&feed(&mut state, 1, 40, quote(102, 40, "10", "10.02")));
    assert_eq!(next.defects, Defects::CONFLICT);
    assert_eq!(
        state.reference(&acme(), at(10)),
        Err(Unusable::Defective(Defects::CONFLICT))
    );
}

#[test]
fn a_gap_is_accepted_flagged_and_not_cleared_by_a_good_record() {
    let mut state = state();
    admitted(&feed(&mut state, 1, 10, quote(101, 10, "10", "10.02")));
    let outputs = feed(&mut state, 1, 20, quote(104, 20, "10", "10.02"));
    let gap = admitted(&outputs);
    assert_eq!(gap.defects, Defects::GAP);
    assert_eq!(
        gap.missing,
        Some(MissingRange {
            first: 102,
            last: 103
        })
    );
    assert_eq!(outputs[1], Out::Hold(Some(acme()), Cause::Gap));

    let outputs = feed(&mut state, 1, 30, quote(105, 30, "10", "10.02"));
    assert_eq!(outputs.len(), 1);
    assert_eq!(admitted(&outputs).defects, Defects::GAP);
    // A second gap widens the range.
    let wider = admitted(&feed(&mut state, 1, 40, quote(108, 40, "10", "10.02")));
    assert_eq!(
        wider.missing,
        Some(MissingRange {
            first: 102,
            last: 107
        })
    );
    assert_eq!(
        state.reference(&acme(), at(10)),
        Err(Unusable::Defective(Defects::GAP))
    );
}

#[test]
fn records_behind_the_cursor_or_of_another_generation_are_out_of_order() {
    for observation in [
        quote(100, 10, "10", "10.02"),
        quote(99, 10, "10", "10.02"),
        Observation {
            generation: 6,
            ..quote(101, 10, "10", "10.02")
        },
        Observation {
            generation: 8,
            ..quote(101, 10, "10", "10.02")
        },
    ] {
        let mut state = state();
        assert_eq!(
            refusal(&feed(&mut state, 1, 10, observation)),
            (Refusal::OutOfOrder, true)
        );
        assert_eq!(quotes(&state).sequence, 100);
        assert_eq!(quotes(&state).defects, Defects::OUT_OF_ORDER);
    }
}

#[test]
fn event_time_may_repeat_for_trades_but_never_go_back() {
    let mut state = state();
    admitted(&feed(&mut state, 1, 10, trade(1, 10, "10")));
    admitted(&feed(&mut state, 1, 10, trade(2, 10, "10.01")));
    assert_eq!(
        refusal(&feed(&mut state, 1, 10, trade(3, 9, "10"))),
        (Refusal::TimeRegression, true)
    );

    let prices = ["10", "10", "10", "10"];
    admitted(&feed(&mut state, 2, 10, bar(1, 0, 10, prices)));
    assert_eq!(
        refusal(&feed(&mut state, 2, 11, bar(2, 0, 10, prices))),
        (Refusal::BarRevisionUnsupported, false)
    );
}

#[test]
fn time_bounds_are_exact() {
    // The quote stream allows a skew of 5.
    let timed = |event, received| {
        let value = Value::Quote(Quote::new(
            header(1, event, received),
            level("10"),
            level("10.02"),
        ));
        record(value, 7, 101)
    };
    assert_eq!(
        refusal(&feed(&mut state(), 1, 10, timed(10, 11))),
        (Refusal::FutureData, true),
        "received after now"
    );
    assert_eq!(
        refusal(&feed(&mut state(), 1, 10, timed(16, 10))),
        (Refusal::FutureData, true)
    );
    let mut skewed = state();
    assert_eq!(
        admitted(&feed(&mut skewed, 1, 10, timed(15, 10))).defects,
        Defects::CLOCK_SKEW
    );
    assert_eq!(
        skewed.reference(&acme(), at(10)),
        Err(Unusable::Defective(Defects::CLOCK_SKEW))
    );
    // The flag belongs to the observation, so the next one replaces it.
    let next = admitted(&feed(&mut skewed, 1, 20, quote(102, 20, "10", "10.02")));
    assert_eq!(next.defects, Defects::NONE);
    // The trade stream allows none.
    let mut ahead = trade(1, 10, "10");
    ahead.value = Value::Trade(market_data::Trade::new(
        header(1, 11, 10),
        price("10"),
        quantity("1"),
        market_data::Aggressor::Unknown,
    ));
    assert_eq!(
        refusal(&feed(&mut state(), 1, 10, ahead)),
        (Refusal::FutureData, true)
    );
}

#[test]
fn the_reference_is_an_exact_midpoint_off_the_grid_and_only_when_eligible() {
    let mut state = state();
    assert_eq!(state.reference(&acme(), at(10)), Err(Unusable::NoObservation));
    admitted(&feed(&mut state, 1, 10, quote(101, 10, "10", "10.01")));
    assert_eq!(state.reference(&acme(), at(10)), Ok(price("10.005")));
    // Age reaches `max_age`; the session is closed; the calendar does not cover the time.
    for (now, freshness) in [
        (1010, Freshness::Stale),
        (150_000, Freshness::Closed),
        (500_000, Freshness::Unknown),
    ] {
        assert_eq!(
            state.reference(&acme(), at(now)),
            Err(Unusable::NotFresh(freshness))
        );
    }

    let one_sided = record(
        Value::Quote(Quote::new(header(1, 20, 20), level("10"), None)),
        7,
        102,
    );
    assert_eq!(
        admitted(&feed(&mut state, 1, 20, one_sided)).defects,
        Defects::ONE_SIDED
    );
    assert_eq!(state.reference(&acme(), at(10)), Err(Unusable::OneSided));

    admitted(&feed(&mut state, 1, 30, quote(103, 30, "10", "10.02")));
    assert_eq!(select(&mut state, 1, "ACME", 2), [Out::Revision(2)]);
    assert_eq!(state.reference(&acme(), at(10)), Err(Unusable::OldRevision));
    assert_eq!(
        state.reference(&InstrumentId::new("OTHER").unwrap(), at(10)),
        Err(Unusable::NotConfigured)
    );
}

#[test]
fn an_ingress_counter_stream_supplies_a_reference_like_a_native_one() {
    for (field, kind, observation, bound) in [
        ("trade_price", None, trade(1, 10, "10.01"), 1),
        (
            "bar_close",
            Some(1),
            bar(1, 0, 10, ["10", "10.01", "10", "10.01"]),
            2,
        ),
    ] {
        let mut settings = settings();
        settings.references = serde_json::from_value(serde_json::json!([{
            "instrument": "ACME", "source": bound, "field": field, "bar_interval": kind
        }]))
        .unwrap();
        let mut state = DataState::try_new(&config_of(settings)).unwrap();
        admitted(&feed(&mut state, bound, 10, observation));
        // An expected bar that has arrived is current.
        assert_eq!(state.reference(&acme(), at(12)), Ok(price("10.01")));
    }
}

#[test]
fn a_revision_selection_is_checked() {
    let mut state = state();
    for (bound, instrument, revision, reason) in [
        (9, "ACME", 2, Refusal::UnknownSource),
        (1, "OTHER", 2, Refusal::UnknownInstrument),
        (1, "ACME", 3, Refusal::UnknownRevision),
    ] {
        assert_eq!(
            refusal(&select(&mut state, bound, instrument, revision)),
            (reason, true)
        );
    }
    assert_eq!(state.revision(&acme()), Some(1));
    assert_eq!(select(&mut state, 2, "ACME", 2), [Out::Revision(2)]);
    // The new definition's grid applies.
    let off = Observation {
        revision: 2,
        ..quote(101, 10, "10.01", "10.05")
    };
    assert_eq!(
        refusal(&feed(&mut state, 1, 10, off)),
        (Refusal::InvalidShape, false)
    );
}

#[test]
fn startup_refuses_a_contradictory_configuration() {
    type Change = fn(&mut data_engine::Settings);
    let cases: [(Change, SettingsError); 9] = [
        (|s| s.streams.clear(), SettingsError::NoStreams),
        (|s| s.capacity.streams = 2, SettingsError::Capacity),
        (|s| s.capacity.instruments = 0, SettingsError::Capacity),
        (|s| s.capacity.revisions = 1, SettingsError::Capacity),
        (
            |s| s.streams[0].revision = 3,
            SettingsError::UnknownDefinition { stream: 0 },
        ),
        (
            |s| s.streams[1].bar_interval = Some(1),
            SettingsError::BarInterval { stream: 1 },
        ),
        (
            |s| s.streams[1].revision = 2,
            SettingsError::RevisionDisagrees { stream: 1 },
        ),
        (
            |s| s.streams[0].bounds.min_price = "101".into(),
            SettingsError::Bounds { stream: 0 },
        ),
        (
            |s| s.references[0].source = 2,
            SettingsError::UnknownReference { reference: 0 },
        ),
    ];
    for (change, error) in cases {
        let mut settings = settings();
        change(&mut settings);
        assert_eq!(DataState::try_new(&config_of(settings)).unwrap_err(), error);
    }
    let mut twice = settings();
    twice.capacity.streams = 4;
    twice.streams.push(twice.streams[0].clone());
    assert_eq!(
        DataState::try_new(&config_of(twice)).unwrap_err(),
        SettingsError::DuplicateStream { stream: 3 }
    );
    let mut references = settings();
    references.references.push(references.references[0].clone());
    assert_eq!(
        DataState::try_new(&config_of(references)).unwrap_err(),
        SettingsError::DuplicateReference { reference: 1 }
    );
    let unknown = common::SETTINGS.replacen("\"capacity\"", "\"extra\": 1, \"capacity\"", 1);
    assert!(serde_json::from_str::<data_engine::Settings>(&unknown).is_err());
}

#[test]
fn copying_and_admitting_do_not_allocate_with_every_stream_filled() {
    let mut source = state();
    let prices = ["10", "10", "10", "10"];
    admitted(&feed(&mut source, 1, 10, quote(105, 10, "10", "10.02")));
    admitted(&feed(&mut source, 1, 10, trade(1, 10, "10")));
    admitted(&feed(&mut source, 2, 10, bar(1, 0, 10, prices)));
    select(&mut source, 1, "ACME", 2);
    let mut target = state();
    let mut sink = Sink(Vec::with_capacity(8));
    let next = trade(2, 11, "10");
    let info = allocation_counter::measure(|| {
        target.copy_from(&source);
        let revision = Observation { revision: 2, ..next };
        let Ok(()) = admit(
            Write::new(&mut target),
            SourceTag::new(1),
            at(11),
            &revision,
            &mut sink,
        );
        target.copy_from(&source);
        let _ = target.reference(&acme(), at(10));
    });
    assert_eq!(info.count_total, 0);
    assert_eq!(target.revision(&acme()), source.revision(&acme()));
    for (copied, original) in target.streams().zip(source.streams()) {
        assert_eq!(copied.entry, original.entry);
        assert!(copied.entry.latest.is_some());
    }
}

#[test]
fn sizes_are_pinned() {
    assert_eq!(size_of::<Observation>(), 128);
    assert_eq!(size_of::<Admitted>(), 160);
    assert_eq!(size_of::<Rejection>(), 64);
    assert_eq!(size_of::<data_engine::Entry>(), 200);
}
