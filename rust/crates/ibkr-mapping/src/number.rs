#![expect(
    clippy::disallowed_types,
    reason = "this module is where the broker's floats become decimals; nothing else touches a float"
)]

//! Reading the broker's numbers, and refusing what cannot be passed on.

use connector_wire::data::ApiError;
use connector_wire::execution::ExecutionError;
use money::{Currency, Money, Rounding};
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;

/// How much of the broker's text goes into an error.
const CLIP: usize = 200;

/// Why a record is not passed on: a value that is not a number, an amount that would round, a
/// text the connector does not understand. It becomes the `Refused` answer of either interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(String);

impl Refusal {
    /// A refusal with the broker's text, clipped to a fixed length.
    #[must_use]
    pub fn new(text: &str) -> Self {
        Self(clip(text, CLIP))
    }

    /// The message, as it goes into the error body.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl From<Refusal> for ExecutionError {
    fn from(r: Refusal) -> Self {
        Self::Refused { message: r.0 }
    }
}

impl From<Refusal> for ApiError {
    fn from(r: Refusal) -> Self {
        Self::Refused { message: r.0 }
    }
}

/// The first `max` characters of `text`.
pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// A broker float as the decimal it prints as (what a float holds exactly enough), without
/// trailing zeros. NaN and infinity are refused.
pub(crate) fn decimal_of(value: f64) -> Result<Decimal, Refusal> {
    Decimal::from_f64(value)
        .map(|d| d.normalize())
        .ok_or_else(|| Refusal::new(&format!("{value} is not a number the connector can pass on")))
}

pub(crate) fn optional(value: Option<f64>) -> Result<Option<Decimal>, Refusal> {
    value.map(decimal_of).transpose()
}

/// Decimal places of a currency's smallest unit.
fn scale_of(code: &str) -> u32 {
    match code {
        "JPY" | "KRW" | "HUF" | "CLP" | "ISK" | "VND" => 0,
        _ => 2,
    }
}

/// An amount of money at its currency's scale, as the decimal that scale writes. It is refused
/// rather than rounded when it has more places than the currency carries. `what` names the value in
/// the message.
pub(crate) fn settled(raw: Decimal, currency: &str, what: &str) -> Result<Decimal, Refusal> {
    let currency = Currency::new(currency, scale_of(currency))
        .map_err(|e| Refusal::new(&format!("{what}: currency {currency:?}: {e}")))?;
    let money = Money::settle(raw, currency, Rounding::HalfEven)
        .map_err(|e| Refusal::new(&format!("{what}: {e}")))?;
    if money.amount() != raw {
        return Err(Refusal::new(&format!(
            "{what} {raw} has more places than {} carries",
            currency.code()
        )));
    }
    Ok(money.amount())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_become_short_decimals_and_nan_is_refused() {
        assert_eq!(decimal_of(0.1).unwrap().to_string(), "0.1");
        assert_eq!(decimal_of(12.0).unwrap().to_string(), "12");
        assert_eq!(decimal_of(-3.25).unwrap().to_string(), "-3.25");
        assert_eq!(decimal_of(0.1 + 0.2).unwrap().to_string(), "0.3");
        assert!(decimal_of(f64::NAN).is_err());
        assert!(decimal_of(f64::INFINITY).is_err());
    }

    #[test]
    fn an_error_text_is_clipped() {
        assert_eq!(Refusal::new(&"x".repeat(500)).message().len(), CLIP);
    }

    #[test]
    fn money_keeps_its_scale_and_is_never_rounded() {
        let usd = settled("1000.5".parse().unwrap(), "USD", "x").unwrap();
        assert_eq!(usd.to_string(), "1000.50");
        let jpy = settled("150000".parse().unwrap(), "JPY", "x").unwrap();
        assert_eq!(jpy.to_string(), "150000");
        assert!(settled("1000.505".parse().unwrap(), "USD", "x").is_err());
        assert!(settled("1".parse().unwrap(), "us dollar", "x").is_err());
    }
}
