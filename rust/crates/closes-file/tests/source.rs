//! The source against made-up files and the data state.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod common;

use std::sync::Arc;

use closes_file::{ClosesFaultKind, StartError};
use common::*;
use data_engine::Value;
use node::{Input, MarketData};

fn bar_of(external: &node_runtime::External) -> (u64, i64, String, String) {
    let Input::Market(MarketData::Observation(observation)) = external.input() else {
        panic!("not an observation")
    };
    let Value::Bar(bar, _) = observation.value else {
        panic!("not a bar")
    };
    assert_eq!((bar.open, bar.high, bar.low), (bar.close, bar.close, bar.close));
    (
        observation.sequence,
        bar.header.event_time.unix_nanos(),
        bar.close.to_decimal().normalize().to_string(),
        bar.volume.to_decimal().normalize().to_string(),
    )
}

#[tokio::test]
async fn closes_are_read_to_exact_decimals_when_their_bar_has_closed() {
    let mut run = Run::new(
        "instrument,date,close,volume\n\
         ACME,2026-01-05,101.000000001,5000\n\
         ACME,2026-01-06,102.5,\n",
        at(0, CLOSE + 1),
    );
    let first = run.next().await;
    assert_eq!(
        bar_of(&first),
        (1, at(0, CLOSE), "101.000000001".into(), "5000".into())
    );
    // The second day has not closed.
    run.assert_quiet().await;
    run.clock.set(at(1, CLOSE));
    assert_eq!(
        bar_of(&run.next().await),
        (2, at(1, CLOSE), "102.5".into(), "0".into())
    );
}

#[tokio::test]
async fn nothing_before_the_latest_closed_bar_is_back_filled() {
    let mut run = Run::new(
        "instrument,date,close\nACME,2026-01-05,101\nACME,2026-01-06,102\n",
        at(1, CLOSE + 1),
    );
    assert_eq!(bar_of(&run.next().await).2, "102");
    run.assert_quiet().await;
}

#[tokio::test]
async fn a_repeated_day_is_sent_once_and_a_differing_one_not_at_all() {
    let mut run = Run::new(
        "instrument,date,close\n\
         ACME,2026-01-05,101\n\
         ACME,2026-01-05,101.0\n\
         ACME,2026-01-06,102\n\
         ACME,2026-01-06,103\n",
        at(1, CLOSE + 1),
    );
    let fault = run.fault().await;
    assert_eq!((fault.kind, fault.row), (ClosesFaultKind::Conflict, Some(5)));
    run.assert_quiet().await;
    run.write("instrument,date,close\nACME,2026-01-06,102\nACME,2026-01-06,102\n");
    assert_eq!(bar_of(&run.next().await).2, "102");
    run.assert_quiet().await;
    // A later file cannot change what the node has.
    run.write("instrument,date,close\nACME,2026-01-06,104\n");
    let fault = run.fault().await;
    assert_eq!((fault.kind, fault.row), (ClosesFaultKind::Conflict, Some(2)));
    run.assert_quiet().await;
}

#[tokio::test]
async fn a_bad_row_is_refused_with_its_number_and_the_others_are_used() {
    let mut run = Run::new(
        "instrument,date,close,volume\n\
         OTHER,2026-01-05,101,1\n\
         ACME,05/01/2026,101,1\n\
         ACME,2026-01-05,about 101,1\n\
         ACME,2026-01-05,101,-1\n\
         ACME,2026-01-05,101,1\n",
        at(0, CLOSE + 1),
    );
    for (row, kind) in [
        (2, ClosesFaultKind::UnknownSymbol),
        (3, ClosesFaultKind::BadDate),
        (4, ClosesFaultKind::BadClose),
        (5, ClosesFaultKind::BadVolume),
    ] {
        let fault = run.fault().await;
        assert_eq!((fault.row, fault.kind), (Some(row), kind));
    }
    assert_eq!(bar_of(&run.next().await).2, "101");
}

#[tokio::test]
async fn a_file_that_cannot_be_used_is_a_fault_and_sends_nothing() {
    let mut run = Run::new("instrument,date,close\n", at(0, CLOSE + 1));
    for (content, kind) in [
        // Cut short by a writer: the number is not the whole one.
        (
            "instrument,date,close\nACME,2026-01-05,10",
            ClosesFaultKind::Incomplete,
        ),
        (
            "instrument,date,price\nACME,2026-01-05,101\n",
            ClosesFaultKind::Malformed,
        ),
        (
            "instrument,date,close,close\nACME,2026-01-05,101,102\n",
            ClosesFaultKind::Malformed,
        ),
        (
            "instrument,date,close\nACME,2026-01-05\n",
            ClosesFaultKind::Malformed,
        ),
        (&many_rows(), ClosesFaultKind::TooManyRows),
        (&"x".repeat(10_000), ClosesFaultKind::TooLarge),
    ] {
        run.write(content);
        assert_eq!(run.fault().await.kind, kind, "{content:.60}");
        run.assert_quiet().await;
    }
    std::fs::remove_file(&run.path).unwrap();
    assert_eq!(run.fault().await.kind, ClosesFaultKind::Missing);
    std::fs::create_dir(&run.path).unwrap();
    assert_eq!(run.fault().await.kind, ClosesFaultKind::Unreadable);
    std::fs::remove_dir(&run.path).unwrap();
    assert_eq!(run.fault().await.kind, ClosesFaultKind::Missing);
    run.write("instrument,date,close\nACME,2026-01-05,101\n");
    assert_eq!(bar_of(&run.next().await).2, "101");
}

fn many_rows() -> String {
    let rows = "ACME,2026-01-05,101\n".repeat(MAX_ROWS as usize + 1);
    format!("instrument,date,close\n{rows}")
}

#[tokio::test]
async fn closes_that_could_price_or_share_a_source_are_refused() {
    let clock = Arc::new(Wound::new(at(0, 0)));
    let start = |settings: &closes_file::ClosesSettings, data: &str| {
        closes_file::ClosesSource::start(settings, &state(data), clock.clone()).map(drop)
    };
    let good = settings("unused");
    assert_eq!(start(&good, &data_settings()), Ok(()));
    let priced = data_settings().replace(r#""source": 2, "field""#, r#""source": 3, "field""#);
    assert_eq!(start(&good, &priced), Err(StartError::PricingReference(acme())));

    let mut other = good.clone();
    other.source_tag = 9;
    assert_eq!(start(&other, &data_settings()), Err(StartError::NoStream(acme())));
    let mut other = good.clone();
    other.instruments.insert("ACME.X".into(), acme());
    assert_eq!(
        start(&other, &data_settings()),
        Err(StartError::DuplicateInstrument(acme()))
    );
    let mut other = good.clone();
    other.instruments.clear();
    assert_eq!(start(&other, &data_settings()), Err(StartError::NoInstruments));
    let mut other = good.clone();
    other.poll_interval = 0;
    assert_eq!(start(&other, &data_settings()), Err(StartError::ZeroPollInterval));
    let mut other = good.clone();
    other.field = "volume".into();
    assert_eq!(start(&other, &data_settings()), Err(StartError::BadField));
}

#[tokio::test]
async fn a_reading_task_that_panics_after_a_close_is_one_fault() {
    let mut run = Run::new(
        "instrument,date,close\nACME,2026-01-05,101\nACME,2026-01-06,102\n",
        at(0, CLOSE + 1),
    );
    run.next().await;
    // The second day is still to come, so the clock is read again.
    run.clock.fail();
    let fault = run.fault().await;
    assert_eq!((fault.kind, fault.row), (ClosesFaultKind::TaskEnded, None));
    // The channel closes with the task: nothing more is reported.
    assert_eq!(run.faults.recv().await, None);
}
