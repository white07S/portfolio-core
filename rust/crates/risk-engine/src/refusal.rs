/// Why an operation changed nothing. Match the variant or [`Refusal::code`]; never the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("a reservation for this order exists")]
    DuplicateReservation,
    #[error("no reservation for this order")]
    UnknownReservation,
    #[error("the reservation table is full")]
    ReservationsFull,
    #[error("the table of booked totals is full")]
    PositionsFull,
    #[error("a window holds as many unexpired admissions as it can")]
    UsageFull,
    #[error("a modification of this order is already unresolved")]
    ModifyPending,
    #[error("no modification of this order is unresolved")]
    NoModifyPending,
    #[error("an admission is older than one already recorded")]
    TimeRegression,
    #[error("no window is configured for this scope")]
    UnknownWindow,
    #[error("the window asked for is longer than the scope retains")]
    WindowTooLong,
    #[error("an amount does not fit its type")]
    Arithmetic,
    #[error("the view has no book for the order's account")]
    UnknownBook,
    #[error("the reservation generations are exhausted")]
    GenerationExhausted,
}

impl Refusal {
    /// A name that stays the same across releases.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::DuplicateReservation => "duplicate_reservation",
            Self::UnknownReservation => "unknown_reservation",
            Self::ReservationsFull => "reservations_full",
            Self::PositionsFull => "positions_full",
            Self::UsageFull => "usage_full",
            Self::ModifyPending => "modify_pending",
            Self::NoModifyPending => "no_modify_pending",
            Self::TimeRegression => "time_regression",
            Self::UnknownWindow => "unknown_window",
            Self::WindowTooLong => "window_too_long",
            Self::Arithmetic => "arithmetic",
            Self::UnknownBook => "unknown_book",
            Self::GenerationExhausted => "generation_exhausted",
        }
    }
}

impl From<money::MoneyError> for Refusal {
    fn from(_: money::MoneyError) -> Self {
        Self::Arithmetic
    }
}
