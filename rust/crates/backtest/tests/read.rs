#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::indexing_slicing, reason = "an index out of range fails the test")]

use std::fs;
use std::path::Path;

use backtest::{Event, RefusalReason, read_recording};
use clock::Timestamp;
use tempfile::TempDir;

fn fixture() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/small"))
}

/// A copy of the fixture with one file replaced.
fn with(file: &str, text: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    for entry in fs::read_dir(fixture()).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
    }
    fs::write(dir.path().join(file), text).unwrap();
    dir
}

const QUOTE_HEAD: &str = "source,instrument,event_time,sequence,bid_price,bid_size,ask_price,ask_size\n";

fn refused_quote(rows: &str) -> (Option<u64>, RefusalReason) {
    let dir = with("quotes.csv", &format!("{QUOTE_HEAD}{rows}"));
    let refusal = read_recording(dir.path()).unwrap_err();
    (refusal.row, refusal.reason)
}

#[test]
fn reads_the_fixture_in_event_time_order() {
    let recording = read_recording(fixture()).unwrap();
    assert_eq!(recording.header.sources.len(), 2);
    assert_eq!(recording.events.len(), 4 + 3 + 2);
    let times: Vec<i64> = recording
        .events
        .iter()
        .map(|r| r.event.event_time().unix_nanos())
        .collect();
    assert!(times.is_sorted());
    // Equal times keep file order: both quotes before the trade at 2000.
    let at_2000: Vec<&Event> = recording
        .events
        .iter()
        .filter(|r| r.event.event_time() == Timestamp::from_unix_nanos(2000))
        .map(|r| &r.event)
        .collect();
    assert!(matches!(
        at_2000[..],
        [Event::Quote(_), Event::Quote(_), Event::Trade(_)]
    ));
}

#[test]
fn keeps_sequences_only_for_native_sources() {
    let recording = read_recording(fixture()).unwrap();
    for recorded in &recording.events {
        let native = recorded.event.source().get() == 1;
        assert_eq!(recorded.sequence.is_some(), native);
    }
}

#[test]
fn an_empty_quote_side_is_none() {
    let recording = read_recording(fixture()).unwrap();
    let one_sided = recording.events.iter().find_map(|r| match r.event {
        Event::Quote(q) if q.ask.is_none() => Some(q),
        Event::Quote(_) | Event::Trade(_) | Event::Bar(_) => None,
    });
    assert!(one_sided.unwrap().bid.is_some());
}

#[test]
fn a_missing_file_kind_means_no_events() {
    let dir = with("quotes.csv", QUOTE_HEAD);
    fs::remove_file(dir.path().join("trades.csv")).unwrap();
    fs::remove_file(dir.path().join("bars.csv")).unwrap();
    assert!(read_recording(dir.path()).unwrap().events.is_empty());
}

#[test]
fn refuses_with_the_row() {
    let good = "1,AAA,1000,1,99.50,10,100.00,5\n";
    let cases: [(&str, &str); 9] = [
        (
            "1,AAA,1000,2,1.00000000000000000000000000001,10,100.00,5\n",
            "bid_price",
        ),
        ("1,AAA,1000,2,abc,10,100.00,5\n", "bid_price"),
        ("1,AAA,1000,2,99.5,10,100.00\n", "wrong number"),
        ("9,AAA,1000,2,99.5,10,100.00,5\n", "source 9"),
        ("1,ZZZ,1000,2,99.5,10,100.00,5\n", "instrument ZZZ"),
        ("1,AAA,1000,,99.5,10,100.00,5\n", "sequence is missing"),
        ("1,AAA,1000,2,99.5,,100.00,5\n", "both its price and its size"),
        ("1,AAA,999,2,99.5,10,100.00,5\n", "before 1000"),
        ("1,AAA,1000,1,99.5,10,100.00,5\n", "does not follow 1"),
    ];
    for (bad, text) in cases {
        let (at, reason) = refused_quote(&format!("{good}{bad}"));
        assert_eq!(at, Some(3), "{bad}");
        assert!(reason.to_string().contains(text), "{bad}: {reason}");
    }
}

#[test]
fn refuses_a_sequence_on_an_ingress_counter_source() {
    let (row, reason) = refused_quote("2,AAA,1000,1,99.5,10,100.00,5\n");
    assert_eq!(row, Some(2));
    assert!(matches!(reason, RefusalReason::UnexpectedValue { .. }));
}

#[test]
fn refuses_missing_columns_at_row_one() {
    let dir = with("quotes.csv", "source,instrument,event_time,bid_price\n");
    let refusal = read_recording(dir.path()).unwrap_err();
    assert_eq!(refusal.row, Some(1));
    assert!(matches!(refusal.reason, RefusalReason::Columns { .. }));
    assert!(refusal.to_string().contains("quotes.csv row 1"), "{refusal}");
}

#[test]
fn refuses_bad_trades_and_bars() {
    let head = "source,instrument,event_time,sequence,price,quantity,aggressor\n";
    for (row, text) in [
        ("1,AAA,1,1,100,0,buy\n", "quantity"),
        ("1,AAA,1,1,100,1,both\n", "aggressor"),
    ] {
        let dir = with("trades.csv", &format!("{head}{row}"));
        let refusal = read_recording(dir.path()).unwrap_err();
        assert_eq!(refusal.row, Some(2));
        assert!(refusal.to_string().contains(text), "{refusal}");
    }
    let head = "source,instrument,event_time,sequence,open_time,open,high,low,close,volume\n";
    let dir = with("bars.csv", &format!("{head}1,AAA,100,1,0,1,2,1,1.0000000001,0\n"));
    let refusal = read_recording(dir.path()).unwrap_err();
    assert!(matches!(
        refusal.reason,
        RefusalReason::BadValue { column: "close", .. }
    ));
    let dir = with("bars.csv", &format!("{head}1,AAA,100,1,100,1,1,1,1,0\n"));
    let refusal = read_recording(dir.path()).unwrap_err();
    assert_eq!(refusal.row, Some(2));
    assert!(matches!(refusal.reason, RefusalReason::BarTimes { .. }));
    let dir = with("bars.csv", &format!("{head}1,AAA,100,1,0,1,1,1,1,-1\n"));
    assert!(
        read_recording(dir.path())
            .unwrap_err()
            .to_string()
            .contains("volume")
    );
}

#[test]
fn refuses_a_bad_header() {
    for (text, needle) in [
        (r#"{"version":2,"instruments":[],"sources":[]}"#, "version 2"),
        (
            r#"{"version":1,"instruments":["A","A"],"sources":[]}"#,
            "instrument A",
        ),
        (
            r#"{"version":1,"instruments":[],"sources":[{"tag":1,"name":"a","continuity":"native"},{"tag":1,"name":"b","continuity":"native"}]}"#,
            "source tag 1",
        ),
        (
            r#"{"version":1,"instruments":[],"sources":[],"extra":1}"#,
            "extra",
        ),
    ] {
        let dir = with("recording.json", text);
        let refusal = read_recording(dir.path()).unwrap_err();
        assert_eq!(refusal.row, None);
        assert!(refusal.to_string().contains(needle), "{refusal}");
    }
    let dir = TempDir::new().unwrap();
    assert!(matches!(
        read_recording(dir.path()).unwrap_err().reason,
        RefusalReason::Unreadable(_)
    ));
}
