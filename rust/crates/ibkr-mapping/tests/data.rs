#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::disallowed_types,
    reason = "a test fails by panicking, and builds the broker's float records"
)]

//! Broker records to the data interface's types, with invented instruments.

use connector_wire::data::ApiError;
use ibkr_mapping::data::{broker_error, contract_details, daily_bars};
use ibkr_mapping::records::{BarRecord, ContractRecord};
use jiff::civil::Date;

fn d(s: &str) -> Date {
    s.parse().unwrap()
}

fn bar(date: &str, close: f64) -> BarRecord {
    BarRecord {
        date: d(date),
        open: 100.1,
        high: 101.0,
        low: 99.5,
        close,
        volume: 120_000.0,
    }
}

fn contract() -> ContractRecord {
    ContractRecord {
        conid: 1_000_001,
        symbol: "ACME".into(),
        sec_type: "STK".into(),
        long_name: "Acme Example Corp".into(),
        primary_exchange: "EXCH1".into(),
        currency: "USD".into(),
        local_symbol: "ACME".into(),
        trading_class: "ACME".into(),
        min_tick: 0.01,
        valid_exchanges: vec!["EXCH1".into(), "SMART".into()],
        time_zone: "US/Eastern".into(),
        trading_hours: vec!["20261207:0400-20261207:2000".into(), "20261206:CLOSED".into()],
        liquid_hours: vec!["20261207:0930-20261207:1600".into(), "20261206:CLOSED".into()],
    }
}

#[test]
fn bars_outside_the_dates_asked_for_are_dropped() {
    let records = [
        bar("2026-12-02", 1.0),
        bar("2026-12-03", 100.75),
        bar("2026-12-04", 102.0),
        bar("2026-12-05", 3.0),
    ];
    let bars = daily_bars(&records, d("2026-12-03"), d("2026-12-04")).unwrap();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].date, d("2026-12-03"));
    assert_eq!(bars[0].close.to_string(), "100.75");
    assert_eq!(bars[0].volume.to_string(), "120000");
}

#[test]
fn one_bad_bar_refuses_the_answer() {
    let records = [bar("2026-12-03", f64::INFINITY)];
    assert!(daily_bars(&records, d("2026-12-03"), d("2026-12-03")).is_err());
}

#[test]
fn contract_details_join_the_hours_and_clip_free_text() {
    let mut c = contract();
    c.long_name = "x".repeat(300);
    let details = contract_details(&c).unwrap();
    assert_eq!(details.long_name.len(), 200);
    assert_eq!(details.min_tick.to_string(), "0.01");
    assert_eq!(
        details.trading_hours,
        "20261207:0400-20261207:2000;20261206:CLOSED"
    );
    assert_eq!(details.valid_exchanges, ["EXCH1", "SMART"]);
}

#[test]
fn an_hours_list_that_is_too_long_is_refused_not_cut() {
    let mut c = contract();
    c.trading_hours = vec!["20261207:0400-20261207:2000".into(); 200];
    assert!(contract_details(&c).is_err());
}

#[test]
fn the_brokers_text_becomes_the_matching_error() {
    assert_eq!(
        broker_error("No security definition has been found for the request"),
        ApiError::NotFound {}
    );
    match broker_error(&"y".repeat(500)) {
        ApiError::Refused { message } => assert_eq!(message.len(), 200),
        other @ (ApiError::Busy { .. }
        | ApiError::BadRequest { .. }
        | ApiError::NotFound {}
        | ApiError::GatewayDown {}
        | ApiError::TimedOut {}) => panic!("{other:?}"),
    }
}
