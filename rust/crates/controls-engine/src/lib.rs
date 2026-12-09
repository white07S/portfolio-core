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
//! Release prerequisites: the startup hold needs an authorised principal and recorded startup
//! reconciliation; the fault hold needs an authorised principal and a reconciliation recorded
//! after the fault. A cleared condition releases only a `Condition` hold. Every attempt, allowed
//! or refused, returns [`Evidence`].
//!
//! Each placement or stricter update bumps the permission epoch and stamps the hold with it;
//! [`ControlsState::restricted_since`] tells whether a clearance given earlier is now stale.
//!
//! # Orders
//!
//! [`ControlsState::decide`] reads a [`risk_engine::PassedOrder`] against the holds: a halt
//! refuses it, reduce-only refuses it unless risk proved it reduces exposure. It does not
//! recalculate risk's rules and builds no clearance; that, the session, approval and deadline
//! checks and the detectors are later slices.
//!
//! A register cannot be built except through its validation:
//!
//! ```compile_fail,E0451
//! fn forge(controls: Vec<controls_engine::Control>) -> controls_engine::Register {
//!     controls_engine::Register { controls }
//! }
//! ```

mod evidence;
mod hold;
mod principals;
mod register;
mod settings;
mod state;

pub use evidence::{DecisionCode, Evidence, EvidenceKind};
pub use hold::{
    ChangeKind, Hold, HoldChange, HoldKey, HoldRequest, HoldsFull, Reason, ReleaseRule, Restriction, Source,
    TradingState,
};
pub use principals::{InvalidPrincipals, Principal, Principals, Role};
pub use register::{
    Control, ControlId, ControlType, Enforcer, EvidenceSchema, InvalidRegister, LastTest, Mandatory,
    Register, Trigger,
};
pub use settings::{
    CapacitySettings, ControlSettings, ControlTypeSetting, EnforcerSetting, InvalidSettings,
    LastTestSettings, MandatorySetting, PrincipalSettings, RoleSetting, ScopeKind, ScopeSettings, Settings,
    TriggerSetting,
};
pub use state::{
    Config, ControlsState, FindingId, InvalidConfig, LastRun, OrderDecision, Permit, ReleaseDecision,
    ReleaseError, RunResult,
};
