use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use ids::{CommandId, PrincipalTag};
use orders::Scope;
use risk_engine::{Owner, PassedOrder, Policies, RiskScope, RuleId};

use crate::Output;
use crate::approval::{ApprovalBook, ApprovalEntry, Approvals};
use crate::commands::{CommandAdmission, CommandBook, CommandContent, TakenCommand};
use crate::detector::{Detector, InvalidDetector, Outcome, Registration};
use crate::detectors::Detectors;
use crate::evidence::{DecisionCode, Evidence, EvidenceKind};
use crate::gate::{FaultGate, FaultPrerequisite, StartupGate, StartupPrerequisite};
use crate::hold::{
    CountersExhausted, Emitter, Emitters, FAULT, GAP, Hold, HoldChange, HoldId, HoldKey, HoldRequest, Holds,
    HoldsSnapshot, InvalidSnapshot, Reason, ReleaseRule, Restriction, SESSION, STARTUP, Source, TradingState,
};
use crate::principals::{Principals, RequiredRole, Role};
use crate::register::{ControlId, Mandatory, Register};
use crate::watch::DetectorSlot;

/// The next partition identity. It only tells emitter bundles apart within a process; nothing
/// saved or published holds it.
static NEXT_PARTITION: AtomicU64 = AtomicU64::new(1);

/// How many reconcile and release-hold commands are remembered when the configuration says nothing.
pub const DEFAULT_COMMAND_CAPACITY: NonZeroUsize = match NonZeroUsize::new(64) {
    Some(capacity) => capacity,
    None => unreachable!(),
};

/// The longest a reconcile or release-hold command may be valid, when the configuration says
/// nothing: one hour.
pub const DEFAULT_COMMAND_LIFETIME: Duration = Duration::from_secs(3600);

/// What the partition is built from. The register and principals are validated when they are made,
/// and [`Self::new`] checks the register against risk's rules, so this cannot hold an inactive
/// register, a risk rule without a control entry or a node nobody can recover.
#[derive(Debug, Clone)]
pub struct Config {
    register: Arc<Register>,
    principals: Arc<Principals>,
    /// The rules the register was checked against.
    policies: Arc<Policies>,
    holds: NonZeroUsize,
    detectors: Arc<Detectors>,
    approvals: Arc<Approvals>,
    commands: NonZeroUsize,
    command_lifetime: Duration,
    /// Which bundle of emitters the states built from this accept; zero is none.
    partition: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidConfig {
    #[error("the memory for the configured hold capacity cannot be reserved")]
    CapacityTooLarge,
    #[error("the register has no holds control")]
    NoHoldsControl,
    #[error("risk rule {} has no entry in the register", .rule.0)]
    UncoveredRule { rule: RuleId },
    #[error("the hold counters cannot be started")]
    Counters,
}

impl Config {
    /// `holds` is the most ordinary holds in force at once; the startup hold and the kernel's
    /// fault hold have slots of their own beside them. `policies` are the ones the node's risk
    /// engine is built from: every rule in them needs a register entry, so the register cannot be
    /// checked against less than risk enforces.
    ///
    /// # Errors
    /// A register with no holds control, or the first risk rule it does not cover.
    pub fn new(
        register: Arc<Register>,
        principals: Arc<Principals>,
        holds: NonZeroUsize,
        policies: &Policies,
    ) -> Result<Self, InvalidConfig> {
        if register.mandatory(Mandatory::Holds).is_none() {
            return Err(InvalidConfig::NoHoldsControl);
        }
        register
            .covers_rules(policies.rule_ids())
            .map_err(|rule| InvalidConfig::UncoveredRule { rule })?;
        Ok(Self {
            register,
            principals,
            policies: Arc::new(policies.clone()),
            holds,
            detectors: Arc::default(),
            approvals: Arc::default(),
            commands: DEFAULT_COMMAND_CAPACITY,
            command_lifetime: DEFAULT_COMMAND_LIFETIME,
            partition: 0,
        })
    }

    /// The same configuration with detectors: each registration's implementation is the one of its
    /// name whose version the register entry names. `lateness` is how late a detector's timer may
    /// fire before the node is halted.
    ///
    /// # Errors
    /// [`InvalidDetector`] for the first registration that cannot be activated.
    pub fn with_detectors(
        mut self,
        registrations: Vec<Registration>,
        implementations: &[Arc<dyn Detector>],
        lateness: Duration,
    ) -> Result<Self, InvalidDetector> {
        self.detectors = Arc::new(Detectors::new(
            &self.register,
            registrations,
            implementations,
            lateness,
        )?);
        Ok(self)
    }

    /// The same configuration with its approval policies. Without this call every order needs an
    /// approval and none can be asked for.
    #[must_use]
    pub fn with_approvals(mut self, approvals: Approvals) -> Self {
        self.approvals = Arc::new(approvals);
        self
    }

    /// The same configuration remembering at most `commands` reconcile and release-hold commands
    /// at once, each until its expiry. When it is full such a command is refused; no other is.
    #[must_use]
    pub fn with_command_capacity(mut self, commands: NonZeroUsize) -> Self {
        self.commands = commands;
        self
    }

    /// The same configuration refusing a reconcile or release-hold command whose expiry lies more
    /// than `lifetime` ahead of the turn's time. Without a bound a far expiry would keep its id
    /// for good and could fill the memory.
    #[must_use]
    pub fn with_command_lifetime(mut self, lifetime: Duration) -> Self {
        self.command_lifetime = lifetime;
        self
    }

    /// This configuration with a new partition identity, and the one bundle of emitters of it.
    /// Every state built from the returned configuration, such as the two banks of a node,
    /// accepts these emitters and no others.
    #[must_use]
    pub fn issue_emitters(mut self) -> (Self, Emitters) {
        self.partition = NEXT_PARTITION.fetch_add(1, Ordering::Relaxed);
        let emitters = Emitters::of(&self.register, self.partition);
        (self, emitters)
    }

    /// Whether [`Self::issue_emitters`] gave this configuration its partition identity.
    #[must_use]
    pub fn is_issued(&self) -> bool {
        self.partition != 0
    }

    #[must_use]
    pub fn register(&self) -> &Register {
        &self.register
    }

    #[must_use]
    pub fn principals(&self) -> &Principals {
        &self.principals
    }

    /// The rules the register was checked against, which risk must enforce.
    #[must_use]
    pub fn policies(&self) -> &Arc<Policies> {
        &self.policies
    }

    #[must_use]
    pub fn holds(&self) -> NonZeroUsize {
        self.holds
    }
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
    /// Only the control or rule a hold belongs to asks for its condition release.
    #[error("the hold belongs to another source")]
    NotOwner,
    /// A condition hold is not an operator's to release, an operator hold not the condition's.
    #[error("the hold's release rule does not allow this kind of release")]
    WrongRule,
    #[error("the principal may not release a hold at this scope")]
    NotAuthorised,
    #[error("the startup hold's prerequisite {0:?} is not met")]
    StartupNotReady(StartupPrerequisite),
    #[error("the fault hold's prerequisite {0:?} is not met")]
    FaultNotReady(FaultPrerequisite),
    /// The startup or fault hold's evidence lacks execution's own order report: it has not
    /// ended, or it ended incomplete or differing, for at least one account.
    #[error("execution's order report has not ended complete and agreeing")]
    OrderReportNotAgreed,
    /// The startup hold stays while the audit log's own hold is in force: the log is not watched
    /// or not healthy.
    #[error("the audit log is not healthy")]
    AuditLogUnhealthy,
    /// The control responsible for the hold has not run successfully since it last asked for it.
    #[error("the hold's condition has not been shown to clear")]
    ConditionNotCleared,
    /// A kill's hold is released only by [`ControlsState::release_kill`], once no order of its
    /// scope may still be open.
    #[error("an order of the killed scope may still be open")]
    SweepIncomplete,
    /// An overdue fee's hold is released only by [`ControlsState::release_overdue_fees`].
    #[error("a fee of the account is still overdue")]
    FeesUnresolved,
    #[error("the account has no agreeing reconciliation since the hold last asked for it")]
    AccountNotReconciled,
    /// A breach's hold is released only by [`ControlsState::release_breach`], once nothing of
    /// its rule is broken or unknown at its scope.
    #[error("the limit is still broken, or its value cannot be known")]
    LimitBroken,
    #[error("the venue session has not been restored since it was last lost")]
    SessionNotRestored,
    #[error("no reconciliation asked for since the interruption agrees, or an order is unknown")]
    InterruptionNotReconciled,
}

impl From<ReleaseError> for DecisionCode {
    fn from(error: ReleaseError) -> Self {
        match error {
            ReleaseError::UnknownHold => Self::ReleaseUnknownHold,
            ReleaseError::NotOwner => Self::ReleaseNotOwner,
            ReleaseError::WrongRule => Self::ReleaseWrongRule,
            ReleaseError::NotAuthorised => Self::ReleaseNotAuthorised,
            ReleaseError::StartupNotReady(StartupPrerequisite::Reconciliation) => {
                Self::ReleaseStartupNotReconciled
            }
            ReleaseError::StartupNotReady(StartupPrerequisite::DataUsable) => {
                Self::ReleaseStartupDataUnusable
            }
            ReleaseError::StartupNotReady(StartupPrerequisite::SessionUsable) => {
                Self::ReleaseStartupSessionUnusable
            }
            ReleaseError::StartupNotReady(StartupPrerequisite::ActivationApproved) => {
                Self::ReleaseStartupNotApproved
            }
            ReleaseError::FaultNotReady(FaultPrerequisite::Reconciliation) => Self::ReleaseFaultNotReconciled,
            ReleaseError::FaultNotReady(FaultPrerequisite::InputsResolved) => {
                Self::ReleaseFaultInputsUnresolved
            }
            ReleaseError::FaultNotReady(FaultPrerequisite::TimersResumed) => {
                Self::ReleaseFaultTimersSuspended
            }
            ReleaseError::OrderReportNotAgreed
            | ReleaseError::StartupNotReady(StartupPrerequisite::OrderReport)
            | ReleaseError::FaultNotReady(FaultPrerequisite::OrderReport) => {
                Self::ReleaseOrderReportNotAgreed
            }
            ReleaseError::AuditLogUnhealthy => Self::ReleaseStartupAuditLog,
            ReleaseError::ConditionNotCleared => Self::ReleaseConditionNotCleared,
            ReleaseError::SweepIncomplete => Self::ReleaseSweepIncomplete,
            ReleaseError::FeesUnresolved => Self::ReleaseFeesUnresolved,
            ReleaseError::AccountNotReconciled => Self::ReleaseAccountNotReconciled,
            ReleaseError::LimitBroken => Self::ReleaseLimitBroken,
            ReleaseError::SessionNotRestored => Self::ReleaseSessionNotRestored,
            ReleaseError::InterruptionNotReconciled => Self::ReleaseInterruptionNotReconciled,
        }
    }
}

/// A release attempt: what it did or why not, and the evidence either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseDecision {
    pub result: Result<HoldChange, ReleaseError>,
    pub evidence: Evidence,
}

/// Why a request for a hold was not applied. Nothing changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PlaceError {
    /// The table of ordinary holds is full. The caller faults the turn: a hold is never dropped.
    #[error("the hold table is full")]
    Full,
    /// Only the kernel places the startup and fault holds, and only through their own paths.
    #[error("the kernel's reasons are not for a request")]
    KernelOnly,
    /// The emitter's control or risk rule is not in this partition's register.
    #[error("the source of the hold is not in the register")]
    UnknownSource,
    /// The request was built by another emitter than the one placing it.
    #[error("the request was not built by this emitter")]
    ForeignRequest,
    /// The emitter is of another partition's bundle.
    #[error("the emitter belongs to another controls state")]
    ForeignEmitter,
    /// A hold id or the permission epoch cannot advance.
    #[error(transparent)]
    Exhausted(#[from] CountersExhausted),
    /// Only a hold of a control or a limit can have its condition clear.
    #[error("a hold of this source can only be released by an operator")]
    ReleaseRule,
    #[error("the principal may not halt or restrict at this scope")]
    NotAuthorised,
    /// Only [`ControlsState::kill`] places a kill's hold.
    #[error("a kill's hold is placed only by the kill switch")]
    KillOnly,
    #[error("an overdue fee's hold is a control's operator-released halt of one account")]
    OverdueFeeHold,
    #[error("a breach's hold is a limit's or a control's and only an operator releases it")]
    BreachHold,
    #[error("the audit log's hold is placed only from the audit log's own state")]
    AuditLogOnly,
}

/// What controls reads of the orders before it releases a kill's hold. The owner of the orders
/// implements it; controls keeps no copy of them.
pub trait SweptOrders {
    /// Whether every order of `scope` is closed at the venue, or was never sent, with no command
    /// of unknown outcome.
    fn resolved(&self, scope: RiskScope) -> bool;
}

/// What controls reads of an account's accounting before it releases an overdue fee's hold. The
/// owners of the book and of reconciliation implement it; controls keeps no copy.
pub trait AccountAccounting {
    /// Whether no fee of `account` is still waiting past its deadline.
    fn fees_resolved(&self, account: &Scope) -> bool;

    /// Whether a complete, aligned reconciliation of `account` with a cutoff after `since`
    /// agreed with the book, and nothing since has made it out of date. Without one, say no.
    fn reconciled_since(&self, account: &Scope, since: Timestamp) -> bool;
}

/// What controls asks of risk before it releases a breach's hold. The owner of the limits
/// implements it; controls recalculates none of them.
pub trait BrokenLimits {
    /// Whether anything of `rule` (none: cash, of the account `scope` names) stands at `scope`:
    /// a broken limit, or a value that cannot be known. When it cannot be judged, say yes.
    fn stands(&self, rule: Option<RuleId>, scope: RiskScope) -> bool;
}

/// A kill switch that abandons the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KillError<E: std::error::Error> {
    #[error(transparent)]
    Place(#[from] PlaceError),
    #[error("the output refused a value: {0}")]
    Output(E),
}

/// A durable image of a partition's logical state, from [`ControlsState::snapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlsSnapshot {
    pub holds: HoldsSnapshot,
    /// In register order.
    pub last_runs: Vec<LastRun>,
    pub startup: StartupGate,
    pub fault: FaultGate,
    /// When the venue session was first reported up since it was last lost.
    pub session_restored: Option<Timestamp>,
    /// Whether the startup hold has been released in this stream: see
    /// [`ControlsState::startup_released`].
    pub startup_released: bool,
    /// In ascending detector id order.
    pub detectors: Vec<DetectorSlot>,
    pub next_finding: u64,
    /// The approval table, slot by slot.
    pub approvals: Vec<Option<ApprovalEntry>>,
    pub next_approval: u64,
    /// The deadline of the approval timer.
    pub approval_timer: Option<Timestamp>,
    /// The commands taken, slot by slot.
    pub commands: Vec<Option<TakenCommand>>,
}

/// What controls decided about an operator command in one turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommandVerdict {
    turn: u64,
    id: CommandId,
    carried: bool,
}

/// The controls engine's partition: holds in force, the control register's live side and the
/// release prerequisites. Everything is sized by [`Config`] at construction; nothing grows, and
/// [`State::copy_from`] replaces all of it without allocating, even when full.
///
/// The node starts halted: construction places the startup hold, which only an authorised
/// operator releases and only once every [`StartupPrerequisite`] is recorded as met.
#[derive(Debug)]
pub struct ControlsState {
    /// From the configuration; the same in both banks and not copied.
    partition: u64,
    pub(crate) register: Arc<Register>,
    principals: Arc<Principals>,
    pub(crate) policies: Arc<Approvals>,
    pub(crate) approvals: ApprovalBook,
    commands: CommandBook,
    command_lifetime: Duration,
    /// The holds control, whose id and version stamp this partition's own evidence.
    pub(crate) holds_control: (ControlId, u32),
    pub(crate) holds: Holds,
    pub(crate) last_runs: Vec<LastRun>,
    pub(crate) startup: StartupGate,
    fault: FaultGate,
    session_restored: Option<Timestamp>,
    /// Set when the startup hold is released; a start never clears it.
    startup_released: bool,
    pub(crate) detectors: Arc<Detectors>,
    /// Beside each detector.
    pub(crate) slots: Vec<DetectorSlot>,
    /// Where one evaluation writes, sized for the largest. Not part of the state.
    pub(crate) outcomes: Vec<Outcome>,
    /// The verdict of the turn that last judged an operator command. Not part of the saved state.
    command_verdict: Option<CommandVerdict>,
    pub(crate) next_finding: u64,
    /// What [`Self::snapshot`] refreshes and returns.
    image: ControlsSnapshot,
}

/// A node-wide halt of the kernel's, which only an operator releases.
fn kernel_halt(reason: Reason) -> HoldRequest {
    HoldRequest {
        key: HoldKey {
            source: Source::Kernel,
            scope: RiskScope::Node,
            reason,
        },
        restriction: Restriction::Halt,
        release: ReleaseRule::Operator,
    }
}

/// Zeroed state and no armed timer for each detector.
fn detector_slots(detectors: &Detectors) -> Option<Vec<DetectorSlot>> {
    let mut slots = Vec::new();
    slots.try_reserve_exact(detectors.entries().len()).ok()?;
    for entry in detectors.entries() {
        let mut state = Vec::new();
        state.try_reserve_exact(entry.state_bytes).ok()?;
        state.resize(entry.state_bytes, 0);
        slots.push(DetectorSlot {
            state_schema_version: entry.state_schema_version,
            state,
            armed: None,
        });
    }
    Some(slots)
}

/// Both sides come from one configuration, so the lengths agree.
fn copy_slots(into: &mut [DetectorSlot], from: &[DetectorSlot]) {
    for (into, from) in into.iter_mut().zip(from) {
        into.state_schema_version = from.state_schema_version;
        into.state.clone_from(&from.state);
        into.armed = from.armed;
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
        holds
            .place_reserved(
                STARTUP,
                kernel_halt(Reason::Startup),
                Timestamp::from_unix_nanos(i64::MIN),
            )
            .map_err(|_| InvalidConfig::Counters)?;
        let slots = detector_slots(&config.detectors).ok_or(InvalidConfig::CapacityTooLarge)?;
        let approvals =
            ApprovalBook::with_slots(config.approvals.capacity()).ok_or(InvalidConfig::CapacityTooLarge)?;
        let commands =
            CommandBook::with_slots(config.commands.get()).ok_or(InvalidConfig::CapacityTooLarge)?;
        let mut outcomes = Vec::new();
        outcomes
            .try_reserve_exact(
                config
                    .detectors
                    .entries()
                    .iter()
                    .map(|entry| entry.max_findings)
                    .max()
                    .unwrap_or(0),
            )
            .map_err(|_| InvalidConfig::CapacityTooLarge)?;
        let image = ControlsSnapshot {
            detectors: detector_slots(&config.detectors).ok_or(InvalidConfig::CapacityTooLarge)?,
            next_finding: 0,
            approvals: ApprovalBook::with_slots(config.approvals.capacity())
                .ok_or(InvalidConfig::CapacityTooLarge)?
                .slots,
            next_approval: 0,
            approval_timer: None,
            commands: CommandBook::with_slots(config.commands.get())
                .ok_or(InvalidConfig::CapacityTooLarge)?
                .slots,
            holds: holds.snapshot(),
            last_runs: last_runs.clone(),
            startup: StartupGate::default(),
            fault: FaultGate::default(),
            session_restored: None,
            startup_released: false,
        };
        Ok(Self {
            partition: config.partition,
            register: Arc::clone(&config.register),
            principals: Arc::clone(&config.principals),
            policies: Arc::clone(&config.approvals),
            approvals,
            commands,
            command_lifetime: config.command_lifetime,
            holds_control,
            holds,
            last_runs,
            startup: StartupGate::default(),
            fault: FaultGate::default(),
            session_restored: None,
            startup_released: false,
            detectors: Arc::clone(&config.detectors),
            slots,
            outcomes,
            command_verdict: None,
            next_finding: 0,
            image,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        self.holds.copy_from(&source.holds);
        self.last_runs.copy_from_slice(&source.last_runs);
        self.startup = source.startup;
        self.fault = source.fault;
        self.session_restored = source.session_restored;
        self.startup_released = source.startup_released;
        copy_slots(&mut self.slots, &source.slots);
        self.next_finding = source.next_finding;
        self.approvals.copy_from(&source.approvals);
        self.commands.copy_from(&source.commands);
        self.command_verdict = source.command_verdict;
    }
}

impl ControlsState {
    /// A new partition and the one bundle of its emitters. Use this for the partition that places
    /// holds; the [`State`] constructor makes copies for banks and has none.
    ///
    /// # Errors
    /// See [`InvalidConfig`].
    pub fn new(config: &Config) -> Result<(Self, Emitters), InvalidConfig> {
        let (config, emitters) = config.clone().issue_emitters();
        Ok((Self::try_new(&config)?, emitters))
    }

    pub(crate) fn principals(&self) -> &Principals {
        &self.principals
    }

    /// Whether `emitter` is of another bundle than the one this state's configuration issued. A
    /// state of a configuration that issued none has no identity to compare.
    fn foreign(&self, emitter: &Emitter) -> bool {
        self.partition != 0 && emitter.partition() != self.partition
    }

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

    /// Asks for a hold on behalf of a control, a limit or a strategy. `request` must have been
    /// built by `emitter`, and the emitter's control or rule must be in this register; only a
    /// control or a limit may ask for a hold that its condition releases. A repeat of a hold's
    /// key updates it and is counted; a source can only update its own holds, because the source
    /// is part of the key.
    ///
    /// # Errors
    /// [`PlaceError`]: a request of another emitter, a source not in the register, a reason that
    /// is the kernel's, a release rule the source cannot have, no free ordinary slot, or a counter
    /// that cannot advance. Nothing changes.
    pub fn place(
        &mut self,
        emitter: &Emitter,
        request: HoldRequest,
        now: Timestamp,
    ) -> Result<HoldChange, PlaceError> {
        if self.foreign(emitter) {
            return Err(PlaceError::ForeignEmitter);
        }
        if request.key.source != emitter.source() {
            return Err(PlaceError::ForeignRequest);
        }
        if matches!(
            request.key.reason,
            Reason::Startup | Reason::Fault(_) | Reason::SessionLost | Reason::IngressGap
        ) {
            return Err(PlaceError::KernelOnly);
        }
        if request.key.reason == Reason::Kill {
            return Err(PlaceError::KillOnly);
        }
        if request.key.reason == Reason::FeeOverdue
            && !(matches!(request.key.source, Source::Control(_))
                && matches!(request.key.scope, RiskScope::Account(_))
                && request.restriction == Restriction::Halt
                && request.release == ReleaseRule::Operator)
        {
            return Err(PlaceError::OverdueFeeHold);
        }
        // So `release_by_operator` and `release_condition` cannot lift it without asking risk.
        if request.key.reason == Reason::Breach
            && !(matches!(request.key.source, Source::Control(_) | Source::Limit(_))
                && request.release == ReleaseRule::Operator)
        {
            return Err(PlaceError::BreachHold);
        }
        if request.key.reason == Reason::AuditLog {
            return Err(PlaceError::AuditLogOnly);
        }
        let conditional = match emitter.source() {
            Source::Control(control) => {
                self.register.get(control).ok_or(PlaceError::UnknownSource)?;
                true
            }
            Source::Limit(rule) => {
                self.register.for_rule(rule).ok_or(PlaceError::UnknownSource)?;
                true
            }
            Source::Strategy => false,
            Source::Operator | Source::Kernel => return Err(PlaceError::UnknownSource),
        };
        if !conditional && request.release == ReleaseRule::Condition {
            return Err(PlaceError::ReleaseRule);
        }
        self.holds.place(request, now)
    }

    /// Whether `principal` holds what `required` asks for at one of `scopes`.
    #[must_use]
    pub fn operator_may(
        &self,
        principal: PrincipalTag,
        required: RequiredRole,
        scopes: &[RiskScope],
    ) -> bool {
        required.any_of().iter().any(|role| {
            scopes
                .iter()
                .any(|scope| self.principals.allows(principal, *role, *scope))
        })
    }

    /// An operator's hold at `scope`, released only by an operator. The principal needs the
    /// halt-and-cancel role at that scope.
    ///
    /// # Errors
    /// [`PlaceError::NotAuthorised`], or no free ordinary slot.
    pub fn place_by_operator(
        &mut self,
        scope: RiskScope,
        restriction: Restriction,
        principal: PrincipalTag,
        now: Timestamp,
    ) -> Result<HoldChange, PlaceError> {
        self.place_for_operator(scope, Reason::Operator, restriction, principal, now)
    }

    fn place_for_operator(
        &mut self,
        scope: RiskScope,
        reason: Reason,
        restriction: Restriction,
        principal: PrincipalTag,
        now: Timestamp,
    ) -> Result<HoldChange, PlaceError> {
        if !self.principals.allows(principal, Role::HaltCancel, scope) {
            return Err(PlaceError::NotAuthorised);
        }
        let request = HoldRequest {
            key: HoldKey {
                source: Source::Operator,
                scope,
                reason,
            },
            restriction,
            release: ReleaseRule::Operator,
        };
        self.holds.place(request, now)
    }

    /// The kill switch: places an operator-release halt at `scope` and publishes it. It cancels
    /// nothing. Whoever owns the orders starts the sweep from the published change, so no cancel
    /// can leave before the halt is committed. A repeated kill updates the same hold and
    /// publishes it again, which restarts the sweep.
    ///
    /// A principal without the halt-and-cancel role at `scope` gets `None`, with the refusal
    /// published and nothing changed. Call [`Self::sweep_approvals`] after a hold, as always.
    ///
    /// # Errors
    /// [`KillError`]: no free hold slot, a counter that cannot advance or the output's error.
    /// Discard the turn.
    pub fn kill<O: Output>(
        &mut self,
        scope: RiskScope,
        principal: PrincipalTag,
        now: Timestamp,
        out: &mut O,
    ) -> Result<Option<HoldChange>, KillError<O::Error>>
    where
        O::Error: std::error::Error,
    {
        let placed = self.place_for_operator(scope, Reason::Kill, Restriction::Halt, principal, now);
        let (kind, decision, change) = match placed {
            Ok(change) => (EvidenceKind::Halt, DecisionCode::Killed, Some(change)),
            Err(PlaceError::NotAuthorised) => {
                (EvidenceKind::Refusal, DecisionCode::PrincipalNotAllowed, None)
            }
            Err(error) => return Err(error.into()),
        };
        let evidence = Evidence {
            kind,
            control: self.holds_control.0,
            version: self.holds_control.1,
            phase: None,
            scope,
            cause: change.map(|change| change.hold.key.reason),
            decision,
            permission_epoch: self.holds.epoch(),
            rule_version: None,
            reference_revision: None,
            at: now,
        };
        match change {
            Some(change) => out.hold_changed(change, evidence),
            None => out.refused(evidence),
        }
        .map_err(KillError::Output)?;
        Ok(change)
    }

    /// An operator releases the kill's hold `id`. It needs the release role at the hold's scope,
    /// and `orders` must show that every order of that scope is resolved: a cancel that was only
    /// requested is not enough.
    pub fn release_kill(
        &mut self,
        id: HoldId,
        principal: PrincipalTag,
        orders: &impl SweptOrders,
        now: Timestamp,
    ) -> ReleaseDecision {
        let result = match self.holds.find(id) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if hold.key.reason != Reason::Kill => Err(ReleaseError::WrongRule),
            Some(hold)
                if !self
                    .principals
                    .allows(principal, Role::ReleaseHold, hold.key.scope) =>
            {
                Err(ReleaseError::NotAuthorised)
            }
            Some(hold) if !orders.resolved(hold.key.scope) => Err(ReleaseError::SweepIncomplete),
            Some(_) => Ok(()),
        };
        self.finish_release(id, result, now)
    }

    /// An operator releases an overdue fee's hold `id`. It needs the release role at the
    /// account, `accounting` showing that no fee of the account is still overdue, and a
    /// reconciliation of the account that agreed after the hold last asked for it. The booking
    /// of a late fee alone releases nothing.
    pub fn release_overdue_fees(
        &mut self,
        id: HoldId,
        principal: PrincipalTag,
        accounting: &impl AccountAccounting,
        now: Timestamp,
    ) -> ReleaseDecision {
        let result = match self.holds.find(id) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if hold.key.reason != Reason::FeeOverdue => Err(ReleaseError::WrongRule),
            Some(hold)
                if !self
                    .principals
                    .allows(principal, Role::ReleaseHold, hold.key.scope) =>
            {
                Err(ReleaseError::NotAuthorised)
            }
            Some(hold) => match hold.key.scope {
                RiskScope::Account(account) if !accounting.fees_resolved(&account) => {
                    Err(ReleaseError::FeesUnresolved)
                }
                RiskScope::Account(account) if !accounting.reconciled_since(&account, hold.updated_at) => {
                    Err(ReleaseError::AccountNotReconciled)
                }
                RiskScope::Account(_) => Ok(()),
                // Neither `place` nor `restore` makes one.
                RiskScope::Node | RiskScope::Strategy(_) | RiskScope::Instrument(_) => {
                    Err(ReleaseError::WrongRule)
                }
            },
        };
        self.finish_release(id, result, now)
    }

    /// An operator releases a breach's hold `id`. It needs the release role at the hold's
    /// scope, and `limits` must show that nothing of the hold's rule stands at that scope: for
    /// the hold of a control, which is cash's, the account's cash.
    pub fn release_breach(
        &mut self,
        id: HoldId,
        principal: PrincipalTag,
        limits: &impl BrokenLimits,
        now: Timestamp,
    ) -> ReleaseDecision {
        let result = match self.holds.find(id) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if hold.key.reason != Reason::Breach => Err(ReleaseError::WrongRule),
            Some(hold)
                if !self
                    .principals
                    .allows(principal, Role::ReleaseHold, hold.key.scope) =>
            {
                Err(ReleaseError::NotAuthorised)
            }
            Some(hold) if limits.stands(breached_rule(hold), hold.key.scope) => {
                Err(ReleaseError::LimitBroken)
            }
            Some(_) => Ok(()),
        };
        self.finish_release(id, result, now)
    }

    /// Whether a breach's hold of `rule` (none for cash) at `scope` is in force and restricts
    /// at least as much as `restriction`. Risk asks before it reports a broken limit again.
    #[must_use]
    pub fn holds_breach(&self, rule: Option<RuleId>, scope: RiskScope, restriction: Restriction) -> bool {
        self.holds.iter().any(|hold| {
            hold.key.reason == Reason::Breach
                && hold.key.scope == scope
                && breached_rule(hold) == rule
                && hold.restriction >= restriction
        })
    }

    /// Whether the startup hold has ever been released in this stream. Starting the node again
    /// places the hold again but does not clear this: the stream's opening is over for good, and
    /// only a new stream opens again.
    #[must_use]
    pub fn startup_released(&self) -> bool {
        self.startup_released
    }

    /// The kernel starts or stops: place the node-wide start-up halt again, in its reserved
    /// slot, and require every start-up prerequisite anew. A venue session reported up before
    /// no longer counts as restored.
    ///
    /// # Errors
    /// [`CountersExhausted`] when a hold id or the epoch cannot advance. Nothing changes.
    pub fn apply_startup_hold(&mut self, now: Timestamp) -> Result<HoldChange, CountersExhausted> {
        let change = self
            .holds
            .place_reserved(STARTUP, kernel_halt(Reason::Startup), now)?;
        self.startup = StartupGate::default();
        self.session_restored = None;
        Ok(change)
    }

    /// The session with the node's venue was lost: place its node-wide halt in its reserved
    /// slot, or update it. The release then needs the session up again.
    ///
    /// # Errors
    /// [`CountersExhausted`] when a hold id or the epoch cannot advance. Nothing changes.
    pub fn apply_session_loss(&mut self, now: Timestamp) -> Result<HoldChange, CountersExhausted> {
        let change = self
            .holds
            .place_reserved(SESSION, kernel_halt(Reason::SessionLost), now)?;
        self.session_restored = None;
        Ok(change)
    }

    /// The session with the node's venue is up. After a loss this is where the reconciliation
    /// its release needs may begin; it releases nothing.
    pub fn record_session_restored(&mut self, now: Timestamp) {
        if self.holds.reserved(SESSION).is_some() {
            self.session_restored.get_or_insert(now);
        }
    }

    /// Inbound deliveries were lost: place the ingress gap's node-wide halt in its reserved
    /// slot, or update it.
    ///
    /// # Errors
    /// [`CountersExhausted`] when a hold id or the epoch cannot advance. Nothing changes.
    pub fn apply_gap_hold(&mut self, now: Timestamp) -> Result<HoldChange, CountersExhausted> {
        self.holds
            .place_reserved(GAP, kernel_halt(Reason::IngressGap), now)
    }

    /// An operator releases the hold `id` of a lost session or an ingress gap. It needs the
    /// release role at the node and, for a lost session, the session reported up since the last
    /// loss. `reconciled` is asked whether a reconciliation that started after the given time
    /// (that report, or the last gap) agrees, with no order of unknown outcome.
    pub fn release_interruption(
        &mut self,
        id: HoldId,
        principal: PrincipalTag,
        reconciled: impl FnOnce(Timestamp) -> bool,
        now: Timestamp,
    ) -> ReleaseDecision {
        let result = match self.holds.find(id) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if !matches!(hold.key.reason, Reason::SessionLost | Reason::IngressGap) => {
                Err(ReleaseError::WrongRule)
            }
            Some(hold)
                if !self
                    .principals
                    .allows(principal, Role::ReleaseHold, hold.key.scope) =>
            {
                Err(ReleaseError::NotAuthorised)
            }
            Some(hold) => {
                let since = if hold.key.reason == Reason::SessionLost {
                    self.session_restored.ok_or(ReleaseError::SessionNotRestored)
                } else {
                    Ok(hold.updated_at)
                };
                since.and_then(|since| {
                    reconciled(since)
                        .then_some(())
                        .ok_or(ReleaseError::InterruptionNotReconciled)
                })
            }
        };
        self.finish_release(id, result, now)
    }

    /// A turn failed with `code`: place the node-wide fault halt in its reserved slot, or update
    /// it, and require every fault prerequisite again before it can be released.
    ///
    /// # Errors
    /// [`CountersExhausted`] when a hold id or the epoch cannot advance. Nothing changes.
    pub fn apply_fault_hold(&mut self, code: u16, now: Timestamp) -> Result<HoldChange, CountersExhausted> {
        let request = HoldRequest {
            key: HoldKey {
                source: Source::Kernel,
                scope: RiskScope::Node,
                reason: Reason::Fault(code),
            },
            restriction: Restriction::Halt,
            release: ReleaseRule::Operator,
        };
        let change = self.holds.place_reserved(FAULT, request, now)?;
        self.fault = FaultGate::default();
        Ok(change)
    }

    /// The code of the fault hold, while it is in force.
    #[must_use]
    pub fn fault_hold(&self) -> Option<u16> {
        match self.holds.reserved(FAULT)?.key.reason {
            Reason::Fault(code) => Some(code),
            Reason::Startup
            | Reason::Operator
            | Reason::Strategy
            | Reason::Shutdown
            | Reason::Finding(_)
            | Reason::TimerLate
            | Reason::Kill
            | Reason::FeeOverdue
            | Reason::Breach
            | Reason::AuditLog
            | Reason::SessionLost
            | Reason::IngressGap => None,
        }
    }

    /// Records whether a prerequisite of releasing the startup hold is met now.
    pub fn record_startup(&mut self, prerequisite: StartupPrerequisite, met: bool) {
        self.startup.set(prerequisite, met);
    }

    /// Records whether a prerequisite of releasing the fault hold is met now.
    pub fn record_fault(&mut self, prerequisite: FaultPrerequisite, met: bool) {
        self.fault.set(prerequisite, met);
    }

    /// The control whose run shows a hold's condition: the source control, or the control that
    /// enforces the source rule.
    fn responsible_control(&self, hold: &Hold) -> Option<ControlId> {
        match hold.key.source {
            Source::Control(control) => Some(control),
            Source::Limit(rule) => self.register.for_rule(rule).map(|control| control.id),
            Source::Operator | Source::Strategy | Source::Kernel => None,
        }
    }

    /// Whether the responsible control ran and passed after the hold last asked for restriction.
    fn condition_cleared(&self, hold: &Hold) -> bool {
        self.responsible_control(hold)
            .and_then(|control| self.last_run(control))
            .is_some_and(|run| {
                run.result == Some(RunResult::Pass) && run.at.is_some_and(|at| at > hold.updated_at)
            })
    }

    /// The condition of the hold `id` cleared, asked for by the control or rule the hold belongs
    /// to. Only a hold whose rule is `Condition` is released, and only when its control has since
    /// run and passed: a cleared condition is evidence for that rule, not permission to release
    /// an operator hold, and another source's emitter cannot ask.
    pub fn release_condition(&mut self, emitter: &Emitter, id: HoldId, now: Timestamp) -> ReleaseDecision {
        let result = match self.holds.find(id) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if self.foreign(emitter) || hold.key.source != emitter.source() => {
                Err(ReleaseError::NotOwner)
            }
            // Only the audit log's own state releases its hold, not a recorded run.
            Some(hold) if hold.release != ReleaseRule::Condition || hold.key.reason == Reason::AuditLog => {
                Err(ReleaseError::WrongRule)
            }
            Some(hold) if !self.condition_cleared(hold) => Err(ReleaseError::ConditionNotCleared),
            Some(_) => Ok(()),
        };
        self.finish_release(id, result, now)
    }

    /// An operator releases the hold `id`, whose rule is `Operator`. The principal needs the
    /// release role at the hold's scope, and the startup and fault holds also need every one of
    /// their prerequisites. The startup hold also stays while the audit log's hold is in force.
    pub fn release_by_operator(
        &mut self,
        id: HoldId,
        principal: PrincipalTag,
        now: Timestamp,
    ) -> ReleaseDecision {
        let result = match self.holds.find(id) {
            None => Err(ReleaseError::UnknownHold),
            Some(hold) if hold.release != ReleaseRule::Operator => Err(ReleaseError::WrongRule),
            Some(hold)
                if !self
                    .principals
                    .allows(principal, Role::ReleaseHold, hold.key.scope) =>
            {
                Err(ReleaseError::NotAuthorised)
            }
            Some(hold) => match hold.key.reason {
                Reason::Startup => match self.startup.first_missing() {
                    Some(StartupPrerequisite::OrderReport) => Err(ReleaseError::OrderReportNotAgreed),
                    Some(missing) => Err(ReleaseError::StartupNotReady(missing)),
                    None if self.holds().any(|held| held.key.reason == Reason::AuditLog) => {
                        Err(ReleaseError::AuditLogUnhealthy)
                    }
                    None => Ok(()),
                },
                Reason::Fault(_) => match self.fault.first_missing() {
                    Some(FaultPrerequisite::OrderReport) => Err(ReleaseError::OrderReportNotAgreed),
                    Some(missing) => Err(ReleaseError::FaultNotReady(missing)),
                    None => Ok(()),
                },
                Reason::Operator
                | Reason::Strategy
                | Reason::Shutdown
                | Reason::Finding(_)
                | Reason::TimerLate => Ok(()),
                Reason::Breach | Reason::AuditLog | Reason::SessionLost | Reason::IngressGap => {
                    Err(ReleaseError::WrongRule)
                }
                Reason::Kill => Err(ReleaseError::SweepIncomplete),
                Reason::FeeOverdue => Err(ReleaseError::WrongRule),
            },
        };
        self.finish_release(id, result, now)
    }

    /// Record a refusal when a prerequisite checked by the caller is missing.
    /// This produces the same evidence as an internal refusal and never removes a hold.
    pub fn refuse_release(&mut self, id: HoldId, error: ReleaseError, now: Timestamp) -> ReleaseDecision {
        self.finish_release(id, Err(error), now)
    }

    fn finish_release(
        &mut self,
        id: HoldId,
        allowed: Result<(), ReleaseError>,
        now: Timestamp,
    ) -> ReleaseDecision {
        let (scope, cause) = self.holds.find(id).map_or((RiskScope::Node, None), |hold| {
            (hold.key.scope, Some(hold.key.reason))
        });
        let result = allowed.and_then(|()| self.holds.remove(id).ok_or(ReleaseError::UnknownHold));
        if matches!(result, Ok(change) if matches!(change.hold.key.reason, Reason::Fault(_))) {
            self.fault = FaultGate::default();
        }
        if matches!(result, Ok(change) if change.hold.key.reason == Reason::Startup) {
            self.startup_released = true;
        }
        if matches!(result, Ok(change) if change.hold.key.reason == Reason::SessionLost) {
            self.session_restored = None;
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
                scope,
                cause,
                decision,
                permission_epoch: self.holds.epoch(),
                rule_version: None,
                reference_revision: None,
                at: now,
            },
        }
    }

    /// The logical state, to be written durably and given back to [`Self::restore`] after a
    /// restart. Holds, epochs, last runs and the release prerequisites are all in it. It is
    /// refreshed in a buffer made at construction, so taking it never allocates.
    pub fn snapshot(&mut self) -> &ControlsSnapshot {
        // Taken out so that the rest of the state can be read while it is written.
        let mut image = std::mem::take(&mut self.image);
        self.save_into(&mut image);
        self.image = image;
        &self.image
    }

    /// Room for the largest snapshot of this partition, to reserve once and pass to
    /// [`Self::save_into`].
    #[must_use]
    pub fn empty_snapshot(&self) -> ControlsSnapshot {
        self.image.clone()
    }

    /// [`Self::snapshot`] into `out`, without allocating if `out` came from
    /// [`Self::empty_snapshot`].
    pub fn save_into(&self, out: &mut ControlsSnapshot) {
        self.holds.snapshot_into(&mut out.holds);
        out.last_runs.clone_from(&self.last_runs);
        out.startup = self.startup;
        out.fault = self.fault;
        out.session_restored = self.session_restored;
        out.startup_released = self.startup_released;
        if out.detectors.len() == self.slots.len() {
            // Keeps each detector's storage, which cloning a slot would not.
            copy_slots(&mut out.detectors, &self.slots);
        } else {
            out.detectors.clone_from(&self.slots);
        }
        out.next_finding = self.next_finding;
        out.approvals.clone_from(&self.approvals.slots);
        out.next_approval = self.approvals.next;
        out.approval_timer = self.approvals.armed;
        out.commands.clone_from(&self.commands.slots);
    }

    /// Rebuilds a partition from a snapshot made under the same register and capacity, with a new
    /// bundle of emitters: whoever restores takes the place of the code that held the old ones.
    ///
    /// # Errors
    /// A snapshot of another size, or one no partition could have produced.
    pub fn restore(
        config: &Config,
        snapshot: &ControlsSnapshot,
    ) -> Result<(Self, Emitters), InvalidSnapshot> {
        let (config, emitters) = config.clone().issue_emitters();
        let mut state = Self::try_new(&config).map_err(|_| InvalidSnapshot::Shape)?;
        state.load(snapshot)?;
        Ok((state, emitters))
    }

    /// Replaces this partition with a snapshot made under the same register and capacity,
    /// keeping its identity: the bundle its configuration issued stays the one it accepts.
    /// Nothing is allocated. For a node that restores its own banks.
    ///
    /// # Errors
    /// A snapshot of another size, or one no partition could have produced. Nothing changes.
    pub fn load(&mut self, snapshot: &ControlsSnapshot) -> Result<(), InvalidSnapshot> {
        let detectors_fit = snapshot.detectors.len() == self.slots.len()
            && snapshot.detectors.iter().zip(&self.slots).all(|(saved, slot)| {
                saved.state_schema_version == slot.state_schema_version
                    && saved.state.len() == slot.state.len()
            });
        if snapshot.last_runs.len() != self.last_runs.len()
            || snapshot.approvals.len() != self.approvals.slots.len()
            || snapshot.commands.len() != self.commands.slots.len()
            || !detectors_fit
        {
            return Err(InvalidSnapshot::Shape);
        }
        for (at, entry) in snapshot.approvals.iter().enumerate() {
            let Some(entry) = entry else { continue };
            if entry.number >= snapshot.next_approval {
                return Err(InvalidSnapshot::Counters);
            }
            let twin = snapshot
                .approvals
                .iter()
                .take(at)
                .flatten()
                .any(|other| other.number == entry.number);
            if twin {
                return Err(InvalidSnapshot::Duplicate);
            }
        }
        for (at, taken) in snapshot.commands.iter().enumerate() {
            let Some(taken) = taken else { continue };
            if snapshot
                .commands
                .iter()
                .take(at)
                .flatten()
                .any(|other| other.id == taken.id)
            {
                return Err(InvalidSnapshot::Duplicate);
            }
        }
        // The start-up hold is only ever out of its slot once it was released, so a state with
        // neither would reopen the opening of the stream.
        if !snapshot.startup_released && snapshot.holds.slots.get(STARTUP).is_none_or(Option::is_none) {
            return Err(InvalidSnapshot::ReservedSlot);
        }
        // The last check, and it writes only if it passes.
        self.holds.load(&snapshot.holds)?;
        self.last_runs.copy_from_slice(&snapshot.last_runs);
        self.startup = snapshot.startup;
        self.fault = snapshot.fault;
        self.session_restored = snapshot.session_restored;
        self.startup_released = snapshot.startup_released;
        copy_slots(&mut self.slots, &snapshot.detectors);
        self.approvals.slots.clone_from(&snapshot.approvals);
        self.approvals.next = snapshot.next_approval;
        self.approvals.armed = snapshot.approval_timer;
        self.commands.slots.clone_from(&snapshot.commands);
        self.command_verdict = None;
        self.next_finding = snapshot.next_finding;
        Ok(())
    }

    /// Takes or refuses a reconcile or release-hold command, after `now` has forgotten the commands
    /// that expired by it. An expiry more than the configured lifetime ahead of `now` is
    /// [`CommandAdmission::TooLong`] and not remembered. The same id with the same content and the
    /// same expiry is a duplicate, with another content or another expiry a conflict, and a new id
    /// is taken only while there is room. A command taken is remembered whether or not it then has
    /// an effect. Call it once a command is found fresh and permitted, and leave halts, kills and
    /// cancels out of it.
    pub fn admit_command(
        &mut self,
        id: CommandId,
        content: CommandContent,
        expires_at: Timestamp,
        now: Timestamp,
    ) -> CommandAdmission {
        if expires_at > now.plus(self.command_lifetime) {
            return CommandAdmission::TooLong;
        }
        self.commands.admit(id, content, expires_at, now)
    }

    /// Records whether the command `id`, which controls judged in `turn`, is to be carried out by
    /// the engines that handle it after controls in that turn.
    pub fn set_command_verdict(&mut self, turn: u64, id: CommandId, carried: bool) {
        self.command_verdict = Some(CommandVerdict { turn, id, carried });
    }

    /// Whether controls judged the command `id` fit to be carried out in `turn`. A verdict of
    /// another turn never answers true. The node fixes the order that makes this meaningful:
    /// controls handles an operator input before execution does, in the same turn.
    #[must_use]
    pub fn command_carried(&self, turn: u64, id: CommandId) -> bool {
        self.command_verdict
            == Some(CommandVerdict {
                turn,
                id,
                carried: true,
            })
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
        let held = self.blocking_hold(&owner, order.reduces_exposure());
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

    /// The strictest hold that stops an order of `owner`.
    pub(crate) fn blocking_hold(&self, owner: &Owner, reduces_exposure: bool) -> Option<Hold> {
        self.holds
            .strictest(owner)
            .copied()
            .filter(|hold| match hold.restriction {
                Restriction::Halt => true,
                Restriction::ReduceOnly => !reduces_exposure,
            })
    }

    /// Records the last run of the control `emitter` acts for: its own, or the control that
    /// enforces its rule. Returns false for a strategy's emitter or one this register does not
    /// know. No source can record another's pass.
    pub fn record_run(&mut self, emitter: &Emitter, run: LastRun) -> bool {
        if self.foreign(emitter) {
            return false;
        }
        let control = match emitter.source() {
            Source::Control(control) => Some(control),
            Source::Limit(rule) => self.register.for_rule(rule).map(|entry| entry.id),
            Source::Operator | Source::Strategy | Source::Kernel => None,
        };
        match control
            .and_then(|control| self.register.position(control))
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

/// The rule of a breach's hold: none for the hold of a control, which is cash's.
fn breached_rule(hold: &Hold) -> Option<RuleId> {
    match hold.key.source {
        Source::Limit(rule) => Some(rule),
        Source::Control(_) | Source::Operator | Source::Strategy | Source::Kernel => None,
    }
}
