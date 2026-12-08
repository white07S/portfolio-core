//! Fixed-size turn errors: a closed code, the scope it concerns and the ids to correlate it.

use ids::{ClientOrderId, CommandId, ExecutionId, InstrumentId};
use orders::LedgerError;

/// Why something in a turn was refused or failed. Text is rendered outside the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Code {
    InvalidInput,
    UnknownInstrument,
    StaleData,
    IngressGap,
    CapacityReached,
    ArithmeticOverflow,
    DuplicateConflict,
    ExecutionTooOld,
    CalendarUnavailable,
    DeliveryUnknown,
    InvariantViolation,
    /// A timer fired later than the configured limit after its deadline.
    TimerLate,
}

impl Code {
    /// Every code, for decoders and exhaustive checks.
    pub const ALL: [Self; 12] = [
        Self::InvalidInput,
        Self::UnknownInstrument,
        Self::StaleData,
        Self::IngressGap,
        Self::CapacityReached,
        Self::ArithmeticOverflow,
        Self::DuplicateConflict,
        Self::ExecutionTooOld,
        Self::CalendarUnavailable,
        Self::DeliveryUnknown,
        Self::InvariantViolation,
        Self::TimerLate,
    ];

    /// The stable name under which the code is persisted. A new meaning gets a new code.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::UnknownInstrument => "unknown_instrument",
            Self::StaleData => "stale_data",
            Self::IngressGap => "ingress_gap",
            Self::CapacityReached => "capacity_reached",
            Self::ArithmeticOverflow => "arithmetic_overflow",
            Self::DuplicateConflict => "duplicate_conflict",
            Self::ExecutionTooOld => "execution_too_old",
            Self::CalendarUnavailable => "calendar_unavailable",
            Self::DeliveryUnknown => "delivery_unknown",
            Self::InvariantViolation => "invariant_violation",
            Self::TimerLate => "timer_late",
        }
    }
}

impl From<&LedgerError> for Code {
    fn from(error: &LedgerError) -> Self {
        match error {
            LedgerError::Conflict { .. } => Self::DuplicateConflict,
            LedgerError::TooOld => Self::ExecutionTooOld,
            LedgerError::Full => Self::CapacityReached,
        }
    }
}

/// A configured strategy's compact identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StrategyTag(pub u16);

/// What a hold, notice or error concerns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Node,
    Account(orders::Scope),
    Strategy(StrategyTag),
    Instrument(InstrumentId),
}

/// The ids that tie a code to what caused it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Correlation {
    pub command_id: Option<CommandId>,
    pub client_order_id: Option<ClientOrderId>,
    pub execution_id: Option<ExecutionId>,
}

/// A coded, fixed-size error of a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", .code.wire_name())]
pub struct TurnError {
    pub code: Code,
    pub scope: Scope,
    pub correlation: Correlation,
}
