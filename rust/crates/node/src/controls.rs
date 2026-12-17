//! The node's mapping of the controls engine: its partition as the node's holder of the fault
//! hold, and its detectors' output over the controls emitter.

mod snapshot;

pub use snapshot::ControlsStateSnapshot;

use bus::QueueFull;
use clock::Timestamp;
use controls_engine::{
    ApprovalDecision, ApprovalRecord, BrokenLimits, ControlId, ControlsState as Partition, Evidence,
    FindingRecord, Output, Reason as HoldReason, Restriction as HoldRestriction, Severity as FindingSeverity,
    Source, SubmitError, TradingState as HoldState,
};
use portfolio::Book;
use risk_engine::{Mark, Policies, RiskScope, RiskState, RuleId};
use timers::TimerId;

use crate::{
    Approval, ApprovalFact, Chain, Code, ControlsEmitter, ControlsState, Engine, Finding, HoldChange,
    HoldRequest, Input, Reason, ReceivedInput, Restriction, Scope, Severity, SourceTag, TradingState,
    VenueFact, controls_timer,
};

/// The control whose timer `id` is, if it is one of controls' timers. Pass a detector's to
/// [`controls_engine::ControlsState::fire_detector`] and the approval control's to
/// [`controls_engine::ControlsState::fire_approvals`].
#[must_use]
pub fn controls_timer_owner(id: TimerId) -> Option<ControlId> {
    // The lower half of a node timer id is the engine's own number.
    let local = u32::try_from(id.get() & u64::from(u32::MAX)).ok()?;
    (controls_timer(local) == id).then_some(ControlId(local))
}

/// The decision of an approval input, for
/// [`controls_engine::ControlsState::decide_approval`].
#[must_use]
pub fn approval_decision(approval: &Approval) -> ApprovalDecision {
    ApprovalDecision {
        request_id: approval.request_id,
        approved: approval.approved,
        scope: risk_scope(approval.scope),
        principal: approval.principal,
        expires_at: approval.expires_at,
    }
}

/// The scope of an operator's kill input, or of a hold, as the engines name it: give a kill's to
/// [`controls_engine::ControlsState::kill`].
#[must_use]
pub fn risk_scope(scope: Scope) -> RiskScope {
    match scope {
        Scope::Node => RiskScope::Node,
        Scope::Account(account) => RiskScope::Account(account),
        Scope::Strategy(strategy) => RiskScope::Strategy(strategy),
        Scope::Instrument(instrument) => RiskScope::Instrument(instrument),
    }
}

/// The scope to sweep, if `change` places or repeats a kill's halt. Give it to
/// [`execution_engine::ExecutionState::kill`] from a subscriber of [`crate::Fact::Hold`].
#[must_use]
pub fn killed_scope(change: &HoldChange) -> Option<RiskScope> {
    let kill = change.placed && change.hold.reason == Reason::Kill;
    kill.then(|| risk_scope(change.hold.scope))
}

/// The venue id under which the audit log's monitor reports whether the log is healthy, as a
/// [`VenueFact::SessionStatus`]. Give it to no venue.
pub const AUDIT_LOG_VENUE: &str = "audit-log";

/// Whether the audit log is healthy, if `received` is a reading of its monitor: a session status
/// of [`AUDIT_LOG_VENUE`] from `monitor`, the source tag the composition binds to the monitor
/// and to nothing else. Give it to [`controls_engine::ControlsState::audit_log`].
#[must_use]
pub fn audit_log_health(received: &ReceivedInput, monitor: SourceTag) -> Option<bool> {
    match &received.input {
        Input::Venue(VenueFact::SessionStatus { venue, connected })
            if received.source == monitor && venue.as_str() == AUDIT_LOG_VENUE =>
        {
            Some(*connected)
        }
        Input::Venue(_)
        | Input::Market(_)
        | Input::Timer(_)
        | Input::Operator(_)
        | Input::Approval(_)
        | Input::Accounting(_)
        | Input::Lifecycle(_) => None,
    }
}

/// The hold risk asks for on a broken limit, as controls places it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreachHold {
    /// The rule whose [`controls_engine::Emitter`] asks; none for cash, which no rule sets and
    /// so needs the emitter of a control.
    pub rule: Option<RuleId>,
    pub scope: RiskScope,
    pub restriction: HoldRestriction,
}

/// The hold to place, if `request` is risk's for a broken limit. Ask for it with
/// [`controls_engine::Reason::Breach`] and [`controls_engine::ReleaseRule::Operator`].
#[must_use]
pub fn breach_hold(request: &HoldRequest) -> Option<BreachHold> {
    let Reason::Breach { rule } = request.reason else {
        return None;
    };
    (request.source == Engine::Risk).then(|| BreachHold {
        rule: rule.map(RuleId),
        scope: risk_scope(request.scope),
        restriction: match request.restriction {
            Restriction::ReduceOnly => HoldRestriction::ReduceOnly,
            Restriction::Halt => HoldRestriction::Halt,
        },
    })
}

/// What controls asks of risk before it releases a breach's hold: give it to
/// [`controls_engine::ControlsState::release_breach`] with the same rules, marks and books as
/// [`risk_engine::RiskState::breaches`].
#[derive(Debug, Clone, Copy)]
pub struct StandingLimits<'a> {
    pub state: &'a RiskState,
    pub policies: &'a Policies,
    pub marks: &'a [Mark],
    pub books: &'a [&'a Book],
}

impl BrokenLimits for StandingLimits<'_> {
    /// Yes when it cannot be judged.
    fn stands(&self, rule: Option<RuleId>, scope: RiskScope) -> bool {
        self.state
            .stands(self.policies, self.marks, self.books, rule, scope)
            .unwrap_or(true)
    }
}

/// The code a turn fails with when [`controls_engine::ControlsState::submit`] cannot take an
/// order for any reason but a refusal, whose evidence you publish instead.
#[must_use]
pub fn submit_code(error: &SubmitError<QueueFull>) -> Option<Code> {
    match error {
        SubmitError::Refused(_) => None,
        SubmitError::Full | SubmitError::Output(QueueFull { .. }) => Some(Code::CapacityReached),
    }
}

/// The number under which a fault is recorded in the controls partition.
pub(crate) fn fault_number(code: Code) -> u16 {
    Code::ALL
        .iter()
        .zip(0..)
        .find_map(|(known, number)| (*known == code).then_some(number))
        .unwrap_or(u16::MAX)
}

fn fault_code(number: u16) -> Code {
    Code::ALL
        .get(usize::from(number))
        .copied()
        .unwrap_or(Code::InvariantViolation)
}

pub(crate) fn scope(scope: RiskScope) -> Scope {
    match scope {
        RiskScope::Node => Scope::Node,
        RiskScope::Account(account) => Scope::Account(account),
        RiskScope::Strategy(strategy) => Scope::Strategy(strategy),
        RiskScope::Instrument(instrument) => Scope::Instrument(instrument),
    }
}

fn restriction(restriction: HoldRestriction) -> Restriction {
    match restriction {
        HoldRestriction::ReduceOnly => Restriction::ReduceOnly,
        HoldRestriction::Halt => Restriction::Halt,
    }
}

/// The node's reason for a hold of `source`. Only a detector places finding and lateness holds.
fn reason(source: Source, reason: HoldReason) -> Reason {
    let finding = |number| match source {
        Source::Control(control) => Reason::Finding {
            control: control.0,
            number,
        },
        Source::Limit(_) | Source::Operator | Source::Strategy | Source::Kernel => {
            Reason::Fault(Code::InvariantViolation)
        }
    };
    match reason {
        HoldReason::Startup => Reason::Startup,
        HoldReason::Operator => Reason::Operator,
        HoldReason::Strategy => Reason::Strategy,
        HoldReason::Shutdown => Reason::Shutdown,
        HoldReason::Fault(number) => Reason::Fault(fault_code(number)),
        HoldReason::Finding(number) => finding(Some(number)),
        HoldReason::TimerLate => finding(None),
        HoldReason::Kill => Reason::Kill,
        HoldReason::FeeOverdue => Reason::Fault(Code::FeeExecutionOverdue),
        HoldReason::AuditLog => Reason::AuditLog,
        HoldReason::SessionLost => Reason::SessionLost,
        HoldReason::IngressGap => Reason::IngressGap,
        HoldReason::Breach => Reason::Breach {
            rule: match source {
                Source::Limit(rule) => Some(rule.0),
                Source::Control(_) | Source::Operator | Source::Strategy | Source::Kernel => None,
            },
        },
    }
}

pub(crate) fn change(change: controls_engine::HoldChange) -> HoldChange {
    let key = change.hold.key;
    HoldChange {
        hold: HoldRequest {
            source: match key.source() {
                Source::Control(_) | Source::Operator => Engine::Controls,
                Source::Limit(_) => Engine::Risk,
                Source::Strategy => Engine::Strategy,
                Source::Kernel => Engine::Kernel,
            },
            scope: scope(key.scope()),
            reason: reason(key.source(), key.reason()),
            restriction: restriction(change.hold.restriction),
        },
        placed: change.kind != controls_engine::ChangeKind::Released,
        state: match change.state {
            HoldState::Active => TradingState::Active,
            HoldState::ReduceOnly => TradingState::ReduceOnly,
            HoldState::Halted => TradingState::Halted,
        },
    }
}

impl ControlsState for Partition {
    fn apply_fault_hold(&mut self, code: Code, now: Timestamp) -> HoldChange {
        match Partition::apply_fault_hold(self, fault_number(code), now) {
            Ok(placed) => change(placed),
            // Only after 2^64 restrictive changes. The failed turn releases nothing either way.
            Err(_) => HoldChange {
                hold: HoldRequest::fault(code),
                placed: false,
                state: TradingState::Halted,
            },
        }
    }

    fn fault_hold(&self) -> Option<Code> {
        Partition::fault_hold(self).map(fault_code)
    }
}

/// The fact of one decision's record; `cause` is the node's reason of the hold concerned.
pub(crate) fn evidence_fact(record: Evidence, cause: Option<Reason>) -> crate::Evidence {
    crate::Evidence {
        kind: record.kind,
        control: record.control.0,
        version: record.version,
        phase: record.phase,
        scope: scope(record.scope),
        cause,
        decision: record.decision,
        permission_epoch: record.permission_epoch,
        rule_version: record.rule_version,
        reference_revision: record.reference_revision,
        at: record.at,
    }
}

/// A finding, each hold change and the evidence of that change become facts; a detector's timer is
/// controls' timer of its id.
impl<C: Chain> Output for ControlsEmitter<'_, C> {
    type Error = QueueFull;

    fn finding(&mut self, record: FindingRecord) -> Result<(), QueueFull> {
        self.found(Finding {
            id: record.id.0,
            control: record.control.0,
            version: record.version,
            scope: scope(record.scope),
            severity: match record.severity {
                FindingSeverity::Info => Severity::Info,
                FindingSeverity::Warning => Severity::Warning,
                FindingSeverity::Critical => Severity::Critical,
            },
            reason: match record.cause {
                HoldReason::Finding(number) => Some(number),
                HoldReason::Startup
                | HoldReason::Operator
                | HoldReason::Strategy
                | HoldReason::Shutdown
                | HoldReason::Fault(_)
                | HoldReason::TimerLate
                | HoldReason::Kill
                | HoldReason::FeeOverdue
                | HoldReason::Breach
                | HoldReason::AuditLog
                | HoldReason::SessionLost
                | HoldReason::IngressGap => None,
            },
            restriction: restriction(record.restriction),
            observed: record.observed,
            limit: record.limit,
            comparison: record.comparison,
        })
    }

    fn hold_changed(
        &mut self,
        placed: controls_engine::HoldChange,
        record: Evidence,
    ) -> Result<(), QueueFull> {
        let reason = self.publish_hold(placed)?;
        self.evidence(evidence_fact(record, record.cause.map(|_| reason)))
    }

    fn approval(&mut self, record: ApprovalRecord, evidence: Evidence) -> Result<(), QueueFull> {
        self.approval_changed(ApprovalFact {
            request_id: record.request_id,
            scope: scope(record.scope),
            order: record.order,
            status: record.status,
            epoch: record.epoch,
            expires_at: record.expires_at,
        })?;
        self.evidence(evidence_fact(evidence, None))
    }

    fn refused(&mut self, evidence: Evidence) -> Result<(), QueueFull> {
        self.evidence(evidence_fact(evidence, None))
    }

    fn schedule_timer(&mut self, control: ControlId, deadline: Timestamp) -> Result<(), QueueFull> {
        ControlsEmitter::schedule_timer(self, control.0, deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_fault_holds_keep_their_saved_numbers() {
        // The order saved before left-out holdings were supported, independent of Code::ALL.
        let original: [Code; 49] = [
            Code::InvalidInput,
            Code::UnknownInstrument,
            Code::StaleData,
            Code::IngressGap,
            Code::CapacityReached,
            Code::ArithmeticOverflow,
            Code::DuplicateConflict,
            Code::ExecutionTooOld,
            Code::CalendarUnavailable,
            Code::DeliveryUnknown,
            Code::InvariantViolation,
            Code::TimerLate,
            Code::StrategyScope,
            Code::UnsupportedIntent,
            Code::TradingHalted,
            Code::InvalidTimer,
            Code::IntentExpired,
            Code::StrategyNotice,
            Code::VenueUnreachable,
            Code::OrderContradiction,
            Code::UnknownOrder,
            Code::CommandExpired,
            Code::Overfill,
            Code::AccountingNotEffective,
            Code::AccountingConflict,
            Code::AccountingEvidenceMissing,
            Code::DuplicateAccounting,
            Code::AccountingNothingWaiting,
            Code::FeeExecutionOverdue,
            Code::CancelIncomplete,
            Code::ReportMissing,
            Code::ReportIncomplete,
            Code::ReportUnaligned,
            Code::ReportStale,
            Code::PositionMismatch,
            Code::CashMismatch,
            Code::ForeignExecution,
            Code::ReportDuplicateRow,
            Code::ReportForeignScope,
            Code::ReportCurrency,
            Code::RiskRefused,
            Code::StaleClearance,
            Code::RiskState,
            Code::AdoptionOutsideOpening,
            Code::AdoptionPositionHeld,
            Code::ShadowWithheld,
            Code::HoldPlaced,
            Code::HoldReleased,
            Code::RecordDisabled,
        ];
        for (number, code) in (0_u16..).zip(original) {
            assert_eq!(fault_code(number), code, "saved fault {number}");
            assert_eq!(fault_number(code), number, "{code:?}");
        }
    }
}
