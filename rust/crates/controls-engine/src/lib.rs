//! The controls engine's state: the control register, the holds that restrict trading and the
//! evidence each decision leaves.
//!
//! # The register
//!
//! [`Register::new`] validates the list of controls and risk rules and is the only way to make
//! one, so a register that exists is one a node may activate: ids are unique, every control has
//! an owner and an enforcer that can enforce it, the mandatory preventative controls are each
//! present once, and every control that needs test evidence has a passing test of the very
//! version configured. A test of another version, or none, prevents activation; nothing here
//! invents evidence from a setting.
//!
//! # Holds
//!
//! A hold has a source, a scope (the node, an account, a strategy or an instrument), a reason,
//! a restriction (`ReduceOnly` or `Halt`) and a release rule: its [`ReleaseRule::Condition`]
//! clears, or an authorised operator releases it. Trading at a scope is the strictest hold of
//! the node and of that scope. A repeat request with the same key updates the hold and is
//! counted rather than placed again.
//!
//! [`ControlsState`] is a [`cache::State`] partition sized by [`Config`]; nothing grows after
//! construction and `copy_from` never allocates. The node starts halted: construction places a
//! startup hold in a slot of its own, and a failed turn places the kernel's fault hold in
//! another, so neither can be crowded out by ordinary holds.
//!
//! Release prerequisites: the startup hold needs an authorised principal and every
//! [`StartupPrerequisite`] (reconciliation, the order report, usable data, a usable session,
//! activation approval) recorded as met, and stays while the audit log's own hold is in force; the fault hold needs an authorised principal and every [`FaultPrerequisite`]
//! (reconciliation, the order report, resolved inputs, resumed timers), all cleared again by each new fault. A hold
//! is released by its [`HoldId`], never by its key, so a late release of a hold that is gone
//! cannot remove its successor. A condition releases only a `Condition` hold, and only after the
//! responsible control ran and passed since the hold last asked for restriction. The hold of a
//! broken limit ([`Reason::Breach`]) is released only by [`ControlsState::release_breach`], once
//! the owner of the limits ([`BrokenLimits`]) says that nothing of its rule stands. Every attempt,
//! allowed or refused, returns [`Evidence`].
//!
//! Who may ask: [`ControlsState::place`], [`ControlsState::record_run`] and
//! [`ControlsState::release_condition`] take the [`Emitter`] of the control, rule or strategy
//! concerned, so a source updates only its own holds, records only its own runs and releases only
//! its own holds, and never speaks in the kernel's name; an operator's hold goes through
//! [`ControlsState::place_by_operator`] with the halt-and-cancel role at its scope.
//!
//! A hold id is never reused: a counter that cannot go up refuses the placement
//! ([`CountersExhausted`]), and a snapshot whose next id is not above every id in it, or whose
//! ids repeat, is refused on restore.
//!
//! Each placement or stricter update bumps the permission epoch and stamps the hold with it;
//! [`ControlsState::restricted_since`] tells whether a clearance given earlier is now stale. A
//! released hold still makes older clearances stale: the table remembers what each freed slot
//! last restricted, and once a slot is reused every clearance older than that is stale.
//! [`ControlsState::snapshot`] and [`ControlsState::restore`] carry the whole state across a
//! restart; taking one refreshes a buffer made at construction and never allocates. A node that
//! restores its own banks uses [`ControlsState::load`], which keeps the partition's identity and
//! with it the emitters its configuration issued.
//!
//! # Operator commands
//!
//! Each needs a role of its principal at its scope: a halt and a kill the halt-and-cancel role, a
//! release the release role. A cancel and a reconciliation are carried out by another engine, so
//! its composition asks [`ControlsState::operator_may`] first.
//!
//! # Orders
//!
//! [`ControlsState::decide`] reads a [`risk_engine::PassedOrder`] against the holds: a halt
//! refuses it, reduce-only refuses it unless risk proved it reduces exposure. It does not
//! recalculate risk's rules.
//!
//! # Operator commands taken
//!
//! A reconcile or a release-hold command is carried out once. [`ControlsState::admit_command`]
//! remembers its id, [`CommandContent`] and expiry until that expiry: the same id with the same
//! content and expiry is a [`CommandAdmission::Duplicate`], with another content or expiry a
//! [`CommandAdmission::Conflict`], and a new id is taken only while the memory has room
//! ([`Config::with_command_capacity`]) and its expiry is within the longest lifetime
//! ([`Config::with_command_lifetime`]). A command is remembered when taken, whether or not it then
//! has an effect, so "once" holds while the command is valid: after its expiry the same id may be
//! taken again. The memory is preallocated, copied, saved and restored with the partition. Halts,
//! kills and cancels are not remembered. Whether a command is stale is the caller's to judge
//! before it asks.
//!
//! # Both barriers
//!
//! The mandatory checks are startup reconciliation, the holds, the calendar's coverage, the exact
//! session phase with its entry interval and cut-off, and a usable reference price. A proven
//! reduction needs no reference. [`ControlsState::permission`] is the first barrier, per phase;
//! [`ControlsState::clear`] is the final one and alone makes a [`ClearedOrder`], consuming risk's
//! proof; [`ControlsState::recheck`] repeats it before the command leaves the turn.
//!
//! # Approvals
//!
//! [`Approvals`] gives each scope one policy: [`ApprovalPolicy::EachOrder`] (the default),
//! `EachActivation` or `None`; the strictest of the covering rules applies, and `None` removes
//! only this discretionary step. Call [`ControlsState::submit`] with each passed order: it
//! clears it, or consumes the proof into a durable request and returns an [`AwaitingOrder`] for
//! execution to record as waiting. [`ControlsState::decide_approval`] checks the principal, the
//! request's identity, its permission epoch and its expiry. After an approval, risk rechecks the
//! stored proposal against the current state with its existing reservation, and `submit` takes
//! the fresh proof through every check again. Duplicates change nothing; a contradicting second
//! decision is a finding with a halt. A denial, an expiry, a failed recheck or an intervening
//! restrictive hold ends the request, published as an [`ApprovalRecord`] on which execution
//! closes the order and risk releases it. An order closed by another path, such as a cancel while
//! it waits, is reported with [`ControlsState::order_closed`], which publishes the withdrawal of
//! its request. An approval is void at the earlier of the request's expiry and the decision's,
//! and the final barrier refuses a command that would leave after that. [`ControlsState::sweep_approvals`] ends what time and
//! holds have ended and asks for missing activations, which are granted for one permission
//! epoch: a new restrictive hold or [`ControlsState::restart_approvals`] ends them.
//!
//! # Detectors
//!
//! A [`Detector`] reads and finds; it cannot hold, release, clear or send. Detectors are given to
//! [`Config::with_detectors`] and run in ascending id order through [`ControlsState::observe`] and
//! [`ControlsState::fire_detector`]. Each has a detective register entry that controls enforces,
//! which holds its version, test evidence and timer period, and one timer. Controls checks each
//! finding against the registered scopes and restriction, records it and places or updates the
//! hold of (detector, scope, reason). A cleared condition releases only a condition hold of that
//! key. A detector that fails, finds more than its capacity or asks for what it is not
//! registered for fails the turn. Its state is preallocated bytes in this partition, so it is
//! copied, saved and restored with it.
//!
//! # The price comparison
//!
//! The built-in [`CROSS_SOURCE`] detector ([`PriceComparison`]) compares one price of the bars of
//! two sources that close at the same expected time. A pair is judged as soon as both bars are
//! usable (admitted without a quality defect), and otherwise at the close plus the comparison
//! grace: a distance above the threshold is [`SOURCE_DIVERGENCE`], a bar that is absent or
//! defective is [`SOURCE_MISSING`]. A pair within the threshold clears both, unless a later close
//! has already failed. Only the calendar's expected bars are owed, so a holiday raises nothing.
//! The comparison needs one bar schedule and a common grid. Both streams must use the
//! instrument grid or declare numerically equal `bar_price_step` values, or the turn fails.
//! Choose series with the same adjustment basis, which the step alone cannot establish.
//! Comparing starts with the first deadline not yet passed when the detector first runs. Its one
//! timer is armed for the next deadline, so a deadline that passed while the node was down fires
//! late and halts the node like any other late timer.
//! Overdue closes beyond the finding capacity are reported on the following timers. A pair that
//! completes meanwhile is judged on arrival, so an older missing bar can be reported after a later
//! pass; its hold then stays until the next pass.
//!
//! An emitter also carries the partition identity of the bundle it came from. A node issues the
//! bundle with [`Config::issue_emitters`] and builds both its banks from the returned
//! configuration; those states refuse an emitter of any other bundle, even one made from the same
//! register. [`ControlsState::new`] and [`ControlsState::restore`] issue one likewise. A state
//! built straight from a configuration that issued none has no identity to compare.
//!
//! A hold's source cannot be claimed: [`HoldKey`] and [`HoldRequest`] have no public fields, and
//! the only way to build a request is an [`Emitter`]. Building the state ([`ControlsState::new`],
//! [`ControlsState::restore`]) returns beside it one [`Emitters`] bundle, with an emitter for every
//! control, every covered risk rule and the strategy; the composition takes each out once and gives
//! it to the code that owns it. An emitter is not `Clone` and the state has no lookup for one.
//!
//! ```compile_fail,E0451
//! use controls_engine::{HoldKey, HoldRequest, Reason, ReleaseRule, Restriction, Source};
//! use risk_engine::RiskScope;
//!
//! // A request that names the kernel as its source cannot be written.
//! fn forge() -> HoldRequest {
//!     HoldRequest {
//!         key: HoldKey {
//!             source: Source::Kernel,
//!             scope: RiskScope::Node,
//!             reason: Reason::Operator,
//!         },
//!         restriction: Restriction::Halt,
//!         release: ReleaseRule::Condition,
//!     }
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn lookup(state: &controls_engine::ControlsState) {
//!     let _ = state.control_emitter(controls_engine::ControlId(1));
//!     let _ = state.rule_emitter(risk_engine::RuleId(1));
//!     let _ = state.strategy_emitter();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn copy(emitter: &controls_engine::Emitter) -> controls_engine::Emitter {
//!     emitter.clone()
//! }
//! ```
//!
//! A register cannot be built except through its validation:
//!
//! ```compile_fail,E0451
//! fn forge(controls: Vec<controls_engine::Control>) -> controls_engine::Register {
//!     controls_engine::Register { controls }
//! }
//! ```

mod approval;
mod barrier;
mod commands;
mod comparison;
mod detector;
mod detectors;
mod evidence;
mod gate;
mod hold;
mod principals;
mod register;
mod settings;
mod state;
mod watch;

pub use approval::{
    ApprovalDecision, ApprovalEntry, ApprovalPolicy, ApprovalRecord, ApprovalRule, ApprovalStatus,
    ApprovalSubject, ApprovalTerms, Approvals, AwaitingOrder, CONFLICTING_DECISIONS, InvalidApprovals,
    Submission, SubmitError, Submitted, approval_request_id,
};
pub use barrier::{ClearedOrder, Market, Permission, Refused};
pub use commands::{CommandAdmission, CommandContent, ReasonNumber, TakenCommand};
pub use comparison::{
    BarField, CROSS_SOURCE, Comparison, PriceComparison, SOURCE_DIVERGENCE, SOURCE_MISSING,
};
pub use detector::{
    Context, Detector, DetectorFault, Fact, FactKind, Finding, Findings, InvalidDetector, OrderFact, Outcome,
    Registration, ScopedData, Severity,
};
pub use evidence::{DecisionCode, Evidence, EvidenceKind};
pub use gate::{FaultGate, FaultPrerequisite, StartupGate, StartupPrerequisite};
pub use hold::{
    ChangeKind, CountersExhausted, Emitter, Emitters, Hold, HoldChange, HoldId, HoldKey, HoldRequest,
    HoldsSnapshot, InvalidSnapshot, Reason, ReleaseRule, Released, Restriction, Source, TradingState,
};
pub use principals::{InvalidPrincipals, Principal, Principals, RequiredRole, Role};
pub use register::{
    Control, ControlId, ControlType, Enforcer, EvidenceSchema, InvalidRegister, LastTest, Mandatory,
    Register, Trigger,
};
pub use settings::{
    ApprovalPolicySettings, BarFieldSetting, CapacitySettings, ControlSettings, ControlTypeSetting,
    DetectorCapacitySettings, DetectorSettings, EnforcerSetting, FactSetting, InvalidSettings,
    LastTestSettings, MandatorySetting, PolicySetting, PriceComparisonSettings, PrincipalSettings,
    ReleaseSetting, RestrictionSetting, RoleSetting, ScopeKind, ScopeSettings, Settings, TriggerSetting,
};
pub use state::{
    AccountAccounting, BrokenLimits, Config, ControlsSnapshot, ControlsState, DEFAULT_COMMAND_CAPACITY,
    DEFAULT_COMMAND_LIFETIME, FindingId, InvalidConfig, KillError, LastRun, OrderDecision, Permit,
    PlaceError, ReleaseDecision, ReleaseError, RunResult, SweptOrders,
};
pub use watch::{DetectorSlot, FindingRecord, Output, WatchError};
