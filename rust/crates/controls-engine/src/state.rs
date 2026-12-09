use std::num::NonZeroUsize;
use std::sync::Arc;

use cache::State;
use clock::Timestamp;
use ids::PrincipalTag;
use risk_engine::{Owner, PassedOrder, RiskScope};

use crate::evidence::{DecisionCode, Evidence, EvidenceKind};
use crate::hold::{
    FAULT, Hold, HoldChange, HoldKey, HoldRequest, Holds, HoldsFull, Reason, ReleaseRule, Restriction,
    STARTUP, Source, TradingState,
};
use crate::principals::{Principals, Role};
use crate::register::{ControlId, Mandatory, Register};

/// What the partition is built from. The register and principals are validated when they are made,
/// so this cannot hold an inactive register or a node nobody can recover.
#[derive(Debug, Clone)]
pub struct Config {
    pub register: Arc<Register>,
    pub principals: Arc<Principals>,
    /// The most ordinary holds in force at once. The startup hold and the kernel's fault hold
    /// have slots of their own beside them.
    pub holds: NonZeroUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidConfig {
    #[error("the memory for the configured hold capacity cannot be reserved")]
    CapacityTooLarge,
    #[error("the register has no holds control")]
    NoHoldsControl,
}

/// What the last run of a control concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunResult {
    Pass,
    Refusal,
    Finding,
}

/// The stable number of a finding, unique per node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindingId(pub u64);

/// A control's last run, which the live partition tracks beside the immutable register.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LastRun {
    pub at: Option<Timestamp>,
    pub result: Option<RunResult>,
    pub finding: Option<FindingId>,
}

/// Permission as of one epoch. A clearance made on it is stale once
/// [`ControlsState::restricted_since`] says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permit {
    pub epoch: u64,
}

/// What the holds say about one passed order, with its evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderDecision {
    /// `Err` names the strictest hold that stops the order.
    pub result: Result<Permit, Hold>,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    #[error("no such hold")]
    UnknownHold,
    /// A condition hold is not an operator's to release, an operator hold not the condition's.
    #[error("the hold's release rule does not allow this kind of release")]
    WrongRule,
    #[error("the principal may not release a hold at this scope")]
    NotAuthorised,
    #[error("startup reconciliation has not completed")]
    StartupNotReconciled,
    #[error("the fault has not been reconciled")]
    FaultNotReconciled,
}

impl From<ReleaseError> for DecisionCode {
    fn from(error: ReleaseError) -> Self {
        match error {
            ReleaseError::UnknownHold => Self::ReleaseUnknownHold,
            ReleaseError::WrongRule => Self::ReleaseWrongRule,
            ReleaseError::NotAuthorised => Self::ReleaseNotAuthorised,
            ReleaseError::StartupNotReconciled => Self::ReleaseStartupNotReconciled,
            ReleaseError::FaultNotReconciled => Self::ReleaseFaultNotReconciled,
        }
    }
}

/// A release attempt: what it did or why not, and the evidence either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseDecision {
    pub result: Result<HoldChange, ReleaseError>,
    pub evidence: Evidence,
}

/// The controls engine's partition: holds in force, the control register's live side and the
/// release prerequisites. Everything is sized by [`Config`] at construction; nothing grows, and
/// [`State::copy_from`] replaces all of it without allocating, even when full.
///
/// The node starts halted: construction places the startup hold, which only an authorised
/// operator releases and only after [`Self::record_startup_reconciliation`].
#[derive(Debug)]
pub struct ControlsState {
    register: Arc<Register>,
    principals: Arc<Principals>,
    /// The holds control, whose id and version stamp this partition's own evidence.
    holds_control: (ControlId, u32),
    holds: Holds,
    last_runs: Vec<LastRun>,
    startup_reconciled: bool,
    fault_reconciled: bool,
}

fn startup_request() -> HoldRequest {
    HoldRequest {
        key: HoldKey {
            source: Source::Kernel,
            scope: RiskScope::Node,
            reason: Reason::Startup,
        },
        restriction: Restriction::Halt,
        release: ReleaseRule::Operator,
    }
}

impl State for ControlsState {
    type Config = Config;
    type Error = InvalidConfig;

    fn try_new(config: &Config) -> Result<Self, InvalidConfig> {
        let holds_control = config
            .register
            .mandatory(Mandatory::Holds)
            .map(|control| (control.id, control.version))
            .ok_or(InvalidConfig::NoHoldsControl)?;
        let mut holds = Holds::with_slots(config.holds.get()).ok_or(InvalidConfig::CapacityTooLarge)?;
        let mut last_runs = Vec::new();
        last_runs
            .try_reserve_exact(config.register.controls().len())
            .map_err(|_| InvalidConfig::CapacityTooLarge)?;
        last_runs.resize(config.register.controls().len(), LastRun::default());
        holds.place_reserved(STARTUP, startup_request(), Timestamp::from_unix_nanos(i64::MIN));
        Ok(Self {
            register: Arc::clone(&config.register),
            principals: Arc::clone(&config.principals),
            holds_control,
            holds,
            last_runs,
            startup_reconciled: false,
            fault_reconciled: false,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        self.holds.copy_from(&source.holds);
        self.last_runs.copy_from_slice(&source.last_runs);
        self.startup_reconciled = source.startup_reconciled;
        self.fault_reconciled = source.fault_reconciled;
    }
}

impl ControlsState {
    /// The holds in force: the startup and fault holds first, then ordinary ones in slot order.
    pub fn holds(&self) -> impl Iterator<Item = &Hold> {
        self.holds.iter()
    }

    /// The trading state at `scope`: the strictest hold of the node or of that scope itself.
    #[must_use]
    pub fn state_at(&self, scope: RiskScope) -> TradingState {
        self.holds.state_at(scope)
    }

    /// The count of restrictive changes so far. It never goes down.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.holds.epoch()
    }

    /// Whether a hold covering `owner` was placed or made stricter after `epoch`, so a clearance
    /// given at `epoch` is stale.
    #[must_use]
    pub fn restricted_since(&self, owner: &Owner, epoch: u64) -> bool {
        self.holds.restricted_since(owner, epoch)
    }

    /// Asks for a hold. A repeat of a hold's key updates it and is counted.
    ///
    /// # Errors
    /// [`HoldsFull`] when no ordinary slot is free. Nothing changes.
    pub fn place(&mut self, request: HoldRequest, now: Timestamp) -> Result<HoldChange, HoldsFull> {
        self.holds.place(request, now)
    }

    /// A turn failed with `code`: place the node-wide fault halt in its reserved slot, or update
    /// it, and require a new reconciliation before it can be released. It cannot fail.
    pub fn apply_fault_hold(&mut self, code: u16, now: Timestamp) -> HoldChange {
        self.fault_reconciled = false;
        let request = HoldRequest {
            key: HoldKey {
                source: Source::Kernel,
                scope: RiskScope::Node,
                reason: Reason::Fault(code),
            },
            restriction: Restriction::Halt,
            release: ReleaseRule::Operator,
        };
        self.holds.place_reserved(FAULT, request, now)
    }

    /// The code of the fault hold, while it is in force.
    #[must_use]
    pub fn fault_hold(&self) -> Option<u16> {
        match self.holds.reserved(FAULT)?.key.reason {
            Reason::Fault(code) => Some(code),
            Reason::Startup | Reason::Operator | Reason::Strategy | Reason::Shutdown | Reason::Finding(_) => {
                None
            }
        }
    }

    /// Startup reconciliation completed: the startup hold may now be released.
    pub fn record_startup_reconciliation(&mut self) {
        self.startup_reconciled = true;
    }

    /// An explicit reconciliation input after the fault: the fault hold may now be released.
    pub fn record_fault_reconciliation(&mut self) {
        self.fault_reconciled = true;
    }

    /// The condition of a hold cleared. Only a hold whose rule is `Condition` is released; a
    /// cleared condition is evidence for that rule, not permission to release an operator hold.
    pub fn release_condition(&mut self, key: HoldKey, now: Timestamp) -> ReleaseDecision {
        let result = match self.holds.find(key) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if hold.release != ReleaseRule::Condition => Err(ReleaseError::WrongRule),
            Some(_) => Ok(()),
        };
        self.finish_release(key, result, now)
    }

    /// An operator releases a hold whose rule is `Operator`. The principal needs the release role
    /// at the hold's scope, and the startup and fault holds also need their reconciliation.
    pub fn release_by_operator(
        &mut self,
        key: HoldKey,
        principal: PrincipalTag,
        now: Timestamp,
    ) -> ReleaseDecision {
        let result = match self.holds.find(key) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if hold.release != ReleaseRule::Operator => Err(ReleaseError::WrongRule),
            Some(_) if !self.principals.allows(principal, Role::ReleaseHold, key.scope) => {
                Err(ReleaseError::NotAuthorised)
            }
            Some(hold) => match hold.key.reason {
                Reason::Startup if !self.startup_reconciled => Err(ReleaseError::StartupNotReconciled),
                Reason::Fault(_) if hold.key.source == Source::Kernel && !self.fault_reconciled => {
                    Err(ReleaseError::FaultNotReconciled)
                }
                Reason::Startup
                | Reason::Fault(_)
                | Reason::Operator
                | Reason::Strategy
                | Reason::Shutdown
                | Reason::Finding(_) => Ok(()),
            },
        };
        self.finish_release(key, result, now)
    }

    fn finish_release(
        &mut self,
        key: HoldKey,
        allowed: Result<(), ReleaseError>,
        now: Timestamp,
    ) -> ReleaseDecision {
        let result = allowed.and_then(|()| self.holds.remove(key).ok_or(ReleaseError::UnknownHold));
        if matches!(result, Ok(change) if matches!(change.hold.key.reason, Reason::Fault(_)) && change.hold.key.source == Source::Kernel)
        {
            self.fault_reconciled = false;
        }
        let (kind, decision) = match result {
            Ok(_) => (EvidenceKind::Release, DecisionCode::HoldReleased),
            Err(error) => (EvidenceKind::Refusal, error.into()),
        };
        ReleaseDecision {
            result,
            evidence: Evidence {
                kind,
                control: self.holds_control.0,
                version: self.holds_control.1,
                phase: None,
                scope: key.scope,
                cause: Some(key.reason),
                decision,
                permission_epoch: self.holds.epoch(),
                rule_version: None,
                reference_revision: None,
                at: now,
            },
        }
    }

    /// Whether the holds in force allow `order`: a halt stops everything, reduce-only stops an
    /// order not proved to reduce exposure. Controls does not recalculate risk's rules; it reads
    /// the proof's flag. The decision is the holds control's, with its evidence.
    #[must_use]
    pub fn decide(&self, order: &PassedOrder, now: Timestamp) -> OrderDecision {
        let proposal = order.proposal();
        let owner = Owner {
            account: proposal.account,
            strategy: order.strategy(),
            instrument: proposal.instrument,
        };
        let held = self
            .holds
            .strictest(&owner)
            .copied()
            .filter(|hold| match hold.restriction {
                Restriction::Halt => true,
                Restriction::ReduceOnly => !order.reduces_exposure(),
            });
        let epoch = self.holds.epoch();
        let (kind, decision, scope, cause) = match held {
            None => (
                EvidenceKind::Pass,
                DecisionCode::Permitted,
                RiskScope::Instrument(proposal.instrument),
                None,
            ),
            Some(hold) => (
                EvidenceKind::Refusal,
                match hold.restriction {
                    Restriction::Halt => DecisionCode::Held,
                    Restriction::ReduceOnly => DecisionCode::ReduceOnlyHeld,
                },
                hold.key.scope,
                Some(hold.key.reason),
            ),
        };
        OrderDecision {
            result: held.map_or(Ok(Permit { epoch }), Err),
            evidence: Evidence {
                kind,
                control: self.holds_control.0,
                version: self.holds_control.1,
                phase: Some(order.phase()),
                scope,
                cause,
                decision,
                permission_epoch: epoch,
                rule_version: Some(order.rule_version()),
                reference_revision: Some(order.reference_revision()),
                at: now,
            },
        }
    }

    /// Records the last run of a control. Returns false for an id that is not in the register.
    pub fn record_run(&mut self, control: ControlId, run: LastRun) -> bool {
        match self
            .register
            .position(control)
            .and_then(|at| self.last_runs.get_mut(at))
        {
            Some(slot) => {
                *slot = run;
                true
            }
            None => false,
        }
    }

    #[must_use]
    pub fn last_run(&self, control: ControlId) -> Option<LastRun> {
        self.register
            .position(control)
            .and_then(|at| self.last_runs.get(at))
            .copied()
    }
}
