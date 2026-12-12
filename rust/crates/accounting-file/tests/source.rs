//! The source against made-up files and settings.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod support;

use std::sync::Arc;

use accounting_file::{MovementsFaultKind as Kind, MovementsSource, StartError};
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
            movement.amount().amount()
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

/// Write `lines`, and check each is refused with its line (the first row is line 2), then that
/// nothing is sent.
async fn refused(run: &mut Run, lines: &[&str], kinds: &[Kind]) {
    run.write(&rows(lines));
    for (index, kind) in kinds.iter().enumerate() {
        let fault = run.fault().await;
        assert_eq!(
            (fault.row, fault.kind),
            (Some(index as u64 + 2), *kind),
            "{}",
            lines[index]
        );
    }
    run.assert_quiet().await;
}

#[tokio::test]
async fn a_bad_row_is_refused_with_its_line_and_the_others_are_used() {
    let mut run = Run::new(HEADER);
    let at = "2026-01-05T10:30:00Z";
    let (yesterday, no_z, offset) = ("yesterday", "2026-01-05T10:30:00", "2026-01-05T10:30:00+02:00");
    refused(
        &mut run,
        &[
            &format!("m-1,gift,USD,5,{at},e-1"),
            &format!("m-2,deposit,USD,five,{at},e-1"),
            &format!("m-3,deposit,USD,0,{at},e-1"),
            &format!("m-4,interest,USD,0.00,{at},e-1"),
            &format!("m-5,deposit,EUR,5,{at},e-1"),
            &format!("m-6,deposit,USD,5,{yesterday},e-1"),
            &format!("m-7,deposit,USD,5,{no_z},e-1"),
            &format!("m-8,deposit,USD,5,{offset},e-1"),
        ],
        &[
            Kind::UnknownKind,
            Kind::BadAmount,
            Kind::BadAmount,
            Kind::BadAmount,
            Kind::BadCurrency,
            Kind::BadTime,
            Kind::BadTime,
            Kind::BadTime,
        ],
    )
    .await;
    // The sign each kind allows, and no more than 28 places, which is not exact.
    refused(
        &mut run,
        &[
            &format!("m-1,deposit,USD,-5,{at},e-1"),
            &format!("m-2,dividend,USD,-5,{at},e-1"),
            &format!("m-3,withdrawal,USD,5,{at},e-1"),
            &format!("m-4,charge,USD,5,{at},e-1"),
            &format!("m-5,deposit,USD,0.00000000000000000000000000001,{at},e-1"),
        ],
        &[Kind::BadAmount; 5],
    )
    .await;
    refused(
        &mut run,
        &[
            &format!(",deposit,USD,5,{at},e-1"),
            &format!("{},deposit,USD,5,{at},e-1", "x".repeat(65)),
            &format!("m-1,deposit,USD,5,{at},"),
            &format!("m-2,deposit,USD,5,{at},with space"),
            &format!("m-3,deposit,USD,5,{at},{}", "e".repeat(65)),
        ],
        &[
            Kind::BadId,
            Kind::BadId,
            Kind::BadEvidence,
            Kind::BadEvidence,
            Kind::BadEvidence,
        ],
    )
    .await;
    // A bad row does not hold the good ones back.
    run.write(&rows(&[
        &format!("m-1,gift,USD,5,{at},e-1"),
        &format!("m-4,deposit,USD,5.10,{at},e-1"),
    ]));
    assert_eq!(run.fault().await.row, Some(2));
    assert_eq!(seen(&run.next().await).2, "USD 5.1");
    run.assert_quiet().await;
}

#[tokio::test]
async fn an_amount_finer_than_its_currency_is_sent_exactly_and_written_normalized() {
    let mut run = Run::new(&rows(&[
        "m-1,interest,USD,0.0042,2026-01-05T10:30:00Z,e-1",
        "m-2,charge,USD,-0.00500,2026-01-05T10:30:00Z,e-1",
        "m-3,deposit,JPY,5.5,2026-01-05T10:30:00Z,e-1",
        "m-4,deposit,USD,5.0000000000000000000000000000,2026-01-05T10:30:00Z,e-1",
        "m-5,deposit,USD,0005.10,2026-01-05T10:30:00Z,e-1",
    ]));
    for amount in ["0.0042", "-0.005", "5.5", "5", "5.1"] {
        let movement = movement_of(&run.next().await);
        let sent = movement.amount().amount();
        assert_eq!(sent.to_string(), amount);
        // The scale is the normalized one, the scale the journal writes it with.
        assert_eq!(sent.scale(), sent.normalize().scale());
    }
    run.assert_quiet().await;
}

#[tokio::test]
async fn a_row_dated_after_the_nodes_time_is_held_back_until_it_is_effective() {
    let mut run = Run::new(&rows(&[
        "m-1,deposit,USD,1,2026-06-01T00:00:10Z,e-1",
        "m-2,deposit,USD,2,2026-06-01T00:00:00Z,e-1",
        "m-3,deposit,USD,3,2026-06-01T00:00:20Z,e-1",
    ]));
    // Now is 2026-06-01T00:00:00Z: only the row at that time is sent, and no fault is raised.
    assert_eq!(seen(&run.next().await).0, "m-2");
    run.assert_quiet().await;
    run.clock.set(NOW + 10_000_000_000);
    assert_eq!(seen(&run.next().await).0, "m-1");
    run.assert_quiet().await;
    run.clock.set(NOW + 20_000_000_000);
    assert_eq!(seen(&run.next().await).0, "m-3");
    run.assert_quiet().await;
}

#[tokio::test]
async fn a_row_that_leaves_the_file_and_returns_is_sent_again_and_old_ids_are_forgotten() {
    let one = "m-1,deposit,USD,1,2026-01-05T10:30:00Z,e-1";
    let two = "m-2,deposit,USD,2,2026-01-05T10:30:00Z,e-1";
    let mut run = Run::new(&rows(&[one]));
    assert_eq!(seen(&run.next().await).0, "m-1");
    // Replacement files of new ids, as many as the memory could grow by.
    for round in 0..20 {
        run.write(&rows(&[&format!(
            "n-{round},deposit,USD,1,2026-01-05T10:30:00Z,e-1"
        )]));
        assert_eq!(seen(&run.next().await).0, format!("n-{round}"));
    }
    run.write(&rows(&[one, two]));
    assert_eq!(seen(&run.next().await).0, "m-1");
    assert_eq!(seen(&run.next().await).0, "m-2");
    run.assert_quiet().await;
}

#[tokio::test]
async fn rows_wait_for_the_node_when_the_queue_is_full_and_none_is_lost() {
    let lines: Vec<String> = (0..40)
        .map(|index| format!("m-{index:02},deposit,USD,1,2026-01-05T10:30:00Z,e-1"))
        .collect();
    let content = rows(&lines.iter().map(String::as_str).collect::<Vec<_>>());
    let mut run = Run::configured(&content, &every_cash_kind(), |settings| settings.max_rows = 40);
    // Nothing is taken for a while: the reader is waiting with a full queue.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for index in 0..40 {
        assert_eq!(seen(&run.next().await).0, format!("m-{index:02}"));
    }
    run.assert_quiet().await;

    // The same with faults that nobody takes.
    let bad: Vec<String> = (0..40)
        .map(|index| format!("b-{index:02},gift,USD,1,2026-01-05T10:30:00Z,e-1"))
        .collect();
    run.write(&rows(&bad.iter().map(String::as_str).collect::<Vec<_>>()));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for index in 0..40 {
        assert_eq!(run.fault().await.row, Some(index + 2));
    }
    run.write(&rows(&["z-1,deposit,USD,1,2026-01-05T10:30:00Z,e-1"]));
    assert_eq!(seen(&run.next().await).0, "z-1");
}

#[tokio::test]
async fn a_dropped_fault_receiver_does_not_stop_the_rows() {
    let mut run = Run::new(&rows(&["m-1,gift,USD,1,2026-01-05T10:30:00Z,e-1"]));
    run.faults = tokio::sync::mpsc::channel(1).1;
    run.write(&rows(&[
        "m-1,gift,USD,1,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,1,2026-01-05T10:30:00Z,e-1",
    ]));
    assert_eq!(seen(&run.next().await).0, "m-2");
    run.write(&rows(&["m-3,deposit,USD,1,2026-01-05T10:30:00Z,e-1"]));
    assert_eq!(seen(&run.next().await).0, "m-3");
}

#[tokio::test]
async fn the_usual_ways_a_csv_file_is_written_are_read() {
    let row = |id: &str| format!("{id},deposit,USD,5,2026-01-05T10:30:00Z,e-1");
    let content = format!(
        "{}id,kind,currency,amount,effective_at,evidence\r\n\
         \"m-1\",deposit,\"USD\",\"5\",2026-01-05T10:30:00Z,\"e-1\"\r\n\
         \r\n\
         {}\r\n\
         \n\
         {}\n",
        "\u{feff}",
        row("m-2"),
        row("m-3")
    );
    let mut run = Run::new(&content);
    for id in ["m-1", "m-2", "m-3"] {
        assert_eq!(seen(&run.next().await).0, id);
    }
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
async fn two_rows_of_one_id_are_both_left_out_whichever_of_them_is_refused() {
    let mut run = Run::new(&rows(&[
        "m-1,deposit,USD,5,2026-01-05T10:30:00Z,e-1",
        "m-1,deposit,USD,five,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,five,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,5,2026-01-05T10:30:00Z,e-1",
        "m-2,deposit,USD,five,2026-01-05T10:30:00Z,e-1",
        "m-3,deposit,USD,6,2026-01-05T10:30:00Z,e-1",
    ]));
    // The valid row first is reported where the refused row is, after it.
    for (line, kind) in [
        (3, Kind::BadAmount),
        (2, Kind::Conflict),
        (4, Kind::BadAmount),
        (5, Kind::Conflict),
        (6, Kind::BadAmount),
    ] {
        let fault = run.fault().await;
        assert_eq!((fault.row, fault.kind), (Some(line), kind));
    }
    assert_eq!(seen(&run.next().await).0, "m-3");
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
    let start = |settings: &accounting_file::MovementsSettings, portfolio: &portfolio_engine::Settings| {
        MovementsSource::start(settings, portfolio, Arc::new(TestClock::default())).map(drop)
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
        MovementsSource::start(
            &settings("unused"),
            &every_cash_kind(),
            Arc::new(TestClock::default())
        )
        .map(drop),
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
    let (_source, mut faults) = MovementsSource::start(
        &settings("unused"),
        &every_cash_kind(),
        Arc::new(TestClock::default()),
    )
    .unwrap();
    drop(entered);
    // The runtime goes before the source does, and with it the task.
    drop(runtime);
    let fault = faults.try_recv().unwrap();
    assert_eq!((fault.kind, fault.row), (Kind::TaskEnded, None));
    assert!(faults.try_recv().is_err());
}

#[test]
fn read_movements_gives_every_row_in_the_files_order_or_none() {
    let good = "id,kind,currency,amount,effective_at,evidence\n\
                m-2,dividend,USD,4.5,2026-01-05T10:30:00Z,e#1\n\
                m-1,deposit,USD,100,2026-01-01T00:00:00Z,e#2\n";
    let file = Written::new(good);
    let read = accounting_file::read_movements(&settings(file.path()), &every_cash_kind()).unwrap();
    let ids: Vec<_> = read
        .iter()
        .map(|movement| movement.id().as_str().to_owned())
        .collect();
    assert_eq!(ids, ["m-2", "m-1"]);

    // One refused row refuses the file: a run does not take it in part.
    let bad = format!("{good}m-3,gift,USD,1,2026-01-06T00:00:00Z,e#3\n");
    let file = Written::new(&bad);
    let refused = accounting_file::read_movements(&settings(file.path()), &every_cash_kind()).unwrap_err();
    assert_eq!(
        refused,
        accounting_file::ReadError::Refused {
            kind: Kind::UnknownKind,
            row: Some(4)
        }
    );
}

const COUNTER_HEADER: &str =
    "id,kind,currency,amount,effective_at,evidence,counter_currency,counter_amount\n";

#[test]
fn a_conversion_row_has_both_amounts_and_no_other_kind_has_counter_columns() {
    let at = "2026-01-05T10:30:00Z";
    let good = format!(
        "{COUNTER_HEADER}c-1,conversion,USD,-10.50,{at},e#1,JPY,1600.0\nm-1,deposit,USD,5,{at},e#2,,\n"
    );
    let file = Written::new(&good);
    let read = accounting_file::read_movements(&settings(file.path()), &every_cash_kind()).unwrap();
    let [
        accounting_file::MovementRow::Conversion(conversion),
        accounting_file::MovementRow::Movement(_),
    ] = read.as_slice()
    else {
        panic!("{read:?}")
    };
    assert_eq!(conversion.id().to_string(), "c-1");
    assert_eq!(conversion.sold().currency().code(), "USD");
    assert_eq!(conversion.sold().amount().to_string(), "-10.5");
    assert_eq!(conversion.bought().currency().code(), "JPY");
    assert_eq!(conversion.bought().amount().to_string(), "1600");

    for (row, kind) in [
        (format!("conversion,USD,-10,{at},e#1,,"), Kind::BadCounter),
        (format!("conversion,USD,-10,{at},e#1,JPY,"), Kind::BadCounter),
        (format!("conversion,USD,-10,{at},e#1,,1600"), Kind::BadCounter),
        (format!("deposit,USD,10,{at},e#1,JPY,"), Kind::BadCounter),
        (format!("deposit,USD,10,{at},e#1,,5"), Kind::BadCounter),
        (format!("conversion,USD,-10,{at},e#1,EUR,9"), Kind::BadCurrency),
        (format!("conversion,USD,-10,{at},e#1,USD,9"), Kind::BadCurrency),
        (format!("conversion,USD,10,{at},e#1,JPY,1600"), Kind::BadAmount),
        (format!("conversion,USD,-10,{at},e#1,JPY,-1600"), Kind::BadAmount),
        (format!("conversion,USD,-10,{at},e#1,JPY,0"), Kind::BadAmount),
        (format!("conversion,USD,-10,{at},e#1,JPY,many"), Kind::BadAmount),
    ] {
        let file = Written::new(&format!("{COUNTER_HEADER}c-1,{row}\n"));
        let refused =
            accounting_file::read_movements(&settings(file.path()), &every_cash_kind()).unwrap_err();
        assert_eq!(
            refused,
            accounting_file::ReadError::Refused { kind, row: Some(2) },
            "{row}"
        );
    }

    // A file without the columns holds no conversion, and a repeated column is not the format.
    let file = Written::new(&rows(&[&format!("c-1,conversion,USD,-10,{at},e#1")]));
    let refused = accounting_file::read_movements(&settings(file.path()), &every_cash_kind()).unwrap_err();
    assert_eq!(
        refused,
        accounting_file::ReadError::Refused {
            kind: Kind::BadCounter,
            row: Some(2)
        }
    );
    let file = Written::new("id,kind,currency,amount,effective_at,evidence,counter_amount,counter_amount\n");
    let refused = accounting_file::read_movements(&settings(file.path()), &every_cash_kind()).unwrap_err();
    assert_eq!(
        refused,
        accounting_file::ReadError::Refused {
            kind: Kind::Malformed,
            row: None
        }
    );
}

#[test]
fn a_movement_and_a_conversion_of_one_id_are_a_conflict() {
    let at = "2026-01-05T10:30:00Z";
    let file = Written::new(&format!(
        "{COUNTER_HEADER}c-1,withdrawal,USD,-10,{at},e#1,,\nc-1,conversion,USD,-10,{at},e#1,JPY,1600\n"
    ));
    let refused = accounting_file::read_movements(&settings(file.path()), &every_cash_kind()).unwrap_err();
    assert_eq!(
        refused,
        accounting_file::ReadError::Refused {
            kind: Kind::Conflict,
            row: Some(2)
        }
    );
}

#[tokio::test]
async fn a_conversion_dated_ahead_is_held_back() {
    let ahead = "2027-01-01T00:00:00Z";
    let mut run = Run::new(&format!(
        "{COUNTER_HEADER}c-1,conversion,USD,-10,{ahead},e#1,JPY,1600\n"
    ));
    run.assert_quiet().await;
    run.clock.set(1_798_761_600_000_000_000);
    let external = run.next().await;
    assert!(matches!(
        external.input(),
        node::Input::Accounting(node::AccountingInput::Conversion(_))
    ));
}
