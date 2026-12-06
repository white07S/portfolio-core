//! Price, quantity and money as distinct types. Scale comes from the instrument or the
//! currency, never from a global constant. Representation: `rust_decimal::Decimal`, exact:
//! a result that would need rounding is refused, except at the named rounding sites
//! (`Price::round_to_tick`, `TickTable::round`, `Money::settle`), which take a [`Rounding`].

use std::cmp::Ordering;
use std::fmt;

use rust_decimal::Decimal;

use crate::MoneyError;

/// Multiplies without rounding. `Decimal::checked_mul` reports overflow only: a product that
/// needs more than ~28 digits comes back rounded. An unrounded product has scale
/// `a.scale() + b.scale()`, so a smaller scale means digits were dropped; that is refused.
pub(crate) fn exact_mul(a: Decimal, b: Decimal) -> Result<Decimal, MoneyError> {
    if a.is_zero() || b.is_zero() {
        return Ok(Decimal::ZERO);
    }
    let product = a.checked_mul(b).ok_or(MoneyError::Overflow)?;
    let want = a.scale().checked_add(b.scale()).ok_or(MoneyError::Overflow)?;
    if product.scale() != want {
        return Err(MoneyError::Inexact);
    }
    Ok(product)
}

/// Adds without rounding. `Decimal::checked_add` lowers the scale and rounds when the aligned
/// sum does not fit; a sum below the larger operand scale is refused.
pub(crate) fn exact_add(a: Decimal, b: Decimal) -> Result<Decimal, MoneyError> {
    if a.is_zero() {
        return Ok(b);
    }
    if b.is_zero() {
        return Ok(a);
    }
    let sum = a.checked_add(b).ok_or(MoneyError::Overflow)?;
    if sum.scale() < a.scale().max(b.scale()) {
        return Err(MoneyError::Inexact);
    }
    Ok(sum)
}

pub(crate) fn exact_sub(a: Decimal, b: Decimal) -> Result<Decimal, MoneyError> {
    exact_add(a, -b)
}

/// How a value is put on a grid: a required argument at every rounding site, so the choice is
/// visible where it is made. `Down` and `Up` are toward negative and positive infinity; the
/// `Half*` modes go to the nearer multiple and say what a tie does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    Down,
    Up,
    TowardZero,
    AwayFromZero,
    HalfEven,
    HalfAwayFromZero,
    HalfTowardZero,
}

/// `raw` on the nearest multiple of `step` (positive) in the direction `mode` names. Exact: it
/// works from the remainder, never from a rounded quotient, and refuses what it cannot do
/// exactly.
pub(crate) fn round_to_step(raw: Decimal, step: Decimal, mode: Rounding) -> Result<Decimal, MoneyError> {
    if step <= Decimal::ZERO {
        return Err(MoneyError::InvalidSpec);
    }
    // `rem` has the sign of `raw` and |rem| < step.
    let rem = raw.checked_rem(step).ok_or(MoneyError::Overflow)?;
    if rem.is_zero() {
        return Ok(raw);
    }
    let toward_zero = exact_sub(raw, rem)?;
    if exact_add(toward_zero, rem)? != raw || !toward_zero.checked_rem(step).is_some_and(|r| r.is_zero()) {
        return Err(MoneyError::Inexact);
    }
    let negative = raw.is_sign_negative();
    let take_away = match mode {
        Rounding::Down => negative,
        Rounding::Up => !negative,
        Rounding::TowardZero => false,
        Rounding::AwayFromZero => true,
        Rounding::HalfEven | Rounding::HalfAwayFromZero | Rounding::HalfTowardZero => {
            match half_step_order(rem.abs(), step)? {
                Ordering::Less => false,
                Ordering::Greater => true,
                Ordering::Equal => match mode {
                    Rounding::HalfAwayFromZero => true,
                    Rounding::HalfTowardZero => false,
                    // the tie goes to the even multiple: away when the one toward zero is odd
                    Rounding::HalfEven
                    | Rounding::Down
                    | Rounding::Up
                    | Rounding::TowardZero
                    | Rounding::AwayFromZero => is_odd_multiple(toward_zero, step)?,
                },
            }
        }
    };
    if !take_away {
        return Ok(toward_zero);
    }
    // only now: the multiple away from zero may lie past the largest decimal
    if negative {
        exact_sub(toward_zero, step)
    } else {
        exact_add(toward_zero, step)
    }
}

/// How `near` (the distance to the multiple toward zero, 0 < near < step) compares with half a
/// step, exactly. Three exact forms of the comparison, each of which fits where another may
/// not: 2·near against step, near against step/2, near against step − near. Refused only when
/// none can be done in 28 digits.
fn half_step_order(near: Decimal, step: Decimal) -> Result<Ordering, MoneyError> {
    match exact_add(near, near) {
        Ok(twice) => return Ok(twice.cmp(&step)),
        // more than the largest decimal: certainly more than step
        Err(MoneyError::Overflow) => return Ok(Ordering::Greater),
        Err(_) => {}
    }
    if let Ok(half) = exact_mul(step, Decimal::new(5, 1)) {
        return Ok(near.cmp(&half));
    }
    let far = exact_sub(step, near)?;
    Ok(near.cmp(&far))
}

/// Whether `multiple` (an exact multiple of `step`) is an odd number of steps: its remainder by
/// two steps, exact, never a rounded quotient.
fn is_odd_multiple(multiple: Decimal, step: Decimal) -> Result<bool, MoneyError> {
    match step.checked_add(step) {
        // two steps exceed every decimal, so |multiple| < two steps: zero or one step
        None => Ok(!multiple.is_zero()),
        Some(two) => {
            let rem = multiple.checked_rem(two).ok_or(MoneyError::Overflow)?;
            Ok(!rem.is_zero())
        }
    }
}

/// A currency: its code and the number of decimal places its amounts carry. No list is built
/// in: a program defines the currencies it handles (`Currency::new("USD", 2)`,
/// `Currency::new("JPY", 0)`), and the definition is checked.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Currency {
    code: [u8; Currency::MAX_CODE],
    len: u8,
    scale: u32,
}

impl Currency {
    const MAX_CODE: usize = 8;
    const MAX_SCALE: u32 = 18;

    /// A code of 1 to 8 upper-case ASCII letters or digits, and a scale of at most 18.
    pub fn new(code: &str, scale: u32) -> Result<Self, MoneyError> {
        let bytes = code.as_bytes();
        let valid = !bytes.is_empty()
            && bytes.len() <= Self::MAX_CODE
            && bytes.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && scale <= Self::MAX_SCALE;
        if !valid {
            return Err(MoneyError::InvalidCurrency);
        }
        let mut stored = [0_u8; Self::MAX_CODE];
        for (slot, byte) in stored.iter_mut().zip(bytes) {
            *slot = *byte;
        }
        let len = u8::try_from(bytes.len()).map_err(|_| MoneyError::InvalidCurrency)?;
        Ok(Self {
            code: stored,
            len,
            scale,
        })
    }

    /// The code as given (`"USD"`).
    #[must_use]
    pub fn code(&self) -> &str {
        self.code
            .get(..usize::from(self.len))
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn scale(self) -> u32 {
        self.scale
    }
}

impl fmt::Debug for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Currency({}, {})", self.code(), self.scale)
    }
}

/// Whether an instrument's prices may be zero or negative (some spreads and contracts trade
/// below zero), or must be positive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceSign {
    Positive,
    Any,
}

/// What the venue accepts for one instrument. Built at run time from the venue's instrument
/// data, never hard-coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstrumentSpec {
    tick: Decimal,
    lot: Decimal,
    min_notional: Decimal,
    settlement: Currency,
    sign: PriceSign,
}

impl InstrumentSpec {
    pub fn new(
        tick: Decimal,
        lot: Decimal,
        min_notional: Decimal,
        settlement: Currency,
        sign: PriceSign,
    ) -> Result<Self, MoneyError> {
        if tick <= Decimal::ZERO || lot <= Decimal::ZERO || min_notional < Decimal::ZERO {
            return Err(MoneyError::InvalidSpec);
        }
        // Price x quantity has scale tick + lot; past the maximum no product is exact.
        let scale = tick
            .scale()
            .checked_add(lot.scale())
            .ok_or(MoneyError::InvalidSpec)?;
        if scale > Decimal::MAX_SCALE {
            return Err(MoneyError::InvalidSpec);
        }
        Ok(Self {
            tick,
            lot,
            min_notional,
            settlement,
            sign,
        })
    }

    #[must_use]
    pub fn settlement(&self) -> Currency {
        self.settlement
    }

    /// The last value check before an order leaves. `Price` and `Quantity` do not remember
    /// their spec, so both grids are checked again here, then the notional floor (on the
    /// notional's size, for an instrument that trades below zero).
    pub fn check_order(&self, price: Price, qty: Quantity) -> Result<(), MoneyError> {
        Price::new(price.0, self)?;
        Quantity::new(qty.0, self)?;
        if notional(price, qty)?.abs() < self.min_notional {
            return Err(MoneyError::BelowMinNotional);
        }
        Ok(())
    }

    fn check_sign(&self, price: Decimal) -> Result<(), MoneyError> {
        match self.sign {
            PriceSign::Positive if price <= Decimal::ZERO => Err(MoneyError::NonPositivePrice),
            PriceSign::Positive | PriceSign::Any => Ok(()),
        }
    }
}

/// A price on the instrument tick grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Price(Decimal);

impl Price {
    /// Accepts only a value already on the grid; an off-grid number is a bug or a venue
    /// surprise and the caller must see it.
    pub fn new(raw: Decimal, spec: &InstrumentSpec) -> Result<Self, MoneyError> {
        spec.check_sign(raw)?;
        let rem = raw.checked_rem(spec.tick).ok_or(MoneyError::Overflow)?;
        if !rem.is_zero() {
            return Err(MoneyError::OffTick);
        }
        Ok(Self(raw))
    }

    /// The only way onto the grid. The mode is required: a passive buy rounds `Down`, a
    /// passive sell `Up`.
    pub fn round_to_tick(raw: Decimal, spec: &InstrumentSpec, mode: Rounding) -> Result<Self, MoneyError> {
        let price = round_to_step(raw, spec.tick, mode)?;
        spec.check_sign(price)?;
        Ok(Self(price))
    }

    #[must_use]
    pub fn value(self) -> Decimal {
        self.0
    }
}

/// A strictly positive amount on the instrument lot grid (for example whole shares).
/// Direction is not stored here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Quantity(Decimal);

impl Quantity {
    pub fn new(raw: Decimal, spec: &InstrumentSpec) -> Result<Self, MoneyError> {
        if raw <= Decimal::ZERO {
            return Err(MoneyError::NonPositiveQuantity);
        }
        let rem = raw.checked_rem(spec.lot).ok_or(MoneyError::Overflow)?;
        if !rem.is_zero() {
            return Err(MoneyError::OffLot);
        }
        Ok(Self(raw))
    }

    #[must_use]
    pub fn value(self) -> Decimal {
        self.0
    }
}

/// Price times quantity, exact or refused. Not `Money` yet: it becomes money only at
/// [`Money::settle`], with a named rounding mode.
pub fn notional(price: Price, qty: Quantity) -> Result<Decimal, MoneyError> {
    exact_mul(price.0, qty.0)
}

/// An amount at its currency's scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Money {
    amount: Decimal,
    currency: Currency,
}

impl Money {
    /// The settlement boundary: the single place an unrounded total becomes currency, at the
    /// currency's scale (10 reads 10.00 in a 2-place currency), or refused.
    pub fn settle(unrounded: Decimal, currency: Currency, mode: Rounding) -> Result<Self, MoneyError> {
        let step = Decimal::new(1, currency.scale);
        let mut amount = round_to_step(unrounded, step, mode)?;
        amount.rescale(currency.scale);
        if amount.scale() != currency.scale {
            return Err(MoneyError::Unrepresentable);
        }
        Ok(Self { amount, currency })
    }

    pub fn checked_add(self, other: Money) -> Result<Money, MoneyError> {
        self.same_currency(other)?;
        Ok(Money {
            amount: exact_add(self.amount, other.amount)?,
            currency: self.currency,
        })
    }

    pub fn checked_sub(self, other: Money) -> Result<Money, MoneyError> {
        self.same_currency(other)?;
        Ok(Money {
            amount: exact_sub(self.amount, other.amount)?,
            currency: self.currency,
        })
    }

    fn same_currency(self, other: Money) -> Result<(), MoneyError> {
        if self.currency == other.currency {
            Ok(())
        } else {
            Err(MoneyError::CurrencyMismatch {
                left: self.currency,
                right: other.currency,
            })
        }
    }

    #[must_use]
    pub fn amount(self) -> Decimal {
        self.amount
    }

    #[must_use]
    pub fn currency(self) -> Currency {
        self.currency
    }
}

#[cfg(test)]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "test generators and reference models use plain integer arithmetic on small, bounded values"
)]
mod tests {
    use super::*;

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
    fn grids_are_enforced_and_rounding_names_its_direction() {
        let spec = spec("0.004", "1", PriceSign::Positive);
        assert_eq!(
            Price::new(dec("42.0040"), &spec).map(Price::value),
            Ok(dec("42.0040"))
        );
        assert_eq!(Price::new(dec("42.0050"), &spec), Err(MoneyError::OffTick));
        let down = Price::round_to_tick(dec("42.0079"), &spec, Rounding::Down);
        let up = Price::round_to_tick(dec("42.0041"), &spec, Rounding::Up);
        assert_eq!(down.map(Price::value), Ok(dec("42.0040")));
        assert_eq!(up.map(Price::value), Ok(dec("42.0080")));
        assert_eq!(Price::new(dec("0"), &spec), Err(MoneyError::NonPositivePrice));
        assert_eq!(
            Price::new(dec("-0.004"), &spec),
            Err(MoneyError::NonPositivePrice)
        );
        assert_eq!(
            Price::round_to_tick(dec("0.001"), &spec, Rounding::Down),
            Err(MoneyError::NonPositivePrice)
        );
        assert_eq!(Quantity::new(dec("1.5"), &spec), Err(MoneyError::OffLot));
        assert_eq!(
            Quantity::new(dec("0"), &spec),
            Err(MoneyError::NonPositiveQuantity)
        );
    }

    /// Just below a grid point with many digits: a rounded quotient would land on the point
    /// above; the remainder does not.
    #[test]
    fn rounding_down_never_lands_above() {
        let spec = spec("2", "0", PriceSign::Positive);
        let p = Price::round_to_tick(dec("3.9999999999999999999999999999"), &spec, Rounding::Down);
        assert_eq!(p.map(Price::value), Ok(dec("2")));
        let p = Price::round_to_tick(dec("2.0000000000000000000000000001"), &spec, Rounding::Up);
        assert_eq!(p.map(Price::value), Ok(dec("4")));
    }

    /// At the edges of the decimal range: the tie's parity, an unused neighbour past the
    /// largest decimal, and a remainder whose double would not fit.
    #[test]
    fn rounding_at_the_edges_of_the_range() {
        let two = dec("2");
        assert_eq!(
            round_to_step(dec("40000000000000000000000000003"), two, Rounding::HalfEven),
            Ok(dec("40000000000000000000000000004"))
        );
        assert_eq!(
            round_to_step(dec("-40000000000000000000000000003"), two, Rounding::HalfEven),
            Ok(dec("-40000000000000000000000000004"))
        );
        assert_eq!(
            round_to_step(Decimal::MAX, two, Rounding::Down),
            Ok(dec("79228162514264337593543950334"))
        );
        assert_eq!(
            round_to_step(Decimal::MIN, two, Rounding::Up),
            Ok(dec("-79228162514264337593543950334"))
        );
        assert_eq!(
            round_to_step(Decimal::MAX, two, Rounding::Up),
            Err(MoneyError::Overflow)
        );
        // a tiny remainder against a huge step: nearest is zero, whatever the sign
        for raw in ["0.1", "-0.1"] {
            for mode in [
                Rounding::HalfEven,
                Rounding::HalfAwayFromZero,
                Rounding::HalfTowardZero,
            ] {
                assert_eq!(
                    round_to_step(dec(raw), Decimal::MAX, mode).map(|d| d.is_zero()),
                    Ok(true),
                    "{raw} {mode:?}"
                );
            }
        }
        for raw in [
            "0.0000000000000000000000000001",
            "-0.0000000000000000000000000001",
        ] {
            assert_eq!(
                round_to_step(dec(raw), dec("10"), Rounding::HalfEven).map(|d| d.is_zero()),
                Ok(true),
                "{raw}"
            );
        }
        let big = dec("70000000000000000000000000000");
        for mode in [
            Rounding::HalfEven,
            Rounding::HalfAwayFromZero,
            Rounding::HalfTowardZero,
        ] {
            assert_eq!(
                round_to_step(dec("60000000000000000000000000000"), big, mode),
                Ok(big),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn every_mode_on_both_sides_of_zero() {
        let s = dec("0.5");
        let cases: [(&str, Rounding, &str); 20] = [
            ("1.2", Rounding::Down, "1.0"),
            ("1.2", Rounding::Up, "1.5"),
            ("-1.2", Rounding::Down, "-1.5"),
            ("-1.2", Rounding::Up, "-1.0"),
            ("-1.2", Rounding::TowardZero, "-1.0"),
            ("-1.2", Rounding::AwayFromZero, "-1.5"),
            ("1.2", Rounding::HalfEven, "1.0"),
            ("1.3", Rounding::HalfEven, "1.5"),
            ("1.25", Rounding::HalfEven, "1.0"),
            ("1.75", Rounding::HalfEven, "2.0"),
            ("-1.25", Rounding::HalfEven, "-1.0"),
            ("-1.75", Rounding::HalfEven, "-2.0"),
            ("1.25", Rounding::HalfAwayFromZero, "1.5"),
            ("-1.25", Rounding::HalfAwayFromZero, "-1.5"),
            ("1.25", Rounding::HalfTowardZero, "1.0"),
            ("-1.25", Rounding::HalfTowardZero, "-1.0"),
            ("1.5", Rounding::Up, "1.5"),
            ("-0.2", Rounding::TowardZero, "0.0"),
            ("1.2", Rounding::TowardZero, "1.0"),
            ("1.2", Rounding::AwayFromZero, "1.5"),
        ];
        for (raw, mode, want) in cases {
            assert_eq!(round_to_step(dec(raw), s, mode), Ok(dec(want)), "{raw} {mode:?}");
        }
    }

    #[test]
    fn instruments_that_trade_below_zero() {
        let spec = spec("0.25", "10", PriceSign::Any);
        let p = Price::new(dec("-3.50"), &spec).expect("negative price on grid");
        let q = Quantity::new(dec("4"), &spec).expect("lot");
        assert_eq!(notional(p, q), Ok(dec("-14.00")));
        assert_eq!(spec.check_order(p, q), Ok(()), "the floor applies to the size");
        let small = Price::new(dec("-0.25"), &spec).expect("on grid");
        assert_eq!(spec.check_order(small, q), Err(MoneyError::BelowMinNotional));
        assert_eq!(
            Price::round_to_tick(dec("-3.6"), &spec, Rounding::Down).map(Price::value),
            Ok(dec("-3.75"))
        );
    }

    #[test]
    fn currencies_are_defined_by_the_program_and_checked() {
        let jpy = Currency::new("JPY", 0).expect("JPY");
        let kwd = Currency::new("KWD", 3).expect("KWD");
        assert_eq!(
            Money::settle(dec("1500.4"), jpy, Rounding::HalfEven).map(Money::amount),
            Ok(dec("1500"))
        );
        assert_eq!(
            Money::settle(dec("1.2345"), kwd, Rounding::Down).map(Money::amount),
            Ok(dec("1.234"))
        );
        for (code, scale) in [("", 2), ("usd", 2), ("TOOLONGCODE", 2), ("U-D", 2), ("USD", 19)] {
            assert_eq!(
                Currency::new(code, scale),
                Err(MoneyError::InvalidCurrency),
                "{code} {scale}"
            );
        }
        assert_eq!(format!("{jpy:?}"), "Currency(JPY, 0)");
    }

    #[test]
    fn money_refuses_mixed_currencies_and_settles_once() {
        let usd_money = Money::settle(dec("10.005"), usd(), Rounding::HalfEven).expect("settle");
        assert_eq!(usd_money.amount(), dec("10.00"));
        let pln = Money::settle(
            dec("1"),
            Currency::new("PLN", 2).expect("PLN"),
            Rounding::HalfEven,
        )
        .expect("settle");
        assert!(matches!(
            usd_money.checked_add(pln),
            Err(MoneyError::CurrencyMismatch { .. })
        ));
        assert_eq!(
            usd_money.checked_sub(usd_money).map(Money::amount),
            Ok(dec("0.00"))
        );
    }

    /// Three fills of 0.005, one mode: rounding the total once gives 0.02, rounding each fill
    /// gives 0.03. Totals stay unrounded until settlement.
    #[test]
    fn rounding_once_differs_from_rounding_each() {
        let fill = dec("0.005");
        let total = exact_add(exact_add(fill, fill).expect("sum"), fill).expect("sum");
        let once = Money::settle(total, usd(), Rounding::HalfAwayFromZero).expect("settle");
        assert_eq!(once.amount(), dec("0.02"));
        let each = Money::settle(fill, usd(), Rounding::HalfAwayFromZero).expect("settle");
        let summed = each
            .checked_add(each)
            .and_then(|m| m.checked_add(each))
            .expect("sum");
        assert_eq!(summed.amount(), dec("0.03"));
    }

    #[test]
    fn settle_pads_to_the_scale_or_refuses() {
        let ten = Money::settle(dec("10"), usd(), Rounding::HalfEven).expect("settle");
        assert_eq!(ten.amount().scale(), 2);
        assert_eq!(
            Money::settle(Decimal::MAX, usd(), Rounding::HalfEven),
            Err(MoneyError::Unrepresentable)
        );
    }

    #[test]
    fn check_order_refuses_a_price_from_another_spec() {
        let fine = spec("0.004", "1", PriceSign::Positive);
        let coarse = spec("1", "0", PriceSign::Positive);
        let price = Price::new(dec("42.008"), &fine).expect("on grid");
        let qty = Quantity::new(dec("1"), &fine).expect("lot");
        assert_eq!(coarse.check_order(price, qty), Err(MoneyError::OffTick));
    }

    #[test]
    fn notional_floor_is_checked() {
        let spec = spec("0.01", "100", PriceSign::Positive);
        let price = Price::new(dec("42.13"), &spec).expect("on grid");
        let one = Quantity::new(dec("1"), &spec).expect("lot");
        let six = Quantity::new(dec("6"), &spec).expect("lot");
        assert_eq!(spec.check_order(price, one), Err(MoneyError::BelowMinNotional));
        assert_eq!(spec.check_order(price, six), Ok(()));
    }

    /// Deterministic generator; no dependency for a seeded check.
    fn generator(mut seed: u64) -> impl FnMut() -> u64 {
        move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 11
        }
    }

    const MANTISSA_LIMIT: i128 = 1 << 96;

    /// Reference model: the product of the integer mantissas. The helper must return exactly
    /// that whenever it fits, and never anything else.
    #[test]
    fn exact_mul_returns_the_integer_product_or_refuses() {
        let mut next = generator(0x5EED_0002);
        let (mut exact, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let a_bits = u32::try_from(next() % 53).expect("small") + 1;
            let b_bits = u32::try_from(next() % 53).expect("small") + 1;
            let a_mantissa = i128::from(next() % (1 << a_bits)) + 1;
            let b_mantissa = i128::from(next() % (1 << b_bits)) + 1;
            let a_scale = u32::try_from(next() % 19).expect("small");
            let b_scale = u32::try_from(next() % 19).expect("small");
            let a = Decimal::from_i128_with_scale(a_mantissa, a_scale);
            let b = Decimal::from_i128_with_scale(b_mantissa, b_scale);
            let want = a_mantissa * b_mantissa;
            let fits = want < MANTISSA_LIMIT && a_scale + b_scale <= Decimal::MAX_SCALE;
            match exact_mul(a, b) {
                Ok(got) => {
                    assert!(fits, "{a} * {b} returned {got}");
                    assert_eq!(got.mantissa(), want, "{a} * {b}");
                    exact += 1;
                }
                Err(error) => {
                    assert!(!fits, "{a} * {b} refused with {error}");
                    refused += 1;
                }
            }
        }
        assert!(
            exact > 1_000 && refused > 1_000,
            "{exact} exact, {refused} refused"
        );
    }

    /// Reference model for rounding: on integers brought to one scale, the multiple of the step
    /// each mode names. Every mode, both signs, ties included (the generator makes them).
    #[test]
    fn round_to_step_follows_the_integer_model() {
        let modes = [
            Rounding::Down,
            Rounding::Up,
            Rounding::TowardZero,
            Rounding::AwayFromZero,
            Rounding::HalfEven,
            Rounding::HalfAwayFromZero,
            Rounding::HalfTowardZero,
        ];
        let model = |r: i128, s: i128, mode: Rounding| -> i128 {
            let tz = r / s * s; // toward zero (Rust division truncates)
            if tz == r {
                return r;
            }
            let away = if r < 0 { tz - s } else { tz + s };
            let (down, up) = if r < 0 { (away, tz) } else { (tz, away) };
            let near = (r - tz).abs();
            let far = s - near;
            match mode {
                Rounding::Down => down,
                Rounding::Up => up,
                Rounding::TowardZero => tz,
                Rounding::AwayFromZero => away,
                Rounding::HalfEven | Rounding::HalfAwayFromZero | Rounding::HalfTowardZero => {
                    match near.cmp(&far) {
                        Ordering::Less => tz,
                        Ordering::Greater => away,
                        Ordering::Equal => match mode {
                            Rounding::HalfAwayFromZero => away,
                            Rounding::HalfTowardZero => tz,
                            Rounding::HalfEven
                            | Rounding::Down
                            | Rounding::Up
                            | Rounding::TowardZero
                            | Rounding::AwayFromZero => {
                                if (tz / s) % 2 == 0 {
                                    tz
                                } else {
                                    away
                                }
                            }
                        },
                    }
                }
            }
        };
        let mut next = generator(0x5EED_0004);
        let mut ties = 0;
        for _ in 0..20_000 {
            let s_m = i128::from(next() % 1_000) + 1;
            let s_s = u32::try_from(next() % 6).expect("small");
            // often an exact tie: k steps plus a half step, at the step's own scale
            let tie = next().is_multiple_of(3) && s_m % 2 == 0;
            let r_s = if tie {
                s_s
            } else {
                u32::try_from(next() % 6).expect("small")
            };
            let r_m = if tie {
                ties += 1;
                i128::from(next() % 10_000) * s_m + s_m / 2
            } else {
                i128::from(next() % 10_000_000)
            };
            let r_m = if next().is_multiple_of(2) { -r_m } else { r_m };
            let c = r_s.max(s_s);
            let big_r = r_m * 10_i128.pow(c - r_s);
            let big_s = s_m * 10_i128.pow(c - s_s);
            let raw = Decimal::from_i128_with_scale(r_m, r_s);
            let step = Decimal::from_i128_with_scale(s_m, s_s);
            for mode in modes {
                let want = Decimal::from_i128_with_scale(model(big_r, big_s, mode), c);
                assert_eq!(
                    round_to_step(raw, step, mode),
                    Ok(want),
                    "{raw} to {step} {mode:?}"
                );
            }
        }
        assert!(ties > 1_000, "{ties} ties");
    }

    /// Reference model for addition and subtraction: the integer sum of the mantissas brought to
    /// the larger scale. Exact whenever it fits in 96 bits; refused otherwise; never different.
    #[test]
    fn exact_add_and_sub_follow_the_integer_model() {
        let mut next = generator(0x5EED_0003);
        let (mut exact, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let a_bits = u32::try_from(next() % 64).expect("small") + 1;
            let b_bits = u32::try_from(next() % 64).expect("small") + 1;
            let a_m = i128::from(next() % (1 << a_bits.min(62)));
            let b_m = i128::from(next() % (1 << b_bits.min(62)));
            let (a_s, b_s) = (
                u32::try_from(next() % 29).expect("small"),
                u32::try_from(next() % 29).expect("small"),
            );
            let negate = next().is_multiple_of(2);
            let a = Decimal::from_i128_with_scale(a_m, a_s);
            let b = Decimal::from_i128_with_scale(if negate { -b_m } else { b_m }, b_s);
            let scale = a_s.max(b_s);
            let widen = |m: i128, s: u32| m.checked_mul(10_i128.checked_pow(scale - s)?);
            let want = widen(a_m, a_s)
                .zip(widen(if negate { -b_m } else { b_m }, b_s))
                .and_then(|(x, y)| x.checked_add(y));
            let fits = want.is_some_and(|w| w.unsigned_abs() < (1_u128 << 96));
            match exact_add(a, b) {
                Ok(got) => {
                    assert!(fits || a.is_zero() || b.is_zero(), "{a} + {b} returned {got}");
                    // (a zero operand returns the other as it is, which the model need not hold)
                    if let Some(w) = want.filter(|_| fits) {
                        assert_eq!(got, Decimal::from_i128_with_scale(w, scale), "{a} + {b}");
                    }
                    if let Ok(back) = exact_sub(got, b) {
                        assert_eq!(back, a, "({a} + {b}) - {b}");
                    }
                    exact += 1;
                }
                Err(_) => {
                    assert!(!fits, "{a} + {b} refused though it fits");
                    refused += 1;
                }
            }
        }
        assert!(exact > 1_000 && refused > 100, "{exact} exact, {refused} refused");
        // Cancellation, which the generator rarely reaches: exact, at the larger scale.
        for (a, b) in [
            ("1.25", "-1.25"),
            ("79228162514264337593543950335", "-79228162514264337593543950335"),
            ("0.001", "-0.0010"),
        ] {
            assert_eq!(
                exact_add(dec(a), dec(b)).map(|d| d.is_zero()),
                Ok(true),
                "{a} + {b}"
            );
        }
    }
}
