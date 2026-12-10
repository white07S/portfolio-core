#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "a test fails by panicking"
)]

//! The broker's hours text as sessions, with invented hours.

use connector_wire::data::Session;
use ibkr_mapping::hours::{sessions, zone};

fn ts(x: &str) -> jiff::Timestamp {
    x.parse().unwrap()
}

#[test]
fn central_european_hours_become_instants_in_winter_and_summer() {
    let s = sessions(
        "20260104:CLOSED;20260105:0900-20260105:1700;;20260615:0900-20260615:1700",
        "MET",
    )
    .unwrap();
    assert_eq!(
        s[0],
        Session::Closed {
            date: "2026-01-04".parse().unwrap()
        }
    );
    assert_eq!(
        s[1],
        Session::Open {
            date: "2026-01-05".parse().unwrap(),
            from: ts("2026-01-05T08:00:00Z"),
            to: ts("2026-01-05T16:00:00Z"),
        },
        "09:00 CET is 08:00 UTC"
    );
    assert_eq!(
        s[2],
        Session::Open {
            date: "2026-06-15".parse().unwrap(),
            from: ts("2026-06-15T07:00:00Z"),
            to: ts("2026-06-15T15:00:00Z"),
        },
        "09:00 CEST is 07:00 UTC"
    );
}

#[test]
fn a_session_may_end_on_the_next_day() {
    let s = sessions("20260105:1800-20260106:1700", "US/Eastern").unwrap();
    assert!(matches!(s[0], Session::Open { .. }));
}

#[test]
fn malformed_hours_are_refused() {
    for bad in [
        "2026010:CLOSED",
        "20260105:0900",
        "20260105:0900-x",
        "20260105:2500-20260105:1700",
        "20260105:1700-20260105:0900",
    ] {
        assert!(sessions(bad, "MET").is_err(), "{bad}");
    }
    assert!(sessions("20260104:CLOSED", "Not/AZone").is_err());
    assert!(zone("US/Eastern").is_ok() && zone("MET").is_ok());
}

#[test]
fn more_sessions_than_a_week_or_two_are_refused() {
    let many = (0..61)
        .map(|_| "20260105:0900-20260105:1700")
        .collect::<Vec<_>>()
        .join(";");
    assert!(sessions(&many, "MET").is_err());
}
