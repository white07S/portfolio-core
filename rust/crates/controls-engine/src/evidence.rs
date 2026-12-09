use clock::Timestamp;
use ids::PhaseId;
use risk_engine::RiskScope;

use crate::hold::Reason;
use crate::register::ControlId;

/// What the record is evidence of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceKind {
    Pass,
    Refusal,
    Release,
}

/// The decision, as a stable code. Text is rendered after commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecisionCode {
    Permitted,
    Held,
    ReduceOnlyHeld,
    HoldReleased,
    ReleaseUnknownHold,
    ReleaseNotOwner,
    ReleaseWrongRule,
    ReleaseNotAuthorised,
    ReleaseStartupNotReconciled,
    ReleaseFaultNotReconciled,
    ReleaseStartupDataUnusable,
    ReleaseStartupSessionUnusable,
    ReleaseStartupNotApproved,
    ReleaseFaultInputsUnresolved,
    ReleaseFaultTimersSuspended,
    ReleaseConditionNotCleared,
}

impl DecisionCode {
    /// Every code, for decoders and exhaustive checks.
    pub const ALL: [Self; 16] = [
        Self::Permitted,
        Self::Held,
        Self::ReduceOnlyHeld,
        Self::HoldReleased,
        Self::ReleaseUnknownHold,
        Self::ReleaseNotOwner,
        Self::ReleaseWrongRule,
        Self::ReleaseNotAuthorised,
        Self::ReleaseStartupNotReconciled,
        Self::ReleaseFaultNotReconciled,
        Self::ReleaseStartupDataUnusable,
        Self::ReleaseStartupSessionUnusable,
        Self::ReleaseStartupNotApproved,
        Self::ReleaseFaultInputsUnresolved,
        Self::ReleaseFaultTimersSuspended,
        Self::ReleaseConditionNotCleared,
    ];

    /// The name under which the code is persisted. A new meaning gets a new code.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Permitted => "permitted",
            Self::Held => "held",
            Self::ReduceOnlyHeld => "reduce_only_held",
            Self::HoldReleased => "hold_released",
            Self::ReleaseUnknownHold => "release_unknown_hold",
            Self::ReleaseNotOwner => "release_not_owner",
            Self::ReleaseWrongRule => "release_wrong_rule",
            Self::ReleaseNotAuthorised => "release_not_authorised",
            Self::ReleaseStartupNotReconciled => "release_startup_not_reconciled",
            Self::ReleaseFaultNotReconciled => "release_fault_not_reconciled",
            Self::ReleaseStartupDataUnusable => "release_startup_data_unusable",
            Self::ReleaseStartupSessionUnusable => "release_startup_session_unusable",
            Self::ReleaseStartupNotApproved => "release_startup_not_approved",
            Self::ReleaseFaultInputsUnresolved => "release_fault_inputs_unresolved",
            Self::ReleaseFaultTimersSuspended => "release_fault_timers_suspended",
            Self::ReleaseConditionNotCleared => "release_condition_not_cleared",
        }
    }
}

/// One decision's record: fixed size, bounded typed fields only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evidence {
    pub kind: EvidenceKind,
    /// The control that decided, and the version that was configured.
    pub control: ControlId,
    pub version: u32,
    /// The phase and session occurrence of the order, when the decision was about one.
    pub phase: Option<PhaseId>,
    pub scope: RiskScope,
    /// The reason of the hold the decision concerns, if any.
    pub cause: Option<Reason>,
    pub decision: DecisionCode,
    /// The permission epoch the decision was made at.
    pub permission_epoch: u64,
    /// The rule and reference revisions of the proof it checked, when there was one.
    pub rule_version: Option<u32>,
    pub reference_revision: Option<u32>,
    pub at: Timestamp,
}
