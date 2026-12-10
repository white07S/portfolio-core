#![expect(
    clippy::disallowed_types,
    reason = "these records mirror the broker's float fields; the mapping reads them as decimals at once"
)]

//! The broker's records as plain data: the fields the connector reads, as the broker sends them
//! (numbers as floats, text as text). A program that uses an SDK builds these from the SDK's types.

use jiff::civil::Date;

/// What an order does. The short-sale actions have no counterpart on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Buy,
    Sell,
    SellShort,
    SellLong,
}

/// Which way a fill went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillSide {
    Bought,
    Sold,
}

/// One holding, from the broker's positions stream.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionRecord {
    pub account: String,
    pub conid: i32,
    pub symbol: String,
    pub sec_type: String,
    pub currency: String,
    pub position: f64,
    pub average_cost: f64,
}

/// One row of the account summary: the value is the broker's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    pub account: String,
    pub tag: String,
    pub value: String,
    pub currency: String,
}

/// An order as the broker describes it, with the status of its order state.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderRecord {
    pub order_id: i32,
    pub order_ref: String,
    pub perm_id: i64,
    pub account: String,
    pub action: Action,
    pub total_quantity: f64,
    pub order_type: String,
    pub limit_price: Option<f64>,
    pub conid: i32,
    pub symbol: String,
    /// The status in the order's state; a completed order carries only this one.
    pub state_status: String,
}

/// The latest status row of a working order.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderStatusRecord {
    pub status: String,
    pub filled: f64,
    pub remaining: f64,
    pub average_fill_price: Option<f64>,
}

/// One fill.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionRecord {
    pub execution_id: String,
    pub order_ref: String,
    pub order_id: i32,
    pub perm_id: i64,
    pub account: String,
    pub conid: i32,
    pub symbol: String,
    pub side: FillSide,
    pub shares: f64,
    pub price: f64,
    pub exchange: String,
    pub time: String,
}

/// The commission the broker reports for a fill.
#[derive(Debug, Clone, PartialEq)]
pub struct CommissionRecord {
    pub commission: f64,
    pub currency: String,
}

/// One daily bar.
#[derive(Debug, Clone, PartialEq)]
pub struct BarRecord {
    pub date: Date,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// A contract's details. The two hour lists are the broker's items, one text per list entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ContractRecord {
    pub conid: i32,
    pub symbol: String,
    pub sec_type: String,
    pub long_name: String,
    pub primary_exchange: String,
    pub currency: String,
    pub local_symbol: String,
    pub trading_class: String,
    pub min_tick: f64,
    pub valid_exchanges: Vec<String>,
    pub time_zone: String,
    pub trading_hours: Vec<String>,
    pub liquid_hours: Vec<String>,
}
