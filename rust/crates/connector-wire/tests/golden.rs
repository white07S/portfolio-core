#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "a test fails by panicking"
)]

//! Each golden file is a made-up message. It must read into its type and write back to the same
//! JSON, so a change of the wire format shows up here first.

use connector_wire::data::{ContractDetails, DailyBars, TradingHours};
use connector_wire::execution::{AccountSummary, Executions, OpenOrders, OrderLookup, Positions};
use connector_wire::orders::{AccessReport, CommandAccepted, CommandError, CommandRequest};
use serde::Serialize;
use serde::de::DeserializeOwned;

fn round_trips<T: DeserializeOwned + Serialize>(golden: &str) -> T {
    let value: T = serde_json::from_str(golden).unwrap();
    let written = serde_json::to_value(&value).unwrap();
    let expected: serde_json::Value = serde_json::from_str(golden).unwrap();
    assert_eq!(written, expected);
    value
}

#[test]
fn every_golden_message_round_trips() {
    round_trips::<Positions>(include_str!("fixtures/positions.json"));
    round_trips::<AccountSummary>(include_str!("fixtures/account.json"));
    round_trips::<AccountSummary>(include_str!("fixtures/account_without_ledger.json"));
    round_trips::<OpenOrders>(include_str!("fixtures/open_orders.json"));
    round_trips::<Executions>(include_str!("fixtures/executions.json"));
    round_trips::<OrderLookup>(include_str!("fixtures/order_lookup.json"));
    round_trips::<DailyBars>(include_str!("fixtures/daily_bars.json"));
    round_trips::<Vec<ContractDetails>>(include_str!("fixtures/contract_details.json"));
    round_trips::<TradingHours>(include_str!("fixtures/trading_hours.json"));
    round_trips::<Vec<CommandRequest>>(include_str!("fixtures/commands.json"));
    round_trips::<CommandAccepted>(include_str!("fixtures/command_accepted.json"));
    round_trips::<Vec<CommandError>>(include_str!("fixtures/command_errors.json"));
    round_trips::<AccessReport>(include_str!("fixtures/access.json"));
}

#[test]
fn a_decimal_keeps_the_scale_it_was_written_with() {
    let account: AccountSummary = round_trips(include_str!("fixtures/account.json"));
    assert_eq!(account.values[0].amount.to_string(), "25000.50");
    assert_eq!(account.values[2].amount.to_string(), "0.00");
}

#[test]
fn the_ledger_keeps_the_scale_of_its_amounts() {
    let account: AccountSummary = round_trips(include_str!("fixtures/account.json"));
    let ledger = &account.ledger[0];
    assert_eq!(ledger.base_currency, "USD");
    assert_eq!(ledger.currencies[0].cash.to_string(), "3000.00");
    assert_eq!(ledger.currencies[1].exchange_rate.to_string(), "0.0066667");
    assert!(account.ledger_unavailable.is_none());
}

#[test]
fn an_answer_without_a_ledger_still_reads() {
    let old: AccountSummary = serde_json::from_str(r#"{"values":[]}"#).unwrap();
    assert!(old.ledger.is_empty());
    assert!(old.ledger_unavailable.is_none());
    let reason: AccountSummary = round_trips(include_str!("fixtures/account_without_ledger.json"));
    assert!(reason.ledger.is_empty());
    assert!(reason.ledger_unavailable.is_some());
}
