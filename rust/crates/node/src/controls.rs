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
            reason: match key.reason() {
                HoldReason::Startup => Reason::Startup,
                HoldReason::Operator => Reason::Operator,
                HoldReason::Strategy => Reason::Strategy,
                HoldReason::Shutdown => Reason::Shutdown,
                HoldReason::Fault(number) => Reason::Fault(fault_code(number)),
                HoldReason::Finding(number) => Reason::Finding(number),
                HoldReason::TimerLate => Reason::Fault(Code::TimerLate),
            },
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

/// A finding and each hold change become facts; a detector's timer is controls' timer of its id.
/// The evidence of a hold change is not published yet.
impl<C: Chain> Output for ControlsEmitter<'_, C> {
    type Error = QueueFull;

    fn finding(&mut self, record: FindingRecord) -> Result<(), QueueFull> {
        let finding = record.finding;
        self.found(Finding {
            id: record.id.0,
            control: record.control.0,
            version: record.version,
            scope: scope(finding.scope),
            severity: match finding.severity {
                FindingSeverity::Info => Severity::Info,
                FindingSeverity::Warning => Severity::Warning,
                FindingSeverity::Critical => Severity::Critical,
            },
            reason: finding.reason,
            restriction: restriction(finding.restriction),
            observed: finding.observed,
            limit: finding.limit,
        })
    }

    fn hold_changed(&mut self, placed: controls_engine::HoldChange, _: Evidence) -> Result<(), QueueFull> {
        ControlsEmitter::hold_changed(self, change(placed))
    }

    fn schedule_timer(&mut self, control: ControlId, deadline: Timestamp) -> Result<(), QueueFull> {
        ControlsEmitter::schedule_timer(self, control.0, deadline)
    }
}
