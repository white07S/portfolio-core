//! The node's mapping of the controls engine: its partition as the node's holder of the fault
//! hold, and its detectors' output over the controls emitter.

use bus::QueueFull;
use clock::Timestamp;
use controls_engine::{
    ControlId, ControlsState as Partition, Evidence, FindingRecord, Output, Reason as HoldReason,
    Restriction as HoldRestriction, Severity as FindingSeverity, Source, TradingState as HoldState,
};
use risk_engine::RiskScope;
use timers::TimerId;

use crate::{
    Chain, Code, ControlsEmitter, ControlsState, Engine, Finding, HoldChange, HoldRequest, Reason,
    Restriction, Scope, Severity, TradingState, controls_timer,
};

/// The detector whose timer `id` is, if it is one of controls' timers. Pass it to
/// [`controls_engine::ControlsState::fire_detector`].
#[must_use]
pub fn controls_timer_owner(id: TimerId) -> Option<ControlId> {
    // The lower half of a node timer id is the engine's own number.
    let local = u32::try_from(id.get() & u64::from(u32::MAX)).ok()?;
    (controls_timer(local) == id).then_some(ControlId(local))
}

/// The number under which a fault is recorded in the controls partition.
fn fault_number(code: Code) -> u16 {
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

fn scope(scope: RiskScope) -> Scope {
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
    }
}

fn change(change: controls_engine::HoldChange) -> HoldChange {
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
                | HoldReason::TimerLate => None,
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
        let changed = change(placed);
        ControlsEmitter::hold_changed(self, changed)?;
        self.evidence(crate::Evidence {
            kind: record.kind,
            control: record.control.0,
            version: record.version,
            phase: record.phase,
            scope: scope(record.scope),
            cause: record.cause.map(|_| changed.hold.reason),
            decision: record.decision,
            permission_epoch: record.permission_epoch,
            rule_version: record.rule_version,
            reference_revision: record.reference_revision,
            at: record.at,
        })
    }

    fn schedule_timer(&mut self, control: ControlId, deadline: Timestamp) -> Result<(), QueueFull> {
        ControlsEmitter::schedule_timer(self, control.0, deadline)
    }
}
