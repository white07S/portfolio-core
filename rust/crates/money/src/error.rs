use crate::Currency;

/// Every way a money value can be refused. Infrastructure failures never appear here.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MoneyError {
    #[error("arithmetic overflow")]
    Overflow,
    #[error("rounding step must be positive")]
    InvalidStep,
    #[error("result would need rounding; refused")]
    Inexact,
    #[error("value has more decimal places than the type holds")]
    TooPrecise,
    #[error("value is outside the type's range")]
    OutOfRange,
    #[error("quantity must be positive")]
    NonPositiveQuantity,
    #[error("currency mismatch: {} vs {}", left.code(), right.code())]
    CurrencyMismatch { left: Currency, right: Currency },
    #[error("invalid currency: a code of 1 to 8 upper-case letters or digits, and a scale of at most 18")]
    InvalidCurrency,
    #[error("amount cannot be held at its currency's scale")]
    Unrepresentable,
}
