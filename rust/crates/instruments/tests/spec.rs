#![expect(
    clippy::expect_used,
    reason = "test helpers fail the test on invalid fixtures"
)]

use instruments::{InstrumentError, InstrumentSpec, PriceSign};
use money::{Currency, MoneyError, Price, Rounding, notional};
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    Decimal::from_str_exact(s).expect("test literal")
}
fn usd() -> Currency {
    Currency::new("USD", 2).expect("currency")
}

fn spec(tick: &str, min: &str, sign: PriceSign) -> InstrumentSpec {
    InstrumentSpec::new(dec(tick), dec("1"), dec(min), usd(), sign).expect("valid spec")
}

#[test]
fn invalid_rules_are_refused_at_construction() {
    for (tick, lot, floor) in [
        ("0", "1", "0"),
        ("-1", "1", "0"),
        ("1", "0", "0"),
        ("1", "-1", "0"),
        ("1", "1", "-1"),
    ] {
        assert_eq!(
            InstrumentSpec::new(dec(tick), dec(lot), dec(floor), usd(), PriceSign::Any),
            Err(InstrumentError::InvalidSpec)
        );
    }
}

#[test]
fn grids_are_enforced_and_rounding_names_its_direction() {
    let spec = spec("0.004", "1", PriceSign::Positive);
    assert_eq!(
        spec.price(dec("42.0040")).map(Price::to_decimal),
        Ok(dec("42.0040"))
    );
    assert_eq!(spec.price(dec("42.0050")), Err(InstrumentError::OffTick));
    let down = spec.round_price(dec("42.0079"), Rounding::Down);
    let up = spec.round_price(dec("42.0041"), Rounding::Up);
    assert_eq!(down.map(Price::to_decimal), Ok(dec("42.0040")));
    assert_eq!(up.map(Price::to_decimal), Ok(dec("42.0080")));
    assert_eq!(spec.price(dec("0")), Err(InstrumentError::NonPositivePrice));
    assert_eq!(spec.price(dec("-0.004")), Err(InstrumentError::NonPositivePrice));
    assert_eq!(
        spec.round_price(dec("0.001"), Rounding::Down),
        Err(InstrumentError::NonPositivePrice)
    );
    assert_eq!(spec.quantity(dec("1.5")), Err(InstrumentError::OffLot));
    assert_eq!(
        spec.quantity(dec("0")),
        Err(InstrumentError::Value(MoneyError::NonPositiveQuantity))
    );
}

/// Just below a grid point with many digits: a rounded quotient would land on the point
/// above; the remainder does not.
#[test]
fn rounding_down_never_lands_above() {
    let spec = spec("2", "0", PriceSign::Positive);
    let p = spec.round_price(dec("3.9999999999999999999999999999"), Rounding::Down);
    assert_eq!(p.map(Price::to_decimal), Ok(dec("2")));
    let p = spec.round_price(dec("2.0000000000000000000000000001"), Rounding::Up);
    assert_eq!(p.map(Price::to_decimal), Ok(dec("4")));
}

#[test]
fn instruments_that_trade_below_zero() {
    let spec = spec("0.25", "10", PriceSign::Any);
    let p = spec.price(dec("-3.50")).expect("negative price on grid");
    let q = spec.quantity(dec("4")).expect("lot");
    assert_eq!(notional(p, q).to_decimal(), Ok(dec("-14.00")));
    assert_eq!(spec.check_order(p, q), Ok(()), "the floor applies to the size");
    let small = spec.price(dec("-0.25")).expect("on grid");
    assert_eq!(spec.check_order(small, q), Err(InstrumentError::BelowMinNotional));
    assert_eq!(
        spec.round_price(dec("-3.6"), Rounding::Down)
            .map(Price::to_decimal),
        Ok(dec("-3.75"))
    );
}

#[test]
fn check_order_refuses_a_price_from_another_spec() {
    let fine = spec("0.004", "1", PriceSign::Positive);
    let coarse = spec("1", "0", PriceSign::Positive);
    let price = fine.price(dec("42.008")).expect("on grid");
    let qty = fine.quantity(dec("1")).expect("lot");
    assert_eq!(coarse.check_order(price, qty), Err(InstrumentError::OffTick));
}

#[test]
fn notional_floor_is_checked() {
    let spec = spec("0.01", "100", PriceSign::Positive);
    let price = spec.price(dec("42.13")).expect("on grid");
    let one = spec.quantity(dec("1")).expect("lot");
    let six = spec.quantity(dec("6")).expect("lot");
    assert_eq!(
        spec.check_order(price, one),
        Err(InstrumentError::BelowMinNotional)
    );
    assert_eq!(spec.check_order(price, six), Ok(()));
}

#[test]
fn the_lot_is_the_validated_step() {
    let s = InstrumentSpec::new(dec("0.01"), dec("0.5"), dec("0"), usd(), PriceSign::Positive)
        .expect("valid spec");
    assert_eq!(s.lot(), dec("0.5"));
}
