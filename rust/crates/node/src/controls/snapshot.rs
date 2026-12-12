//! The node's saved form of the controls partition. The identity of its emitters belongs to the
//! process and is not part of it.

use clock::Timestamp;
use contracts::OrderSide;
use controls_engine::{
    ApprovalEntry, ApprovalStatus, ApprovalSubject, CommandContent, ControlId, ControlsSnapshot,
    ControlsState, DetectorSlot, FaultGate, FindingId, Hold, HoldId, HoldKey, HoldsSnapshot, LastRun, Reason,
    ReasonNumber, ReleaseRule, Released, Restriction, RunResult, Source, StartupGate, TakenCommand,
};
use ids::{ClientOrderId, CommandId, InstrumentId, PhaseId};
use journal::wire::timestamp;
use money::{Price, Quantity};
use risk_engine::{RiskScope, RuleId};
use serde::{Deserialize, Serialize};
use strategy_engine::Proposal;

use crate::risk::saved_scope;
use crate::saved::{form, list, option};
use crate::wire::{ApprovalStatusDef, StrategyTagDef, account, phase, price, quantity};
use crate::{Persist, StateRefused, StrategyTag};

mod hold_id {
    use controls_engine::HoldId;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &HoldId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.get())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<HoldId, D::Error> {
        u64::deserialize(deserializer).map(HoldId::new)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ControlId")]
struct ControlIdDef(u32);

#[derive(Serialize, Deserialize)]
#[serde(remote = "RuleId")]
struct RuleIdDef(u32);

#[derive(Serialize, Deserialize)]
#[serde(remote = "FindingId")]
struct FindingIdDef(u64);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Source", rename_all = "snake_case")]
enum SourceDef {
    Control(#[serde(with = "ControlIdDef")] ControlId),
    Limit(#[serde(with = "RuleIdDef")] RuleId),
    Operator,
    Strategy,
    Kernel,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Reason", rename_all = "snake_case")]
enum ReasonDef {
    Startup,
    Operator,
    Strategy,
    Shutdown,
    Fault(u16),
    Finding(u16),
    TimerLate,
    Kill,
    FeeOverdue,
    Breach,
    AuditLog,
    SessionLost,
    IngressGap,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Restriction", rename_all = "snake_case")]
enum RestrictionDef {
    ReduceOnly,
    Halt,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReleaseRule", rename_all = "snake_case")]
enum ReleaseRuleDef {
    Condition,
    Operator,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "HoldKey", deny_unknown_fields)]
struct HoldKeyDef {
    #[serde(getter = "HoldKey::source", with = "SourceDef")]
    source: Source,
    #[serde(getter = "HoldKey::scope", with = "saved_scope")]
    scope: RiskScope,
    #[serde(getter = "HoldKey::reason", with = "ReasonDef")]
    reason: Reason,
}

impl From<HoldKeyDef> for HoldKey {
    fn from(key: HoldKeyDef) -> Self {
        HoldKey::new(key.source, key.scope, key.reason)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Hold", deny_unknown_fields)]
struct HoldDef {
    #[serde(with = "hold_id")]
    id: HoldId,
    #[serde(with = "HoldKeyDef")]
    key: HoldKey,
    #[serde(with = "RestrictionDef")]
    restriction: Restriction,
    #[serde(with = "ReleaseRuleDef")]
    release: ReleaseRule,
    #[serde(with = "timestamp")]
    placed_at: Timestamp,
    #[serde(with = "timestamp")]
    updated_at: Timestamp,
    occurrences: u64,
    epoch: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Released", deny_unknown_fields)]
struct ReleasedDef {
    #[serde(with = "saved_scope")]
    scope: RiskScope,
    epoch: u64,
}

form!(Hold => HoldDef, Released => ReleasedDef, FindingId => FindingIdDef);

#[derive(Serialize, Deserialize)]
#[serde(remote = "HoldsSnapshot", deny_unknown_fields)]
struct HoldsDef {
    #[serde(with = "list")]
    slots: Vec<Option<Hold>>,
    #[serde(with = "list")]
    released: Vec<Option<Released>>,
    epoch: u64,
    floor: u64,
    next_id: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "RunResult", rename_all = "snake_case")]
enum RunResultDef {
    Pass,
    Refusal,
    Finding,
}

form!(RunResult => RunResultDef);

#[derive(Serialize, Deserialize)]
#[serde(remote = "LastRun", deny_unknown_fields)]
struct LastRunDef {
    #[serde(with = "option")]
    at: Option<Timestamp>,
    #[serde(with = "option")]
    result: Option<RunResult>,
    #[serde(with = "option")]
    finding: Option<FindingId>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "StartupGate", deny_unknown_fields)]
struct StartupGateDef {
    reconciled: bool,
    order_report: bool,
    data_usable: bool,
    session_usable: bool,
    activation_approved: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "FaultGate", deny_unknown_fields)]
struct FaultGateDef {
    reconciled: bool,
    order_report: bool,
    inputs_resolved: bool,
    timers_resumed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "DetectorSlot", deny_unknown_fields)]
struct DetectorSlotDef {
    state_schema_version: u32,
    state: Vec<u8>,
    #[serde(with = "option")]
    armed: Option<Timestamp>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Proposal", deny_unknown_fields)]
struct ProposalDef {
    client_order_id: ClientOrderId,
    #[serde(with = "account")]
    account: orders::Scope,
    instrument: InstrumentId,
    side: OrderSide,
    #[serde(with = "quantity")]
    quantity: Quantity,
    #[serde(with = "price")]
    limit: Price,
    #[serde(with = "phase")]
    phase: PhaseId,
    #[serde(with = "timestamp")]
    deadline: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ApprovalSubject", rename_all = "snake_case", deny_unknown_fields)]
#[expect(
    clippy::large_enum_variant,
    reason = "the shape of the type it describes; it is never built"
)]
enum SubjectDef {
    Order {
        #[serde(with = "ProposalDef")]
        proposal: Proposal,
        #[serde(with = "StrategyTagDef")]
        strategy: StrategyTag,
        generation: u64,
    },
    Activation,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ApprovalEntry", deny_unknown_fields)]
struct ApprovalEntryDef {
    number: u64,
    #[serde(with = "saved_scope")]
    scope: RiskScope,
    #[serde(with = "SubjectDef")]
    subject: ApprovalSubject,
    epoch: u64,
    #[serde(with = "timestamp")]
    expires_at: Timestamp,
    #[serde(with = "ApprovalStatusDef")]
    status: ApprovalStatus,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReasonNumber", deny_unknown_fields)]
struct ReasonNumberDef {
    kind: u8,
    detail: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CommandContent", rename_all = "snake_case", deny_unknown_fields)]
enum CommandContentDef {
    Reconcile {
        #[serde(with = "account")]
        scope: orders::Scope,
    },
    ReleaseHold {
        source: u8,
        #[serde(with = "saved_scope")]
        scope: RiskScope,
        #[serde(with = "ReasonNumberDef")]
        reason: ReasonNumber,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TakenCommand", deny_unknown_fields)]
struct TakenCommandDef {
    id: CommandId,
    #[serde(with = "CommandContentDef")]
    content: CommandContent,
    #[serde(with = "timestamp")]
    expires_at: Timestamp,
}

form!(
    TakenCommand => TakenCommandDef,
    LastRun => LastRunDef,
    DetectorSlot => DetectorSlotDef,
    ApprovalEntry => ApprovalEntryDef,
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "ControlsSnapshot", deny_unknown_fields)]
struct SnapshotDef {
    #[serde(with = "HoldsDef")]
    holds: HoldsSnapshot,
    #[serde(with = "list")]
    last_runs: Vec<LastRun>,
    #[serde(with = "StartupGateDef")]
    startup: StartupGate,
    #[serde(with = "FaultGateDef")]
    fault: FaultGate,
    #[serde(with = "option")]
    session_restored: Option<Timestamp>,
    startup_released: bool,
    #[serde(with = "list")]
    detectors: Vec<DetectorSlot>,
    next_finding: u64,
    #[serde(with = "list")]
    approvals: Vec<Option<ApprovalEntry>>,
    next_approval: u64,
    #[serde(with = "option")]
    approval_timer: Option<Timestamp>,
    #[serde(with = "list")]
    commands: Vec<Option<TakenCommand>>,
}

/// The version of the saved form of the controls partition. Version 2 added whether the startup
/// hold has been released in the stream, which a form of version 1 does not say. Version 3 added
/// the reconcile and release-hold commands taken, which a form of version 2 does not say.
const VERSION: u32 = 3;

/// The controls partition as plain data: [`ControlsSnapshot`] under a version.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlsStateSnapshot {
    version: u32,
    #[serde(with = "SnapshotDef")]
    state: ControlsSnapshot,
}

impl Persist for ControlsState {
    type Data = ControlsStateSnapshot;

    fn empty_data(&self) -> ControlsStateSnapshot {
        ControlsStateSnapshot {
            version: VERSION,
            state: self.empty_snapshot(),
        }
    }

    fn save(&self, data: &mut ControlsStateSnapshot) {
        data.version = VERSION;
        self.save_into(&mut data.state);
    }

    fn restore(&mut self, data: &ControlsStateSnapshot) -> Result<(), StateRefused> {
        if data.version != VERSION {
            return Err(StateRefused);
        }
        self.load(&data.state).map_err(|_| StateRefused)
    }
}
