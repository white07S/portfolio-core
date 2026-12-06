//! Checked decimal operations that refuse implicit rounding.

use crate::MoneyError;
use rust_decimal::Decimal;

/// Multiplies without rounding. `Decimal::checked_mul` reports overflow only: a product that
/// needs more than ~28 digits comes back rounded. An unrounded product has scale
/// `a.scale() + b.scale()`, so a smaller scale means digits were dropped; that is refused.
pub fn exact_mul(a: Decimal, b: Decimal) -> Result<Decimal, MoneyError> {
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
pub fn exact_add(a: Decimal, b: Decimal) -> Result<Decimal, MoneyError> {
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

/// Subtracts without rounding, or returns an overflow/inexact error.
pub fn exact_sub(a: Decimal, b: Decimal) -> Result<Decimal, MoneyError> {
    exact_add(a, -b)
}
