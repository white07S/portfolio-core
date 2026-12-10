#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
//! The fields of orders and executions that a connector knows from a place command. They are
//! optional: the golden messages without them still read.

use connector_wire::execution::{Executions, OpenOrders};

#[test]
fn what_a_place_command_named_round_trips() {
    let mut orders: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/open_orders.json")).unwrap();
    for order in orders["orders"].as_array_mut().unwrap() {
        order["phase"] = serde_json::json!({"phase": "continuous", "session": 1, "occurrence": 7});
    }
    let read: OpenOrders = serde_json::from_value(orders.clone()).unwrap();
    assert_eq!(serde_json::to_value(read).unwrap(), orders);

    let mut executions: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/executions.json")).unwrap();
    for execution in executions["executions"].as_array_mut().unwrap() {
        execution["instrument"] = "ACME".into();
        execution["executed_at"] = "2026-01-05T14:31:02Z".into();
    }
    let read: Executions = serde_json::from_value(executions.clone()).unwrap();
    assert_eq!(serde_json::to_value(read).unwrap(), executions);
}
