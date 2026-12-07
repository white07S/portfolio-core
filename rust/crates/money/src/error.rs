use crate::Currency;

/// Every way a money value can be refused. Infrastructure failures never appear here.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MoneyError {
    #[error("arithmetic overflow")]
    Overflow,
    #[error("result would need rounding; refused")]
    Inexact,
    #[error("value has more decimal places than the type holds")]
    TooPrecise,
    #[error("value is outside the type's range")]
    OutOfRange,
    #[error("instrument specification is invalid")]
    InvalidSpec,
    #[error("price is not on the tick grid")]
    OffTick,
    #[error("quantity is not on the lot grid")]
    OffLot,
    #[error("price must be positive for this instrument")]
    NonPositivePrice,
    #[error("quantity must be positive")]
    NonPositiveQuantity,
    #[error("order notional is below the instrument minimum")]
    BelowMinNotional,
    #[error("currency mismatch: {} vs {}", left.code(), right.code())]
    CurrencyMismatch { left: Currency, right: Currency },
    #[error("invalid currency: a code of 1 to 8 upper-case letters or digits, and a scale of at most 18")]
    InvalidCurrency,
    #[error("amount cannot be held at its currency's scale")]
    Unrepresentable,
    #[error("tick table must start at 0 with increasing edges and positive increments, at most 64 steps")]
    InvalidTickTable,
}
