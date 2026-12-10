//! Fixed-point values for the order path: [`Price`], [`Quantity`] and [`Size`] are 64-bit counts
//! of 10⁻⁹, [`Notional`] a 128-bit count of 10⁻¹⁸. One scale for every instrument, so two values
//! compare and add without looking anything up.
//!
//! Nothing here rounds: a conversion is lossless or refused, and arithmetic is checked in every
//! build profile. The venue's tick and lot grids are not checked by these types.

use rust_decimal::Decimal;

use crate::MoneyError;

const PLACES: u32 = 9;
const NOTIONAL_PLACES: u32 = 18;

/// `value` as a count of 10^-`places`, or refused.
fn count_of(value: Decimal, places: u32) -> Result<i128, MoneyError> {
    // Trailing zeros are not precision: 1.0000000000 is 1.
    let value = value.normalize();
    let shift = places.checked_sub(value.scale()).ok_or(MoneyError::TooPrecise)?;
    10_i128
        .checked_pow(shift)
        .and_then(|factor| value.mantissa().checked_mul(factor))
        .ok_or(MoneyError::OutOfRange)
}

/// `value` as a 64-bit count of 10⁻⁹ within ±`i64::MAX`.
fn short_count(value: Decimal) -> Result<i64, MoneyError> {
    i64::try_from(count_of(value, PLACES)?)
        .ok()
        .filter(|count| *count != i64::MIN)
        .ok_or(MoneyError::OutOfRange)
}

fn short_decimal(count: i64) -> Decimal {
    Decimal::new(count, PLACES).normalize()
}

/// A price; zero and negative values are allowed (whether an instrument allows them is its
/// rule). The range is symmetric: ±9 223 372 036.854775807.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Price(i64);

impl Price {
    pub fn from_decimal(value: Decimal) -> Result<Self, MoneyError> {
        short_count(value).map(Self)
    }

    /// Exact, without trailing zeros.
    #[must_use]
    pub fn to_decimal(self) -> Decimal {
        short_decimal(self.0)
    }

    pub fn checked_add(self, other: Self) -> Result<Self, MoneyError> {
        Self::in_range(self.0.checked_add(other.0))
    }

    pub fn checked_sub(self, other: Self) -> Result<Self, MoneyError> {
        Self::in_range(self.0.checked_sub(other.0))
    }

    fn in_range(count: Option<i64>) -> Result<Self, MoneyError> {
        count
            .filter(|count| *count != i64::MIN)
            .map(Self)
            .ok_or(MoneyError::Overflow)
    }
}

/// An order or fill amount, always above zero, up to 9 223 372 036.854775807. Direction is not
/// stored here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Quantity(i64);

impl Quantity {
    pub fn from_decimal(value: Decimal) -> Result<Self, MoneyError> {
        Self::positive(short_count(value)?)
    }

    /// Exact, without trailing zeros.
    #[must_use]
    pub fn to_decimal(self) -> Decimal {
        short_decimal(self.0)
    }

    pub fn checked_add(self, other: Self) -> Result<Self, MoneyError> {
        self.0.checked_add(other.0).map(Self).ok_or(MoneyError::Overflow)
    }

    /// Refused unless something is left; use [`Size`] where nothing left is a valid answer.
    pub fn checked_sub(self, other: Self) -> Result<Self, MoneyError> {
        Self::positive(self.0.checked_sub(other.0).ok_or(MoneyError::Overflow)?)
    }

    fn positive(count: i64) -> Result<Self, MoneyError> {
        if count > 0 {
            Ok(Self(count))
        } else {
            Err(MoneyError::NonPositiveQuantity)
        }
    }
}

/// A total or a displayed amount: zero or above, up to the maximum of [`Quantity`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Size(i64);

impl Size {
    pub const ZERO: Self = Self(0);

    pub fn from_decimal(value: Decimal) -> Result<Self, MoneyError> {
        Self::non_negative(short_count(value)?)
    }

    /// Exact, without trailing zeros.
    #[must_use]
    pub fn to_decimal(self) -> Decimal {
        short_decimal(self.0)
    }

    pub fn checked_add(self, other: Self) -> Result<Self, MoneyError> {
        self.0.checked_add(other.0).map(Self).ok_or(MoneyError::Overflow)
    }

    /// Refused with `OutOfRange` when `other` is the larger.
    pub fn checked_sub(self, other: Self) -> Result<Self, MoneyError> {
        Self::non_negative(self.0.checked_sub(other.0).ok_or(MoneyError::Overflow)?)
    }

    fn non_negative(count: i64) -> Result<Self, MoneyError> {
        if count >= 0 {
            Ok(Self(count))
        } else {
            Err(MoneyError::OutOfRange)
        }
    }
}

impl From<Quantity> for Size {
    fn from(quantity: Quantity) -> Self {
        Self(quantity.0)
    }
}

impl TryFrom<Size> for Quantity {
    type Error = MoneyError;

    fn try_from(size: Size) -> Result<Self, MoneyError> {
        Self::positive(size.0)
    }
}

/// Price times quantity, or a sum of such products: about ±1.7 × 10²⁰.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Notional(i128);

impl Notional {
    pub const ZERO: Self = Self(0);

    pub fn from_decimal(value: Decimal) -> Result<Self, MoneyError> {
        count_of(value, NOTIONAL_PLACES).map(Self)
    }

    /// The notional as a whole number of 10⁻¹⁸ units, which every value has and a `Decimal`
    /// may not. For saved state.
    #[must_use]
    pub const fn to_units(self) -> i128 {
        self.0
    }

    /// The notional of [`Self::to_units`].
    #[must_use]
    pub const fn from_units(units: i128) -> Self {
        Self(units)
    }

    /// Trailing zeros are dropped first; refused with `OutOfRange` if the remaining digits do
    /// not fit a `Decimal`.
    pub fn to_decimal(self) -> Result<Decimal, MoneyError> {
        let (mut count, mut scale) = (self.0, NOTIONAL_PLACES);
        while scale > 0 && count.checked_rem(10) == Some(0) {
            count = count.checked_div(10).ok_or(MoneyError::Overflow)?;
            scale = scale.checked_sub(1).ok_or(MoneyError::Overflow)?;
        }
        Decimal::try_from_i128_with_scale(count, scale).map_err(|_| MoneyError::OutOfRange)
    }

    pub fn checked_add(self, other: Self) -> Result<Self, MoneyError> {
        self.0.checked_add(other.0).map(Self).ok_or(MoneyError::Overflow)
    }

    pub fn checked_sub(self, other: Self) -> Result<Self, MoneyError> {
        self.0.checked_sub(other.0).map(Self).ok_or(MoneyError::Overflow)
    }

    /// Whether the magnitude is strictly below `minimum`, without converting the full
    /// notional to `Decimal`. Zero and negative minima always return false.
    #[must_use]
    pub fn abs_below(self, minimum: Decimal) -> bool {
        const SCALE: i128 = 1_000_000_000_000_000_000;
        // Splitting first bounds each part below 96 bits and makes abs safe, even for i128::MIN.
        let whole = Decimal::from_i128_with_scale((self.0 / SCALE).abs(), 0);
        let fraction = Decimal::from_i128_with_scale((self.0 % SCALE).abs(), NOTIONAL_PLACES);
        match whole.cmp(&minimum.trunc()) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => fraction < minimum.fract(),
        }
    }
}

/// Price times quantity, exact. It cannot fail: the product of any two 64-bit counts fits in
/// 128 bits.
#[must_use]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "the product of two i64 values always fits an i128"
)]
pub fn notional(price: Price, quantity: Quantity) -> Notional {
    Notional(i128::from(price.0) * i128::from(quantity.0))
}
