use std::time::Duration;

use clock::Timestamp;
use risk_engine::RuleId;

/// The stable number of a control or a risk rule in the register. Unique.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ControlId(pub u32);

/// Whether a control stops an action before it happens or finds a condition after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlType {
    Preventative,
    Detective,
}

/// The engine that enforces a control. A strategy enforces nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enforcer {
    Data,
    Risk,
    Controls,
    Execution,
    Portfolio,
}

/// The preventative controls every node needs. Each appears in the register exactly once, and
/// controls enforces each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mandatory {
    StartupReconciliation,
    Session,
    ReferenceData,
    Holds,
    Approval,
    CommandDeadline,
}

impl Mandatory {
    pub(crate) const ALL: [Self; 6] = [
        Self::StartupReconciliation,
        Self::Session,
        Self::ReferenceData,
        Self::Holds,
        Self::Approval,
        Self::CommandDeadline,
    ];
}

/// When a control runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Before the strategy is asked and again at final clearance.
    BothBarriers,
    /// On each order.
    PerOrder,
    /// On a committed fact of the kinds it subscribes to.
    OnFact,
    /// On an owned timer, at this period.
    Timer(Duration),
}

/// The schema and version of the evidence a control leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidenceSchema {
    pub id: u32,
    pub version: u32,
}

/// The last recorded test of one version of a control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastTest {
    NotTested,
    Ran {
        test: u32,
        /// The version of the control it tested.
        version: u32,
        passed: bool,
        at: Timestamp,
    },
}

/// One control or risk rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control {
    pub id: ControlId,
    /// The risk it covers, as numbered by the application.
    pub risk: u32,
    pub kind: ControlType,
    /// The accountable owner. Zero is no owner.
    pub owner: u32,
    pub enforcer: Enforcer,
    /// Set for the mandatory preventative controls.
    pub mandatory: Option<Mandatory>,
    /// For a pre-trade rule that risk enforces: its rule number, so the register covers it.
    pub risk_rule: Option<RuleId>,
    pub trigger: Trigger,
    pub evidence: EvidenceSchema,
    /// The implementation version that is configured.
    pub version: u32,
    /// Whether activation needs passing test evidence for `version`. Mandatory controls always do.
    pub required: bool,
    pub last_test: LastTest,
}

impl Control {
    fn needs_passing_test(&self) -> bool {
        self.required || self.mandatory.is_some()
    }

    fn has_passing_test(&self) -> bool {
        matches!(self.last_test, LastTest::Ran { version, passed: true, .. } if version == self.version)
    }
}

/// A register that cannot be activated. `control` is the offending entry's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRegister {
    #[error("controls.register must not be empty")]
    Empty,
    #[error("controls.register repeats control {}", .control.0)]
    DuplicateId { control: ControlId },
    #[error("control {} has no accountable owner", .control.0)]
    MissingOwner { control: ControlId },
    #[error("control {} names an enforcer that cannot enforce it", .control.0)]
    UnsupportedEnforcer { control: ControlId },
    #[error("mandatory control {} must be preventative", .control.0)]
    MandatoryNotPreventative { control: ControlId },
    #[error("mandatory control {} must run at both barriers", .control.0)]
    MandatoryNotAtBarriers { control: ControlId },
    #[error("control {} has a timer trigger that is not above zero", .control.0)]
    BadTrigger { control: ControlId },
    #[error("control {} has no evidence schema", .control.0)]
    NoEvidenceSchema { control: ControlId },
    #[error("control {}: a risk rule number needs the risk enforcer and may be used once", .control.0)]
    BadRiskRule { control: ControlId },
    #[error("control {} is listed as a mandatory control more than once", .control.0)]
    DuplicateMandatory { control: ControlId },
    #[error("the register has no entry for the mandatory control {mandatory:?}")]
    MissingMandatory { mandatory: Mandatory },
    #[error("control {} version {} has no passing test evidence", .control.0, .version)]
    NoPassingTest { control: ControlId, version: u32 },
}

/// The immutable register of every control and rule, sorted by id. Building one validates it:
/// a register that exists is one a node may activate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Register {
    controls: Vec<Control>,
}

impl Register {
    /// # Errors
    /// The first problem in id order: an empty register, a repeated id, a missing owner, an
    /// enforcer that cannot enforce the control, a mandatory control that is detective or does not
    /// run at both barriers, a bad trigger or rule number, a missing mandatory control, or a control that needs test evidence for its configured version and
    /// has none that passed. A passing test of another version is not evidence.
    pub fn new(mut controls: Vec<Control>) -> Result<Self, InvalidRegister> {
        if controls.is_empty() {
            return Err(InvalidRegister::Empty);
        }
        controls.sort_by_key(|control| control.id);
        for pair in controls.windows(2) {
            if let [first, second] = pair
                && first.id == second.id
            {
                return Err(InvalidRegister::DuplicateId { control: second.id });
            }
        }
        for (at, control) in controls.iter().enumerate() {
            let id = control.id;
            if control.owner == 0 {
                return Err(InvalidRegister::MissingOwner { control: id });
            }
            if control.mandatory.is_some() && control.enforcer != Enforcer::Controls {
                return Err(InvalidRegister::UnsupportedEnforcer { control: id });
            }
            if control.mandatory.is_some() && control.kind != ControlType::Preventative {
                return Err(InvalidRegister::MandatoryNotPreventative { control: id });
            }
            if control.mandatory.is_some() && control.trigger != Trigger::BothBarriers {
                return Err(InvalidRegister::MandatoryNotAtBarriers { control: id });
            }
            if matches!(control.trigger, Trigger::Timer(period) if period.is_zero()) {
                return Err(InvalidRegister::BadTrigger { control: id });
            }
            if control.evidence.id == 0 || control.evidence.version == 0 {
                return Err(InvalidRegister::NoEvidenceSchema { control: id });
            }
            if let Some(rule) = control.risk_rule {
                let repeated = controls
                    .iter()
                    .take(at)
                    .any(|other| other.risk_rule == Some(rule));
                if control.enforcer != Enforcer::Risk || repeated {
                    return Err(InvalidRegister::BadRiskRule { control: id });
                }
            }
            if let Some(mandatory) = control.mandatory
                && controls
                    .iter()
                    .take(at)
                    .any(|other| other.mandatory == Some(mandatory))
            {
                return Err(InvalidRegister::DuplicateMandatory { control: id });
            }
            if control.needs_passing_test() && !control.has_passing_test() {
                return Err(InvalidRegister::NoPassingTest {
                    control: id,
                    version: control.version,
                });
            }
        }
        for mandatory in Mandatory::ALL {
            if !controls
                .iter()
                .any(|control| control.mandatory == Some(mandatory))
            {
                return Err(InvalidRegister::MissingMandatory { mandatory });
            }
        }
        Ok(Self { controls })
    }

    /// The controls in id order.
    #[must_use]
    pub fn controls(&self) -> &[Control] {
        &self.controls
    }

    #[must_use]
    pub fn get(&self, id: ControlId) -> Option<&Control> {
        self.position(id).and_then(|at| self.controls.get(at))
    }

    pub(crate) fn position(&self, id: ControlId) -> Option<usize> {
        self.controls.binary_search_by_key(&id, |control| control.id).ok()
    }

    /// The entry of a mandatory control. Always present: building the register checked it.
    #[must_use]
    pub fn mandatory(&self, which: Mandatory) -> Option<&Control> {
        self.controls
            .iter()
            .find(|control| control.mandatory == Some(which))
    }

    /// The entry for a pre-trade rule that risk enforces.
    #[must_use]
    pub fn for_rule(&self, rule: RuleId) -> Option<&Control> {
        self.controls
            .iter()
            .find(|control| control.risk_rule == Some(rule))
    }

    /// The first of `rules` that no entry covers. Risk's pre-trade rules each need an entry
    /// whose enforcer is risk; its evidence is the risk decision record.
    ///
    /// # Errors
    /// The uncovered rule.
    pub fn covers_rules(&self, rules: impl IntoIterator<Item = RuleId>) -> Result<(), RuleId> {
        for rule in rules {
            if !self
                .controls
                .iter()
                .any(|control| control.risk_rule == Some(rule))
            {
                return Err(rule);
            }
        }
        Ok(())
    }
}
