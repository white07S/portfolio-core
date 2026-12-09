#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::disallowed_types,
    reason = "a test fails by panicking, and builds the broker's float records"
)]

//! Broker records to the execution interface's types, with invented accounts and instruments.

use connector_wire::execution::Side;
use ibkr_mapping::execution::{account_value, execution, order, position};
use ibkr_mapping::records::{
    AccountRow, Action, CommissionRecord, ExecutionRecord, FillSide, OrderRecord, OrderStatusRecord,
    PositionRecord,
};

fn row(tag: &str, value: &str, currency: &str) -> AccountRow {
    AccountRow {
        account: "ACC-0001".into(),
        tag: tag.into(),
        value: value.into(),
        currency: currency.into(),
    }
}

fn working_order() -> OrderRecord {
    OrderRecord {
        order_id: 7,
        order_ref: "cli-0001".into(),
        perm_id: 900_000_001,
        account: "ACC-0001".into(),
        action: Action::Buy,
        total_quantity: 10.0,
        order_type: "LMT".into(),
        limit_price: Some(99.5),
        conid: 1_000_001,
        symbol: "ACME".into(),
        state_status: "PreSubmitted".into(),
    }
}

fn fill() -> ExecutionRecord {
    ExecutionRecord {
        execution_id: "0001.0001".into(),
        order_ref: "cli-0001".into(),
        order_id: 7,
        perm_id: 900_000_001,
        account: "ACC-0001".into(),
        conid: 1_000_001,
        symbol: "ACME".into(),
        side: FillSide::Sold,
        shares: 4.0,
        price: 99.25,
        exchange: "EXCH1".into(),
        time: "20261207 09:31:02 EST".into(),
    }
}

#[test]
fn a_position_keeps_its_sign_and_digits() {
    let p = position(&PositionRecord {
        account: "ACC-0001".into(),
        conid: 1_000_002,
        symbol: "WIDG".into(),
        sec_type: "STK".into(),
        currency: "EUR".into(),
        position: -3.5,
        average_cost: 20.1,
    })
    .unwrap();
    assert_eq!(
        (
            p.quantity.to_string().as_str(),
            p.average_cost.to_string().as_str()
        ),
        ("-3.5", "20.1")
    );
}

#[test]
fn an_amount_keeps_its_currency_scale() {
    let v = account_value(&row("NetLiquidation", "1000.5", "USD"))
        .unwrap()
        .unwrap();
    assert_eq!(v.amount.to_string(), "1000.50");
    let v = account_value(&row("NetLiquidation", "150000", "JPY"))
        .unwrap()
        .unwrap();
    assert_eq!(v.amount.to_string(), "150000");
}

#[test]
fn an_amount_that_would_round_is_refused() {
    assert!(account_value(&row("NetLiquidation", "1000.505", "USD")).is_err());
    assert!(account_value(&row("NetLiquidation", "abc", "USD")).is_err());
    assert!(account_value(&row("NetLiquidation", "1", "us dollar")).is_err());
}

#[test]
fn other_tags_are_left_out() {
    assert_eq!(
        account_value(&row("AccountType", "INDIVIDUAL", "")).unwrap(),
        None
    );
}

#[test]
fn an_order_takes_its_fill_from_the_status_row() {
    let status = OrderStatusRecord {
        status: "Submitted".into(),
        filled: 4.0,
        remaining: 6.0,
        average_fill_price: Some(99.25),
    };
    let o = order(&working_order(), Some(&status)).unwrap();
    assert_eq!(o.client_order_id, "cli-0001");
    assert_eq!(o.status, "Submitted");
    assert_eq!(o.side, Some(Side::Buy));
    assert_eq!(o.quantity.to_string(), "10");
    assert_eq!(o.limit_price.unwrap().to_string(), "99.5");
    assert_eq!(o.filled.unwrap().to_string(), "4");
    assert_eq!(o.remaining.unwrap().to_string(), "6");
    assert_eq!(o.average_fill_price.unwrap().to_string(), "99.25");
}

#[test]
fn a_completed_order_has_only_its_state() {
    let o = order(&working_order(), None).unwrap();
    assert_eq!(o.status, "PreSubmitted");
    assert_eq!((o.filled, o.remaining, o.average_fill_price), (None, None, None));
}

#[test]
fn a_short_sale_action_has_no_side() {
    let mut rec = working_order();
    rec.action = Action::SellShort;
    assert_eq!(order(&rec, None).unwrap().side, None);
}

#[test]
fn a_fill_carries_its_commission_at_the_currency_scale() {
    let c = CommissionRecord {
        commission: 1.0,
        currency: "USD".into(),
    };
    let e = execution(&fill(), Some(&c)).unwrap();
    assert_eq!(e.side, Some(Side::Sell));
    assert_eq!(e.price.to_string(), "99.25");
    assert_eq!(e.commission.unwrap().to_string(), "1.00");
    assert_eq!(e.commission_currency.as_deref(), Some("USD"));
    let e = execution(&fill(), None).unwrap();
    assert_eq!((e.commission, e.commission_currency), (None, None));
}

#[test]
fn a_commission_that_would_round_is_refused() {
    let c = CommissionRecord {
        commission: 1.005,
        currency: "USD".into(),
    };
    assert!(execution(&fill(), Some(&c)).is_err());
}

#[test]
fn a_number_that_is_not_one_is_refused() {
    let mut rec = fill();
    rec.price = f64::NAN;
    assert!(execution(&rec, None).is_err());
}
