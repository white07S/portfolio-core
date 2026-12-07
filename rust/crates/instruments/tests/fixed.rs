#![expect(
    clippy::expect_used,
    reason = "test helpers fail the test on invalid fixtures"
)]

use instruments::InstrumentError;
use money::{MoneyError, Price, Quantity, notional};
use rust_decimal::Decimal;

const MAX: i64 = i64::MAX;

fn nano(count: i64) -> Decimal {
    Decimal::new(count, 9)
}

fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).expect("test literal")
}

fn price(count: i64) -> Price {
    Price::from_decimal(nano(count)).expect("in range")
}

fn quantity(count: i64) -> Quantity {
    Quantity::from_decimal(nano(count)).expect("in range")
}

#[test]
fn instrument_grids_and_values_obey_the_fixed_point_bounds() {
    use instruments::{InstrumentSpec, PriceSign, TickTable};
    use money::{Currency, Rounding};

    let usd = Currency::new("USD", 2).expect("currency");
    let spec = |tick, lot| InstrumentSpec::new(tick, lot, Decimal::ZERO, usd, PriceSign::Any);
    for (bad, error) in [
        (dec("0.0000000001"), MoneyError::TooPrecise),
        (dec("9223372036.854775808"), MoneyError::OutOfRange),
    ] {
        assert_eq!(
            spec(bad, Decimal::ONE),
            Err(InstrumentError::Value(error.clone()))
        );
        assert_eq!(
            spec(Decimal::ONE, bad),
            Err(InstrumentError::Value(error.clone()))
        );
        assert_eq!(TickTable::flat(bad), Err(InstrumentError::Value(error.clone())));
        assert_eq!(
            TickTable::new(vec![(Decimal::ZERO, Decimal::ONE), (bad, Decimal::ONE)]),
            Err(InstrumentError::Value(error.clone()))
        );
        let fine = spec(nano(1), nano(1)).expect("fine grid");
        assert_eq!(fine.price(bad), Err(InstrumentError::Value(error.clone())));
        assert_eq!(fine.quantity(bad), Err(InstrumentError::Value(error)));
    }
    let padded = dec("0.0000000010000000000000000000");
    let fine = spec(padded, padded).expect("trailing zeros are not precision");
    assert_eq!(fine.price(nano(MAX)), Ok(price(MAX)));
    assert_eq!(fine.price(nano(-MAX)), Ok(price(-MAX)));
    assert_eq!(fine.quantity(nano(MAX)), Ok(quantity(MAX)));
    assert_eq!(fine.price(Decimal::ZERO), Ok(price(0)));
    assert_eq!(
        fine.quantity(Decimal::ZERO),
        Err(InstrumentError::Value(MoneyError::NonPositiveQuantity))
    );
    assert_eq!(fine.round_price(dec("0.0000000006"), Rounding::Up), Ok(price(1)));
    assert_eq!(
        fine.round_price(dec("9223372036.8547758071"), Rounding::Up),
        Err(InstrumentError::Value(MoneyError::OutOfRange))
    );
    assert_eq!(
        fine.round_price(dec("9223372036.8547758071"), Rounding::Down),
        Ok(price(MAX))
    );
    let table = TickTable::flat(padded).expect("padded tick");
    assert!(table.on_grid(nano(MAX)));
    assert!(!table.on_grid(dec("9223372036.854775808")));
    assert_eq!(
        table.round(dec("9223372036.8547758071"), Rounding::Up),
        Err(InstrumentError::Value(MoneyError::OutOfRange))
    );
    assert_eq!(
        table.round(dec("9223372036.8547758071"), Rounding::Down),
        Ok(nano(MAX))
    );
}

#[test]
fn check_order_rechecks_unvalidated_values_and_compares_the_full_notional() {
    use instruments::{InstrumentSpec, PriceSign};
    use money::Currency;

    let usd = Currency::new("USD", 2).expect("currency");
    let coarse =
        InstrumentSpec::new(dec("0.25"), dec("2"), dec("10"), usd, PriceSign::Positive).expect("coarse grid");
    let q = Quantity::from_decimal(dec("2")).expect("quantity");
    for (p, error) in [
        ("-5", InstrumentError::NonPositivePrice),
        ("0", InstrumentError::NonPositivePrice),
        ("5.1", InstrumentError::OffTick),
        ("4.75", InstrumentError::BelowMinNotional),
    ] {
        assert_eq!(
            coarse.check_order(Price::from_decimal(dec(p)).expect("price"), q),
            Err(error)
        );
    }
    let p = Price::from_decimal(dec("5")).expect("price");
    assert_eq!(coarse.check_order(p, q), Ok(()));
    assert_eq!(
        coarse.check_order(p, Quantity::from_decimal(dec("1")).expect("quantity")),
        Err(InstrumentError::OffLot)
    );

    // The full product cannot convert to Decimal, but checking a floor must still work.
    for p in [price(MAX), price(-MAX)] {
        assert_eq!(
            notional(p, quantity(MAX)).to_decimal(),
            Err(MoneyError::OutOfRange)
        );
        for (minimum, accepted) in [
            ("85070591730234615847", true),
            ("85070591730234615847.39690778", true),
            ("85070591730234615847.39690779", false),
            ("85070591730234615848", false),
            ("79228162514264337593543950335", false),
        ] {
            let spec =
                InstrumentSpec::new(nano(1), nano(1), dec(minimum), usd, PriceSign::Any).expect("fine grid");
            assert_eq!(
                spec.check_order(p, quantity(MAX)),
                if accepted {
                    Ok(())
                } else {
                    Err(InstrumentError::BelowMinNotional)
                },
                "{minimum}"
            );
        }
    }
    // Floors can be more precise than a notional; they are neither rounded nor restricted.
    for (minimum, accepted) in [
        ("0.0000000000000000009", true),
        ("0.000000000000000001", true),
        ("0.0000000000000000011", false),
    ] {
        let spec =
            InstrumentSpec::new(nano(1), nano(1), dec(minimum), usd, PriceSign::Any).expect("fine grid");
        assert_eq!(
            spec.check_order(price(1), quantity(1)).is_ok(),
            accepted,
            "{minimum}"
        );
        assert_eq!(
            spec.check_order(price(-1), quantity(1)).is_ok(),
            accepted,
            "{minimum}"
        );
    }
}
