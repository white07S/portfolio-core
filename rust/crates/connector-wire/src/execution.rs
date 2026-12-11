//! The read-only execution interface: what the account holds, what is working at the broker and
//! what was filled. Every request is a `GET` on the connector's execution port:
//!
//! | path                                 | answer                 |
//! |--------------------------------------|------------------------|
//! | `/v1/positions`                      | [`Positions`]          |
//! | `/v1/account`                        | [`AccountSummary`]     |
//! | `/v1/open-orders`                    | [`OpenOrders`]         |
//! | `/v1/executions?since=<RFC 3339>`    | [`Executions`]         |
//! | `/v1/orders/by-client-id/{id}`       | [`OrderLookup`]        |
//!
//! A failure is an [`ExecutionError`] with the matching HTTP status. The *client order id* is the
//! order reference the caller gave the order when it placed it; the broker's own ids come along
//! for the log.

use crate::decimal::{self, option as decimal_option};
use contracts::{ExecutionPhase, InstrumentId};
use jiff::Timestamp;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One holding of the account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub account: String,
    pub conid: i32,
    pub symbol: String,
    /// The broker's security type: `STK`, `CASH`, ...
    pub sec_type: String,
    pub currency: String,
    /// Signed: negative is short.
    #[serde(with = "decimal")]
    pub quantity: Decimal,
    /// Per unit, in the contract's currency.
    #[serde(with = "decimal")]
    pub average_cost: Decimal,
}

/// The answer of `/v1/positions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Positions {
    pub positions: Vec<Position>,
}

/// One account value: a tag of the broker's account summary at its currency's scale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountValue {
    pub account: String,
    /// `NetLiquidation`, `TotalCashValue`, `AvailableFunds`, `BuyingPower` or `GrossPositionValue`.
    pub tag: String,
    #[serde(with = "decimal")]
    pub amount: Decimal,
    /// A currency code, or `BASE`: the value is then the connector's total over the account in
    /// its base currency, beside the ledger of each currency, and not a balance in a currency.
    pub currency: String,
}

/// One currency of an account's ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurrencyLedger {
    /// A currency code.
    pub currency: String,
    /// The cash balance in that currency, as the broker states it: exact, and it may be finer than
    /// the currency's unit.
    #[serde(with = "decimal")]
    pub cash: Decimal,
    /// How many units of the account's base currency one unit of this currency is worth.
    #[serde(with = "decimal")]
    pub exchange_rate: Decimal,
}

/// An account's ledger: its base currency and the cash of each currency it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountLedger {
    pub account: String,
    pub base_currency: String,
    pub currencies: Vec<CurrencyLedger>,
}

/// The answer of `/v1/account`.
///
/// `values` carry a total cash value once, in the base currency, so they are not balances of a
/// currency: the balance of each currency is in `ledger`. A connector that cannot give a ledger,
/// or all of it, says why in `ledger_unavailable` (a text that names no account and no amount).
/// Both fields may be left out; a reader then has no ledger and no reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSummary {
    pub values: Vec<AccountValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger: Vec<AccountLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_unavailable: Option<String>,
}

/// Which way an order trades.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

/// The session occurrence and phase an order was placed for, as its place command named them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderPhase {
    pub phase: ExecutionPhase,
    pub session: u64,
    pub occurrence: u64,
}

/// An order at the broker. `status` is the broker's own word (`Submitted`, `Filled`, ...),
/// unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    pub client_order_id: String,
    pub broker_order_id: i32,
    pub perm_id: i64,
    pub account: String,
    pub conid: i32,
    pub symbol: String,
    /// `None` for a short-sale action, which this interface does not describe.
    pub side: Option<Side>,
    #[serde(with = "decimal")]
    pub quantity: Decimal,
    /// The broker's order type: `LMT`, `MKT`, ...
    pub order_type: String,
    #[serde(default, with = "decimal_option")]
    pub limit_price: Option<Decimal>,
    pub status: String,
    #[serde(default, with = "decimal_option")]
    pub filled: Option<Decimal>,
    #[serde(default, with = "decimal_option")]
    pub remaining: Option<Decimal>,
    #[serde(default, with = "decimal_option")]
    pub average_fill_price: Option<Decimal>,
    /// The `phase`, `session` and `occurrence` of the place command that made the order; absent
    /// for an order the connector did not place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<OrderPhase>,
}

/// The answer of `/v1/open-orders`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenOrders {
    pub orders: Vec<Order>,
}

/// One fill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub execution_id: String,
    /// Empty when the order was placed without a client order id.
    pub client_order_id: String,
    pub broker_order_id: i32,
    pub perm_id: i64,
    pub account: String,
    pub conid: i32,
    pub symbol: String,
    pub side: Option<Side>,
    #[serde(with = "decimal")]
    pub shares: Decimal,
    #[serde(with = "decimal")]
    pub price: Decimal,
    pub exchange: String,
    /// The broker's own text for the time, as received.
    pub time: String,
    /// Absent until the broker's commission report arrives.
    #[serde(default, with = "decimal_option")]
    pub commission: Option<Decimal>,
    pub commission_currency: Option<String>,
    /// The `instrument` of the place command that made the order; absent if the connector does
    /// not know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<InstrumentId>,
    /// `time` as an instant; absent if the connector cannot tell it exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_at: Option<Timestamp>,
}

/// The answer of `/v1/executions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Executions {
    pub executions: Vec<Execution>,
}

/// What the broker knows of one client order id: the order (working or completed) and its fills of
/// today. At least one of them is present; otherwise the answer is [`ExecutionError::NotFound`],
/// which says only that the gateway has not seen the order in its current session or today. An
/// order that ended before a gateway restart is not found, so the caller reconciles against its
/// positions too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderLookup {
    pub order: Option<Order>,
    pub executions: Vec<Execution>,
}

/// The `since` of an executions request, as the query string carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionsQuery {
    pub since: Timestamp,
}

/// The gateway requests of the order lookup, in the order it makes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LookupStage {
    OpenOrders,
    CompletedOrders,
    Executions,
}

impl LookupStage {
    /// The stage as the error body writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::OpenOrders => "open_orders",
            Self::CompletedOrders => "completed_orders",
            Self::Executions => "executions",
        }
    }
}

/// Why a request failed. The HTTP status is [`ExecutionError::status`]; the body is this value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "error", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionError {
    /// The gateway session is in use by another request: ask again after the wait.
    #[error("busy, retry after {retry_after_ms} ms")]
    Busy { retry_after_ms: u64 },
    #[error("bad request: {message}")]
    BadRequest { message: String },
    #[error("no such order")]
    NotFound {},
    /// The gateway is not logged in or not reachable.
    #[error("gateway unavailable")]
    GatewayDown {},
    /// `stage` names the gateway request that had not finished, for a call that makes several (the
    /// order lookup); `None` when the call makes one or the stage is not known. A timeout is never
    /// "absent": the answer is unknown.
    #[error("the gateway did not answer in time{}", .stage.map(|s| format!(" (waiting for {})", s.name())).unwrap_or_default())]
    TimedOut {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<LookupStage>,
    },
    /// The broker answered something the connector will not pass on (a refusal, or a value that
    /// does not read as a number); its text, clipped.
    #[error("refused: {message}")]
    Refused { message: String },
}

impl ExecutionError {
    /// A timeout with no stage to name.
    pub const TIMED_OUT: Self = Self::TimedOut { stage: None };

    /// The HTTP status that goes with this error.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Busy { .. } => 429,
            Self::BadRequest { .. } => 400,
            Self::NotFound {} => 404,
            Self::GatewayDown {} => 503,
            Self::TimedOut { .. } => 504,
            Self::Refused { .. } => 502,
        }
    }
}
