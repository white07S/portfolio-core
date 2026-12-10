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
    /// A strategy named an account or instrument it is not registered for.
    StrategyScope,
    /// A strategy proposed an order the registration does not permit.
    UnsupportedIntent,
    /// A strategy proposed or modified an order while trading is halted.
    TradingHalted,
    /// A strategy asked for a timer in the past or one it does not own.
    InvalidTimer,
    /// A strategy proposed an order whose deadline had passed.
    IntentExpired,
    /// A strategy raised a notice itself.
    StrategyNotice,
    /// No byte of a command reached the venue's connector.
    VenueUnreachable,
    /// A request or a venue fact that the order's state does not allow.
    OrderContradiction,
    /// No order has the client order id.
    UnknownOrder,
    /// A command's deadline had passed when it was to be staged.
    CommandExpired,
    /// More filled than the order was for.
    Overfill,
    /// A fee or cash movement dated after the turn's time.
    AccountingNotEffective,
    /// A fee or movement id was reused with other contents.
    AccountingConflict,
    /// A fee or movement came from a source not bound to its book for its kind.
    AccountingEvidenceMissing,
    /// An identical fee or movement was already admitted.
    DuplicateAccounting,
    AccountingNothingWaiting,
    /// A fee's grace passed with no booked execution.
    FeeExecutionOverdue,
    /// A killed order may still be open: its cancel did not succeed or has no known outcome.
    CancelIncomplete,
}

impl Code {
    /// Every code, for decoders and exhaustive checks.
    pub const ALL: [Self; 30] = [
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
        Self::StrategyScope,
        Self::UnsupportedIntent,
        Self::TradingHalted,
        Self::InvalidTimer,
        Self::IntentExpired,
        Self::StrategyNotice,
        Self::VenueUnreachable,
        Self::OrderContradiction,
        Self::UnknownOrder,
        Self::CommandExpired,
        Self::Overfill,
        Self::AccountingNotEffective,
        Self::AccountingConflict,
        Self::AccountingEvidenceMissing,
        Self::DuplicateAccounting,
        Self::AccountingNothingWaiting,
        Self::FeeExecutionOverdue,
        Self::CancelIncomplete,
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
            Self::StrategyScope => "strategy_scope",
            Self::UnsupportedIntent => "unsupported_intent",
            Self::TradingHalted => "trading_halted",
            Self::InvalidTimer => "invalid_timer",
            Self::IntentExpired => "intent_expired",
            Self::StrategyNotice => "strategy_notice",
            Self::VenueUnreachable => "venue_unreachable",
            Self::OrderContradiction => "order_contradiction",
            Self::UnknownOrder => "unknown_order",
            Self::CommandExpired => "command_expired",
            Self::Overfill => "overfill",
            Self::AccountingNotEffective => "accounting_not_effective",
            Self::AccountingConflict => "accounting_conflict",
            Self::AccountingEvidenceMissing => "accounting_evidence_missing",
            Self::DuplicateAccounting => "duplicate_accounting",
            Self::AccountingNothingWaiting => "accounting_nothing_waiting",
            Self::FeeExecutionOverdue => "fee_execution_overdue",
            Self::CancelIncomplete => "cancel_incomplete",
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

pub use ids::StrategyTag;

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
