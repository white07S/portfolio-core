//! The data interface: three requests, three answers and one error. Every request is a JSON
//! `POST` to the connector's data port:
//!
//! | path                    | request                  | answer                      |
//! |-------------------------|--------------------------|-----------------------------|
//! | `/v1/daily-bars`        | [`DailyBarsRequest`]     | [`DailyBars`]               |
//! | `/v1/contract-details`  | [`ContractQuery`]        | a list of [`ContractDetails`] |
//! | `/v1/trading-hours`     | [`TradingHoursRequest`]  | [`TradingHours`]            |
//!
//! A failure is an [`ApiError`] with the matching HTTP status.

use jiff::Timestamp;
use jiff::civil::Date;
use rust_decimal::Decimal;
use rust_decimal::serde::str as decimal;
use serde::{Deserialize, Serialize};

/// What a daily bar reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarsOf {
    /// Closes adjusted for splits and dividends (funds).
    #[default]
    AdjustedLast,
    /// Traded prices, unadjusted.
    Trades,
    /// Midpoint of bid and ask (currency pairs have no traded price).
    Midpoint,
}

fn smart() -> String {
    "SMART".to_owned()
}

/// Daily bars of one contract between two dates, both included, regular trading hours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DailyBarsRequest {
    pub conid: i32,
    #[serde(default = "smart")]
    pub exchange: String,
    #[serde(default)]
    pub of: BarsOf,
    pub from: Date,
    pub to: Date,
}

/// One day's bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DailyBar {
    pub date: Date,
    #[serde(with = "decimal")]
    pub open: Decimal,
    #[serde(with = "decimal")]
    pub high: Decimal,
    #[serde(with = "decimal")]
    pub low: Decimal,
    #[serde(with = "decimal")]
    pub close: Decimal,
    #[serde(with = "decimal")]
    pub volume: Decimal,
}

/// The answer of `/v1/daily-bars`: the bars, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DailyBars {
    pub conid: i32,
    pub bars: Vec<DailyBar>,
}

/// Which contract: by its id, or by symbol and exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContractQuery {
    Conid {
        conid: i32,
        #[serde(default = "smart")]
        exchange: String,
    },
    Symbol {
        symbol: String,
        exchange: String,
        /// The broker's security type: `STK`, `CASH`, `IND`, ...
        sec_type: String,
        currency: String,
    },
}

/// What the broker says a contract is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractDetails {
    pub conid: i32,
    pub symbol: String,
    pub sec_type: String,
    pub long_name: String,
    pub primary_exchange: String,
    pub currency: String,
    pub local_symbol: String,
    pub trading_class: String,
    #[serde(with = "decimal")]
    pub min_tick: Decimal,
    pub valid_exchanges: Vec<String>,
    pub time_zone: String,
    /// The broker's own text: `20260105:0900-20260105:1700;20260104:CLOSED;...`.
    pub trading_hours: String,
    pub liquid_hours: String,
}

/// Which of the broker's two hour lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoursOf {
    /// Regular trading hours.
    #[default]
    Liquid,
    /// Including extended hours.
    Trading,
}

/// The request of `/v1/trading-hours`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TradingHoursRequest {
    pub conid: i32,
    #[serde(default = "smart")]
    pub exchange: String,
    #[serde(default)]
    pub of: HoursOf,
}

/// One day of a contract's hours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Session {
    Open {
        date: Date,
        from: Timestamp,
        to: Timestamp,
    },
    Closed {
        date: Date,
    },
}

/// The answer of `/v1/trading-hours`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TradingHours {
    pub conid: i32,
    /// The contract's time zone, as the broker names it.
    pub time_zone: String,
    pub sessions: Vec<Session>,
}

/// Why a request failed. The HTTP status is [`ApiError::status`]; the body is this value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "error", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApiError {
    /// Over the broker's pacing limits (or the gateway session is in use): ask again after the
    /// wait.
    #[error("busy, retry after {retry_after_ms} ms")]
    Busy { retry_after_ms: u64 },
    #[error("bad request: {message}")]
    BadRequest { message: String },
    #[error("no such contract")]
    NotFound {},
    /// The gateway is not logged in or not reachable.
    #[error("gateway unavailable")]
    GatewayDown {},
    #[error("the gateway did not answer in time")]
    TimedOut {},
    /// The broker refused the request; its text, clipped.
    #[error("refused by the broker: {message}")]
    Refused { message: String },
}

impl ApiError {
    /// The HTTP status that goes with this error.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Busy { .. } => 429,
            Self::BadRequest { .. } => 400,
            Self::NotFound {} => 404,
            Self::GatewayDown {} => 503,
            Self::TimedOut {} => 504,
            Self::Refused { .. } => 502,
        }
    }
}
