use money::MoneyError;

/// Why instrument rules or an amount checked against them are refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstrumentError {
    /// A value cannot be represented or an arithmetic operation failed.
    #[error(transparent)]
    Value(#[from] MoneyError),
    #[error("instrument specification is invalid")]
    InvalidSpec,
    #[error("price is not on the tick grid")]
    OffTick,
    #[error("quantity is not on the lot grid")]
    OffLot,
    #[error("price must be positive for this instrument")]
    NonPositivePrice,
    #[error("order notional is below the instrument minimum")]
    BelowMinNotional,
    #[error("tick table must start at 0 with increasing edges and positive increments, at most 64 steps")]
    InvalidTickTable,
}
