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
    Finding,
    /// A request for approval or what became of it.
    Approval,
    /// A kill switch placed its halt.
    Halt,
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
    CalendarUnavailable,
    PhaseUnavailable,
    SessionUnavailable,
    AuctionCutoff,
    DataUnusable,
    CommandExpired,
    Unreconciled,
    StaleProof,
    FindingRaised,
    ConditionCleared,
    /// Waiting for approval, which is not a refusal of the order.
    ApprovalRequired,
    ApprovalGranted,
    ApprovalDenied,
    ApprovalExpired,
    /// The request is unknown, or the state it was made in has gone.
    ApprovalStale,
    PrincipalNotAllowed,
    /// The order's scope has no activation in force.
    ActivationRequired,
    /// An operator's kill switch placed its halt. Nothing is said about any cancel.
    Killed,
    /// A kill's hold stays while an order of its scope may still be open.
    ReleaseSweepIncomplete,
    /// An overdue fee's hold stays while a fee of its account is overdue.
    ReleaseFeesUnresolved,
    /// An overdue fee's hold stays until its account reconciles.
    ReleaseAccountNotReconciled,
    /// A breach's hold stays while its limit is broken or its value unknown.
    ReleaseLimitBroken,
    /// The startup hold stays while the audit log is not watched or not healthy.
    ReleaseStartupAuditLog,
    /// The lost session's hold stays until the venue session is up again.
    ReleaseSessionNotRestored,
    /// The hold of a lost session or an ingress gap stays until a reconciliation asked for after
    /// it agrees, with no order of unknown outcome.
    ReleaseInterruptionNotReconciled,
    /// The startup and fault holds stay until execution's own order report agrees.
    ReleaseOrderReportNotAgreed,
}

impl DecisionCode {
    /// Every code, for decoders and exhaustive checks.
    pub const ALL: [Self; 42] = [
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
        Self::CalendarUnavailable,
        Self::PhaseUnavailable,
        Self::SessionUnavailable,
        Self::AuctionCutoff,
        Self::DataUnusable,
        Self::CommandExpired,
        Self::Unreconciled,
        Self::StaleProof,
        Self::FindingRaised,
        Self::ConditionCleared,
        Self::ApprovalRequired,
        Self::ApprovalGranted,
        Self::ApprovalDenied,
        Self::ApprovalExpired,
        Self::ApprovalStale,
        Self::PrincipalNotAllowed,
        Self::ActivationRequired,
        Self::Killed,
        Self::ReleaseSweepIncomplete,
        Self::ReleaseFeesUnresolved,
        Self::ReleaseAccountNotReconciled,
        Self::ReleaseLimitBroken,
        Self::ReleaseStartupAuditLog,
        Self::ReleaseSessionNotRestored,
        Self::ReleaseInterruptionNotReconciled,
        Self::ReleaseOrderReportNotAgreed,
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
            Self::CalendarUnavailable => "calendar_unavailable",
            Self::PhaseUnavailable => "phase_unavailable",
            Self::SessionUnavailable => "session_unavailable",
            Self::AuctionCutoff => "auction_cutoff",
            Self::DataUnusable => "data_unusable",
            Self::CommandExpired => "command_expired",
            Self::Unreconciled => "unreconciled",
            Self::StaleProof => "stale_proof",
            Self::FindingRaised => "finding_raised",
            Self::ConditionCleared => "condition_cleared",
            Self::ApprovalRequired => "approval_required",
            Self::ApprovalGranted => "approval_granted",
            Self::ApprovalDenied => "approval_denied",
            Self::ApprovalExpired => "approval_expired",
            Self::ApprovalStale => "approval_stale",
            Self::PrincipalNotAllowed => "principal_not_allowed",
            Self::ActivationRequired => "activation_required",
            Self::Killed => "killed",
            Self::ReleaseSweepIncomplete => "release_sweep_incomplete",
            Self::ReleaseFeesUnresolved => "release_fees_unresolved",
            Self::ReleaseAccountNotReconciled => "release_account_not_reconciled",
            Self::ReleaseLimitBroken => "release_limit_broken",
            Self::ReleaseStartupAuditLog => "release_startup_audit_log",
            Self::ReleaseSessionNotRestored => "release_session_not_restored",
            Self::ReleaseInterruptionNotReconciled => "release_interruption_not_reconciled",
            Self::ReleaseOrderReportNotAgreed => "release_order_report_not_agreed",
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
