//! The source against made-up files and settings.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod support;

use movements_file::{MovementsFaultKind as Kind, MovementsSource, StartError};
use portfolio::MovementKind;
use support::*;

/// What a row of the file became: its id, kind, amount, time and evidence.
fn seen(external: &node_runtime::External) -> (String, MovementKind, String, i64, String) {
    let movement = movement_of(external);
    assert_eq!(movement.scope().venue().as_str(), "V1");
    assert_eq!(movement.scope().account().as_str(), "A1");
    (
        movement.id().to_string(),
        movement.kind(),
        format!(
            "{} {}",
            movement.amount().currency().code(),
            movement.amount().amount().normalize()
        ),
        movement.effective_at().unix_nanos(),
        movement.evidence().to_string(),
    )
}

fn rows(lines: &[&str]) -> String {
    format!("{HEADER}{}\n", lines.join("\n"))
}

#[tokio::test]
async fn rows_are_sent_in_the_files_order_each_once_and_later_rows_when_they_arrive() {
    let mut run = Run::new(&rows(&[
        "m-2,dividend,USD,12.50,2026-01-05T10:30:00Z,statement-1#4",
        "m-1,withdrawal,JPY,-500,2026-01-05T10:30:00.5Z,statement-1#5",
        "m-3,interest,USD,-0.01,2026-01-06T00:00:00Z,statement-1#6",
    ]));
    let jan_5 = 1_767_609_000_000_000_000;
    assert_eq!(
        seen(&run.next().await),
        (
            "m-2".into(),
            MovementKind::Dividend,
            "USD 12.5".into(),
            jan_5,
            "statement-1#4".into()
        )
    );
    assert_eq!(
        seen(&run.next().await),
        (
            "m-1".into(),
            MovementKind::Withdrawal,
            "JPY -500".into(),
            jan_5 + 500_000_000,
            "statement-1#5".into()
        )
    );
    assert_eq!(seen(&run.next().await).0, "m-3");
    run.assert_quiet().await;

    // The file grows: only the new row is sent. Another extra column is ignored.
    run.write(
        "id,kind,currency,amount,effective_at,evidence,note\n\
         m-2,dividend,USD,12.50,2026-01-05T10:30:00Z,statement-1#4,first\n\
         m-1,withdrawal,JPY,-500,2026-01-05T10:30:00.5Z,statement-1#5,\n\
         m-3,interest,USD,-0.01,2026-01-06T00:00:00Z,statement-1#6,\n\
         m-4,deposit,USD,100,2026-01-07T00:00:00Z,statement-2#1,\n",
    );
    assert_eq!(seen(&run.next().await).0, "m-4");
    run.assert_quiet().await;

    // A new start sends every row again: the book's duplicate rule answers it.
    let again = Run::with(&std::fs::read_to_string(&run.path).unwrap(), &every_cash_kind());
    let mut again = again;
    for id in ["m-2", "m-1", "m-3", "m-4"] {
        assert_eq!(seen(&again.next().await).0, id);
    }
}

#[tokio::test]
async fn a_bad_row_is_refused_with_its_line_and_the_others_are_used() {
    let mut run = Run::new(&rows(&[
        "m-1,gift,USD,5,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,5.001,2026-01-05T10:30:00Z,e-1",
        "m-3,deposit,USD,five,2026-01-05T10:30:00Z,e-1",
        "m-4,deposit,USD,0,2026-01-05T10:30:00Z,e-1",
        "m-5,deposit,USD,-5,2026-01-05T10:30:00Z,e-1",
        "m-6,charge,USD,5,2026-01-05T10:30:00Z,e-1",
        "m-7,interest,USD,0.00,2026-01-05T10:30:00Z,e-1",
        "m-8,deposit,EUR,5,2026-01-05T10:30:00Z,e-1",
        "m-9,deposit,JPY,5.5,2026-01-05T10:30:00Z,e-1",
        "m-0,deposit,USD,5,yesterday,e-1",
    ]));
    // Ten rows were given and the file's bound is eight.
    assert_eq!(run.fault().await.kind, Kind::TooManyRows);
    run.write(&rows(&[
        "m-1,gift,USD,5,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,5.001,2026-01-05T10:30:00Z,e-1",
        "m-3,deposit,USD,five,2026-01-05T10:30:00Z,e-1",
        "m-4,deposit,USD,0,2026-01-05T10:30:00Z,e-1",
        "m-5,deposit,USD,-5,2026-01-05T10:30:00Z,e-1",
        "m-7,interest,USD,0.00,2026-01-05T10:30:00Z,e-1",
        "m-8,deposit,EUR,5,2026-01-05T10:30:00Z,e-1",
        "m-0,deposit,USD,5,2026-01-05T10:30:00,e-1",
    ]));
    for (line, kind) in [
        (2, Kind::UnknownKind),
        (3, Kind::BadAmount),
        (4, Kind::BadAmount),
        (5, Kind::BadAmount),
        (6, Kind::BadAmount),
        (7, Kind::BadAmount),
        (8, Kind::BadCurrency),
        (9, Kind::BadTime),
    ] {
        let fault = run.fault().await;
        assert_eq!((fault.row, fault.kind), (Some(line), kind));
    }
    run.write(&rows(&[
        ",deposit,USD,5,2026-01-05T10:30:00Z,e-1",
        &format!("{},deposit,USD,5,2026-01-05T10:30:00Z,e-1", "x".repeat(65)),
        "m-1,deposit,USD,5,2026-01-05T10:30:00Z,",
        "m-2,deposit,USD,5,2026-01-05T10:30:00Z,with space",
        "m-3,charge,USD,-5.10,2026-01-05T10:30:00+02:00,e-1",
        "m-4,deposit,USD,5.10,2026-01-05T10:30:00Z,e-1",
    ]));
    for (line, kind) in [
        (2, Kind::BadId),
        (3, Kind::BadId),
        (4, Kind::BadEvidence),
        (5, Kind::BadEvidence),
        (6, Kind::BadTime),
    ] {
        let fault = run.fault().await;
        assert_eq!((fault.row, fault.kind), (Some(line), kind));
    }
    // Trailing zeros do not make an amount finer than the currency.
    assert_eq!(seen(&run.next().await).2, "USD 5.1");
    run.assert_quiet().await;
}

#[tokio::test]
async fn the_same_row_twice_is_one_movement_and_two_that_differ_are_both_left_out() {
    let mut run = Run::new(&rows(&[
        "m-1,deposit,USD,5,2026-01-05T10:30:00Z,e-1",
        "m-1,deposit,USD,5.00,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,6,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,7,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,6,2026-01-05T10:30:00Z,e-1",
        "m-3,deposit,USD,8,2026-01-05T10:30:00Z,e-1",
        "m-3,deposit,USD,8,2026-01-05T10:30:00Z,e-2",
    ]));
    for line in [4, 5, 6, 7, 8] {
        let fault = run.fault().await;
        assert_eq!(
            (fault.row, fault.kind),
            (Some(line), Kind::Conflict),
            "line {line}"
        );
    }
    assert_eq!(seen(&run.next().await).0, "m-1");
    run.assert_quiet().await;

    // A later file cannot change what was sent.
    run.write(&rows(&["m-1,deposit,USD,9,2026-01-05T10:30:00Z,e-1"]));
    let fault = run.fault().await;
    assert_eq!((fault.row, fault.kind), (Some(2), Kind::Conflict));
    run.assert_quiet().await;
}

#[tokio::test]
async fn a_file_that_cannot_be_used_is_a_fault_and_sends_nothing_until_it_is_mended() {
    let mut run = Run::new(HEADER);
    let row = "m-1,deposit,USD,5,2026-01-05T10:30:00Z,e-1";
    for (content, kind) in [
        // Cut short by a writer: the number is not the whole one.
        (format!("{HEADER}{row}").replace(",5,", ",50"), Kind::Incomplete),
        (
            format!("id,kind,currency,value,effective_at,evidence\n{row}\n"),
            Kind::Malformed,
        ),
        (
            format!("id,id,kind,currency,amount,effective_at,evidence\nm,{row}\n"),
            Kind::Malformed,
        ),
        (format!("{HEADER}m-1,deposit\n"), Kind::Malformed),
        (
            format!("{HEADER}{}", format!("{row}\n").repeat(9)),
            Kind::TooManyRows,
        ),
        ("x".repeat(10_000), Kind::TooLarge),
    ] {
        run.write(&content);
        assert_eq!(run.fault().await.kind, kind, "{content:.60}");
        run.assert_quiet().await;
    }
    std::fs::remove_file(&run.path).unwrap();
    assert_eq!(run.fault().await.kind, Kind::Missing);
    std::fs::create_dir(&run.path).unwrap();
    assert_eq!(run.fault().await.kind, Kind::Unreadable);
    std::fs::remove_dir(&run.path).unwrap();
    assert_eq!(run.fault().await.kind, Kind::Missing);
    run.write(&rows(&[row]));
    assert_eq!(seen(&run.next().await).0, "m-1");
}

#[tokio::test]
async fn a_book_that_does_not_bind_the_source_for_cash_movements_is_refused() {
    let start = |settings: &movements_file::MovementsSettings, portfolio: &portfolio_engine::Settings| {
        MovementsSource::start(settings, portfolio).map(drop)
    };
    let good = settings("unused");
    assert_eq!(start(&good, &every_cash_kind()), Ok(()));
    assert_eq!(start(&good, &portfolio(&["dividend"])), Ok(()));
    for kinds in [&["fee", "confirmation"][..], &["foreign_evidence"]] {
        assert_eq!(start(&good, &portfolio(kinds)), Err(StartError::NotBound));
    }
    let mut other = good.clone();
    other.source_tag = 9;
    assert_eq!(start(&other, &every_cash_kind()), Err(StartError::NotBound));
    let mut other = good.clone();
    other.account = ids::AccountId::new("A2").unwrap();
    assert_eq!(start(&other, &every_cash_kind()), Err(StartError::NoBook));
    let mut other = good.clone();
    other.poll_interval = 0;
    assert_eq!(
        start(&other, &every_cash_kind()),
        Err(StartError::ZeroPollInterval)
    );
    let mut other = good.clone();
    other.max_rows = 0;
    assert_eq!(start(&other, &every_cash_kind()), Err(StartError::ZeroRows));
}

#[test]
fn a_source_cannot_start_outside_a_runtime() {
    assert_eq!(
        MovementsSource::start(&settings("unused"), &every_cash_kind()).map(drop),
        Err(StartError::NoRuntime)
    );
}

#[test]
fn a_reading_task_that_ends_is_one_fault() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let entered = runtime.enter();
    let (_source, mut faults) = MovementsSource::start(&settings("unused"), &every_cash_kind()).unwrap();
    drop(entered);
    // The runtime goes before the source does, and with it the task.
    drop(runtime);
    let fault = faults.try_recv().unwrap();
    assert_eq!((fault.kind, fault.row), (Kind::TaskEnded, None));
    assert!(faults.try_recv().is_err());
}
