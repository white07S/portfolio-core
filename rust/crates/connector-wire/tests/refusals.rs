#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "a test fails by panicking"
)]

//! What a reader of the wire refuses: unknown fields, a float where an amount belongs, and tags
//! it does not know.

use connector_wire::data::{ApiError, BarsOf, ContractQuery, DailyBar, DailyBarsRequest, Session};
use connector_wire::execution::{AccountSummary, ExecutionError, ExecutionsQuery, LookupStage, Position};

const POSITION: &str = r#"{"account":"ACC-0001","conid":1,"symbol":"ACME","sec_type":"STK","currency":"USD","quantity":"1","average_cost":"2"}"#;

#[test]
fn a_position_reads() {
    assert!(serde_json::from_str::<Position>(POSITION).is_ok());
}

#[test]
fn an_unknown_field_is_refused() {
    let extra = POSITION.replace(r#""quantity":"1""#, r#""quantity":"1","extra":true"#);
    assert!(serde_json::from_str::<Position>(&extra).is_err());
    assert!(serde_json::from_str::<ExecutionsQuery>(r#"{"since":"2026-12-06T09:30:00Z","x":1}"#).is_err());
    assert!(
        serde_json::from_str::<ContractQuery>(r#"{"by":"conid","conid":1,"exchange":"SMART","x":1}"#)
            .is_err()
    );
    assert!(serde_json::from_str::<ApiError>(r#"{"error":"busy","retry_after_ms":1,"x":1}"#).is_err());
}

#[test]
fn an_unknown_field_is_refused_on_a_variant_without_fields() {
    for name in ["not_found", "gateway_down", "timed_out"] {
        let plain = format!(r#"{{"error":"{name}"}}"#);
        let extra = format!(r#"{{"error":"{name}","extra":true}}"#);
        assert!(serde_json::from_str::<ApiError>(&plain).is_ok(), "{name}");
        assert!(serde_json::from_str::<ApiError>(&extra).is_err(), "{name}");
    }
    for name in ["not_found", "gateway_down"] {
        let plain = format!(r#"{{"error":"{name}"}}"#);
        let extra = format!(r#"{{"error":"{name}","extra":true}}"#);
        assert!(serde_json::from_str::<ExecutionError>(&plain).is_ok(), "{name}");
        assert!(serde_json::from_str::<ExecutionError>(&extra).is_err(), "{name}");
    }
}

#[test]
fn a_float_is_not_an_amount() {
    let float = POSITION.replace(r#""quantity":"1""#, r#""quantity":1.5"#);
    assert!(serde_json::from_str::<Position>(&float).is_err());
    let bar = r#"{"date":"2026-12-03","open":1.0,"high":"1","low":"1","close":"1","volume":"1"}"#;
    assert!(serde_json::from_str::<DailyBar>(bar).is_err());
}

#[test]
fn a_request_reads_with_its_defaults() {
    let r: DailyBarsRequest =
        serde_json::from_str(r#"{"conid":1000001,"from":"2026-01-02","to":"2026-02-03"}"#).unwrap();
    assert_eq!(r.exchange, "SMART");
    assert_eq!(r.of, BarsOf::AdjustedLast);
}

#[test]
fn the_query_is_tagged_and_unknown_tags_are_refused() {
    let q: ContractQuery = serde_json::from_str(
        r#"{"by":"symbol","symbol":"IDX","exchange":"EXCH1","sec_type":"IND","currency":"USD"}"#,
    )
    .unwrap();
    assert!(matches!(q, ContractQuery::Symbol { .. }));
    assert!(serde_json::from_str::<ContractQuery>(r#"{"by":"isin","isin":"x"}"#).is_err());
    assert!(serde_json::from_str::<Session>(r#"{"state":"half","date":"2026-12-07"}"#).is_err());
}

#[test]
fn the_error_bodies_are_stable() {
    let e = ApiError::Busy { retry_after_ms: 1500 };
    assert_eq!(
        serde_json::to_string(&e).unwrap(),
        r#"{"error":"busy","retry_after_ms":1500}"#
    );
    assert_eq!(e.status(), 429);

    let e = ExecutionError::NotFound {};
    assert_eq!(serde_json::to_string(&e).unwrap(), r#"{"error":"not_found"}"#);
    assert_eq!(e.status(), 404);
}

#[test]
fn a_timeout_names_its_stage_only_when_it_has_one() {
    assert_eq!(
        serde_json::to_string(&ExecutionError::TIMED_OUT).unwrap(),
        r#"{"error":"timed_out"}"#
    );
    let e = ExecutionError::TimedOut {
        stage: Some(LookupStage::CompletedOrders),
    };
    assert_eq!(
        serde_json::to_string(&e).unwrap(),
        r#"{"error":"timed_out","stage":"completed_orders"}"#
    );
    assert_eq!(e.status(), 504);
    assert_eq!(
        e.to_string(),
        "the gateway did not answer in time (waiting for completed_orders)"
    );
}

#[test]
fn the_paths_carry_the_version() {
    assert_eq!(connector_wire::VERSION, "v1");
}

#[test]
fn a_decimal_beyond_the_precision_is_refused_not_rounded() {
    let tiny = POSITION.replace(
        r#""quantity":"1""#,
        r#""quantity":"0.00000000000000000000000000001""#,
    );
    assert!(serde_json::from_str::<Position>(&tiny).is_err());
}

#[test]
fn a_command_refuses_a_float_amount_and_an_unknown_field() {
    use connector_wire::orders::{CommandError, CommandRequest};
    let place = r#"{"type":"place","command_id":"CMD-1","client_order_id":"ORD-1","venue":"example-venue","account":"ACC-0001","instrument":"ACME","side":"buy","quantity":"1","phase":"continuous","session":1,"occurrence":1,"deadline_ms":1}"#;
    assert!(serde_json::from_str::<CommandRequest>(place).is_ok());
    let float = place.replace(r#""quantity":"1""#, r#""quantity":1.5"#);
    assert!(serde_json::from_str::<CommandRequest>(&float).is_err());
    let extra = place.replace(r#""deadline_ms":1"#, r#""deadline_ms":1,"x":1"#);
    assert!(serde_json::from_str::<CommandRequest>(&extra).is_err());
    assert!(serde_json::from_str::<CommandError>(r#"{"error":"unauthorised","x":1}"#).is_err());
}

#[test]
fn a_place_without_its_venue_account_or_instrument_is_refused() {
    use connector_wire::orders::CommandRequest;
    let golden: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("fixtures/commands.json")).unwrap();
    for field in ["venue", "account", "instrument"] {
        for value in [None, Some(serde_json::Value::Null), Some("".into())] {
            let mut place = golden[0].clone();
            let fields = place.as_object_mut().unwrap();
            match &value {
                None => fields.remove(field),
                Some(value) => fields.insert(field.to_owned(), value.clone()),
            };
            assert!(
                serde_json::from_value::<CommandRequest>(place).is_err(),
                "{field}: {value:?}"
            );
        }
    }
}

#[test]
fn the_ledger_refuses_unknown_fields_and_floats() {
    let ledger = r#"{"values":[],"ledger":[{"account":"A","base_currency":"USD","currencies":[{"currency":"USD","cash":"1.00","exchange_rate":"1"}]}]}"#;
    assert!(serde_json::from_str::<AccountSummary>(ledger).is_ok());
    for (from, to) in [
        (r#""values":[]"#, r#""values":[],"extra":1"#),
        (r#""base_currency":"USD""#, r#""base_currency":"USD","extra":1"#),
        (r#""cash":"1.00""#, r#""cash":"1.00","extra":1"#),
        (r#""cash":"1.00""#, r#""cash":1.0"#),
        (r#""exchange_rate":"1""#, r#""exchange_rate":1"#),
    ] {
        assert!(
            serde_json::from_str::<AccountSummary>(&ledger.replace(from, to)).is_err(),
            "{to}"
        );
    }
}
