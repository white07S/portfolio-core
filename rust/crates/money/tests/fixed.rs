//! The fixed-point types against `Decimal`, and their edges.

#![expect(clippy::expect_used, reason = "test helpers fail the test on a bad literal")]

use money::MoneyError;
use money::arithmetic::{exact_add, exact_mul, exact_sub};
use money::{Notional, Price, Quantity, Size, notional};
use proptest::prelude::*;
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

/// Counts over the whole range, with the edges and small values drawn often.
fn signed() -> impl Strategy<Value = i64> {
    prop_oneof![-MAX..=MAX, -1_000_i64..=1_000, Just(MAX), Just(-MAX)]
}

fn positive() -> impl Strategy<Value = i64> {
    prop_oneof![1..=MAX, 1_i64..=1_000, Just(MAX)]
}

/// What a checked operation must give when `Decimal` gives `exact`.
fn expected(exact: Decimal) -> Result<Decimal, MoneyError> {
    if exact.abs() <= nano(MAX) {
        Ok(exact)
    } else {
        Err(MoneyError::Overflow)
    }
}

proptest! {
    #[test]
    fn prices_follow_decimal(a in signed(), b in signed()) {
        let (x, y) = (price(a), price(b));
        prop_assert_eq!(x.to_decimal(), nano(a));
        prop_assert_eq!(Price::from_decimal(x.to_decimal()), Ok(x));
        prop_assert_eq!(x.cmp(&y), nano(a).cmp(&nano(b)));
        let sum = exact_add(nano(a), nano(b)).expect("exact");
        prop_assert_eq!(x.checked_add(y).map(Price::to_decimal), expected(sum));
        let difference = exact_sub(nano(a), nano(b)).expect("exact");
        prop_assert_eq!(x.checked_sub(y).map(Price::to_decimal), expected(difference));
    }

    #[test]
    fn quantities_and_sizes_follow_decimal(a in positive(), b in positive()) {
        let (x, y) = (quantity(a), quantity(b));
        let (s, t) = (Size::from(x), Size::from(y));
        prop_assert_eq!(Quantity::from_decimal(x.to_decimal()), Ok(x));
        prop_assert_eq!(Size::from_decimal(s.to_decimal()), Ok(s));
        prop_assert_eq!(Quantity::try_from(s), Ok(x));
        prop_assert_eq!(x.cmp(&y), nano(a).cmp(&nano(b)));
        prop_assert_eq!(s.cmp(&t), nano(a).cmp(&nano(b)));
        let sum = expected(exact_add(nano(a), nano(b)).expect("exact"));
        prop_assert_eq!(x.checked_add(y).map(Quantity::to_decimal), sum.clone());
        prop_assert_eq!(s.checked_add(t).map(Size::to_decimal), sum);
        let left = exact_sub(nano(a), nano(b)).expect("exact");
        let some_left = if a > b { Ok(left) } else { Err(MoneyError::NonPositiveQuantity) };
        prop_assert_eq!(x.checked_sub(y).map(Quantity::to_decimal), some_left);
        let not_below = if a >= b { Ok(left) } else { Err(MoneyError::OutOfRange) };
        prop_assert_eq!(s.checked_sub(t).map(Size::to_decimal), not_below);
    }

    /// The reference is the integer product: `Decimal` cannot hold every notional.
    #[test]
    fn a_notional_is_the_exact_product(a in signed(), b in positive()) {
        let product = notional(price(a), quantity(b));
        let want = i128::from(a).checked_mul(i128::from(b)).expect("fits");
        match product.to_decimal() {
            Ok(value) => {
                prop_assert_eq!(Notional::from_decimal(value), Ok(product));
                let mut back = value;
                back.rescale(18);
                if back.scale() == 18 {
                    prop_assert_eq!(back.mantissa(), want);
                }
                // Where `Decimal` can multiply the factors exactly, the two agree.
                if let Ok(exact) = exact_mul(nano(a), nano(b)) {
                    prop_assert_eq!(value, exact);
                }
            }
            Err(error) => {
                prop_assert_eq!(error, MoneyError::OutOfRange);
                let mut digits = want;
                while digits.checked_rem(10) == Some(0) {
                    digits = digits.checked_div(10).expect("non-zero divisor");
                }
                prop_assert!(digits.unsigned_abs() >= 1 << 96);
            }
        }
    }

    #[test]
    fn notionals_order_and_sum_like_decimal(
        a in -1_000_000_000_000_i64..=1_000_000_000_000,
        b in 1_i64..=1_000_000_000_000,
        c in -1_000_000_000_000_i64..=1_000_000_000_000,
    ) {
        let (x, y) = (notional(price(a), quantity(b)), notional(price(c), quantity(b)));
        let (dx, dy) = (x.to_decimal().expect("small"), y.to_decimal().expect("small"));
        prop_assert_eq!(x.cmp(&y), dx.cmp(&dy));
        let sum = x.checked_add(y).expect("small");
        prop_assert_eq!(sum.to_decimal(), exact_add(dx, dy));
        prop_assert_eq!(sum.checked_sub(y), Ok(x));
    }
}

#[test]
fn ten_places_or_out_of_range_is_refused() {
    let fine = dec("0.0000000001");
    assert_eq!(Price::from_decimal(fine), Err(MoneyError::TooPrecise));
    assert_eq!(Quantity::from_decimal(fine), Err(MoneyError::TooPrecise));
    assert_eq!(Size::from_decimal(fine), Err(MoneyError::TooPrecise));
    assert_eq!(
        Notional::from_decimal(dec("0.0000000000000000001")),
        Err(MoneyError::TooPrecise)
    );
    // Trailing zeros are not precision.
    assert_eq!(
        Price::from_decimal(dec("1.50000000000000")).map(Price::to_decimal),
        Ok(dec("1.5"))
    );

    let over = dec("9223372036.854775808");
    for value in [over, -over, Decimal::MAX, Decimal::MIN] {
        assert_eq!(Price::from_decimal(value), Err(MoneyError::OutOfRange), "{value}");
    }
    assert_eq!(Quantity::from_decimal(over), Err(MoneyError::OutOfRange));
    assert_eq!(Size::from_decimal(over), Err(MoneyError::OutOfRange));
    assert_eq!(Size::from_decimal(dec("-1")), Err(MoneyError::OutOfRange));
    for value in [Decimal::ZERO, dec("-1")] {
        assert_eq!(
            Quantity::from_decimal(value),
            Err(MoneyError::NonPositiveQuantity)
        );
    }
    assert_eq!(
        Quantity::try_from(Size::ZERO),
        Err(MoneyError::NonPositiveQuantity)
    );
    assert_eq!(Notional::from_decimal(Decimal::MAX), Err(MoneyError::OutOfRange));
}

/// The same in debug and release: the operations are checked, not left to the build profile.
#[test]
fn overflow_is_an_error() {
    assert_eq!(price(MAX).checked_add(price(1)), Err(MoneyError::Overflow));
    // One below the symmetric range still fits an `i64`, and is refused all the same.
    assert_eq!(price(-MAX).checked_sub(price(1)), Err(MoneyError::Overflow));
    assert_eq!(price(-MAX).checked_sub(price(2)), Err(MoneyError::Overflow));
    assert_eq!(quantity(MAX).checked_add(quantity(1)), Err(MoneyError::Overflow));
    let full = Size::from(quantity(MAX));
    assert_eq!(
        full.checked_add(Size::from(quantity(1))),
        Err(MoneyError::Overflow)
    );
}

#[test]
fn a_sum_of_notionals_is_checked() {
    for sign in [MAX, -MAX] {
        let largest = notional(price(sign), quantity(MAX));
        let twice = largest.checked_add(largest).expect("two of the largest fit");
        assert_eq!(twice.checked_add(largest), Err(MoneyError::Overflow), "{sign}");
        assert_eq!(
            Notional::ZERO
                .checked_sub(twice)
                .and_then(|n| n.checked_sub(largest)),
            Err(MoneyError::Overflow),
            "{sign}"
        );
    }
    // Too many digits for a `Decimal`, though the value itself is held exactly.
    assert_eq!(
        notional(price(MAX), quantity(MAX)).to_decimal(),
        Err(MoneyError::OutOfRange)
    );
}

#[test]
fn the_public_value_types_have_fixed_widths() {
    assert_eq!(size_of::<Price>(), size_of::<i64>());
    assert_eq!(size_of::<Quantity>(), size_of::<i64>());
    assert_eq!(size_of::<Size>(), size_of::<i64>());
    assert_eq!(size_of::<Notional>(), size_of::<i128>());
}

#[test]
fn instrument_grids_and_values_obey_the_fixed_point_bounds() {
    use money::{Currency, InstrumentSpec, PriceSign, Rounding, TickTable};

    let usd = Currency::new("USD", 2).expect("currency");
    let spec = |tick, lot| InstrumentSpec::new(tick, lot, Decimal::ZERO, usd, PriceSign::Any);
    for (bad, error) in [
        (dec("0.0000000001"), MoneyError::TooPrecise),
        (dec("9223372036.854775808"), MoneyError::OutOfRange),
    ] {
        assert_eq!(spec(bad, Decimal::ONE), Err(error.clone()));
        assert_eq!(spec(Decimal::ONE, bad), Err(error.clone()));
        assert_eq!(TickTable::flat(bad), Err(error.clone()));
        assert_eq!(
            TickTable::new(vec![(Decimal::ZERO, Decimal::ONE), (bad, Decimal::ONE)]),
            Err(error.clone())
        );
        let fine = spec(nano(1), nano(1)).expect("fine grid");
        assert_eq!(fine.price(bad), Err(error.clone()));
        assert_eq!(fine.quantity(bad), Err(error));
    }
    let padded = dec("0.0000000010000000000000000000");
    let fine = spec(padded, padded).expect("trailing zeros are not precision");
    assert_eq!(fine.price(nano(MAX)), Ok(price(MAX)));
    assert_eq!(fine.price(nano(-MAX)), Ok(price(-MAX)));
    assert_eq!(fine.quantity(nano(MAX)), Ok(quantity(MAX)));
    assert_eq!(fine.price(Decimal::ZERO), Ok(price(0)));
    assert_eq!(fine.quantity(Decimal::ZERO), Err(MoneyError::NonPositiveQuantity));
    assert_eq!(fine.round_price(dec("0.0000000006"), Rounding::Up), Ok(price(1)));
    assert_eq!(
        fine.round_price(dec("9223372036.8547758071"), Rounding::Up),
        Err(MoneyError::OutOfRange)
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
        Err(MoneyError::OutOfRange)
    );
    assert_eq!(
        table.round(dec("9223372036.8547758071"), Rounding::Down),
        Ok(nano(MAX))
    );
}

#[test]
fn check_order_rechecks_unvalidated_values_and_compares_the_full_notional() {
    use money::{Currency, InstrumentSpec, PriceSign};

    let usd = Currency::new("USD", 2).expect("currency");
    let coarse =
        InstrumentSpec::new(dec("0.25"), dec("2"), dec("10"), usd, PriceSign::Positive).expect("coarse grid");
    let q = Quantity::from_decimal(dec("2")).expect("quantity");
    for (p, error) in [
        ("-5", MoneyError::NonPositivePrice),
        ("0", MoneyError::NonPositivePrice),
        ("5.1", MoneyError::OffTick),
        ("4.75", MoneyError::BelowMinNotional),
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
        Err(MoneyError::OffLot)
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
                    Err(MoneyError::BelowMinNotional)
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
