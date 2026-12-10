use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use clock::Timestamp;
use data_engine::BarInterval;
use ids::{InstrumentId, PrincipalTag};
use market_data::SourceTag;
use money::Price;
use risk_engine::{Policies, RiskScope, RuleId, scope_of};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::approval::{ApprovalPolicy, ApprovalRule, Approvals, InvalidApprovals};
use crate::comparison::{BarField, PriceComparison};
use crate::detector::{Detector, FactKind, InvalidDetector, Registration};
use crate::hold::{ReleaseRule, Restriction};
use crate::principals::{InvalidPrincipals, Principal, Principals, Role};
use crate::register::{
    Control, ControlId, ControlType, Enforcer, EvidenceSchema, InvalidRegister, LastTest, Mandatory,
    Register, Trigger,
};
use crate::state::{Config, InvalidConfig};

/// The `controls` section of a node's manifest, as far as this engine reads it. Unknown keys are
/// refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub register: Vec<ControlSettings>,
    pub principals: Vec<PrincipalSettings>,
    pub capacity: CapacitySettings,
    #[serde(default)]
    pub detectors: Vec<DetectorSettings>,
    /// Nanoseconds a mandatory control's or a detector's timer may fire late before the node is
    /// halted.
    pub timer_lateness: u64,
    /// The approval policy of each scope listed; an order no entry covers is approved each time.
    #[serde(default)]
    pub approval_policy: Vec<ApprovalPolicySettings>,
    /// Nanoseconds an approval request, and an activation, lasts. Required unless the policy
    /// turns approval off for the node.
    pub approval_ttl: Option<u64>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PolicySetting {
    EachOrder,
    EachActivation,
    None,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ApprovalPolicySettings {
    pub scope: ScopeSettings,
    pub policy: PolicySetting,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FactSetting {
    Data,
    Quality,
    Accounting,
    Order,
    Control,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RestrictionSetting {
    ReduceOnly,
    Halt,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReleaseSetting {
    Condition,
    Operator,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DetectorCapacitySettings {
    /// Bytes of state kept for the detector; required, except for the price comparison, which
    /// sizes its own.
    pub state_bytes: Option<usize>,
    /// The most outcomes of one evaluation; positive.
    pub max_findings: usize,
    /// For the price comparison only, and required there: pairs that can wait at once.
    pub pending_comparisons: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BarFieldSetting {
    Open,
    High,
    Low,
    Close,
}

/// The parameters of the built-in price comparison.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PriceComparisonSettings {
    /// The two source stream tags.
    pub sources: [u16; 2],
    pub instrument: String,
    pub bar_interval: u16,
    pub field: BarFieldSetting,
    /// A decimal price distance; a larger one is a divergence.
    pub threshold: String,
    /// Nanoseconds after the expected close.
    pub grace: u64,
}

/// A detector. `id` is that of its register entry.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DetectorSettings {
    pub id: u32,
    pub implementation: String,
    pub scopes: Vec<ScopeSettings>,
    #[serde(default)]
    pub subscriptions: Vec<FactSetting>,
    #[serde(default)]
    pub parameters: BTreeMap<String, String>,
    pub state_schema_version: u32,
    pub restriction: RestrictionSetting,
    pub release: ReleaseSetting,
    pub capacity: DetectorCapacitySettings,
    /// Required for the `cross_source_price` implementation and refused for any other.
    pub price_comparison: Option<PriceComparisonSettings>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapacitySettings {
    /// The most ordinary holds in force at once; positive.
    pub holds: usize,
    /// The most approval requests remembered at once. Required where approval is enabled.
    #[serde(default)]
    pub approvals: usize,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ControlTypeSetting {
    Preventative,
    Detective,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EnforcerSetting {
    Data,
    Risk,
    Controls,
    Execution,
    Portfolio,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MandatorySetting {
    StartupReconciliation,
    Session,
    ReferenceData,
    Holds,
    Approval,
    CommandDeadline,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TriggerSetting {
    BothBarriers,
    PerOrder,
    OnFact,
    Timer,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LastTestSettings {
    pub test: u32,
    /// The control version that was tested.
    pub version: u32,
    pub passed: bool,
    /// Unix nanoseconds.
    pub at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ControlSettings {
    pub id: u32,
    pub risk: u32,
    pub kind: ControlTypeSetting,
    pub owner: u32,
    pub enforcer: EnforcerSetting,
    pub mandatory: Option<MandatorySetting>,
    pub risk_rule: Option<u32>,
    pub trigger: TriggerSetting,
    /// Nanoseconds; for a timer trigger only.
    pub period: Option<u64>,
    pub evidence_schema: u32,
    pub evidence_version: u32,
    pub version: u32,
    pub required: bool,
    pub last_test: Option<LastTestSettings>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RoleSetting {
    ApproveOrder,
    Activate,
    ReleaseHold,
    HaltCancel,
    AttestAccounting,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    Node,
    Account,
    Strategy,
    Instrument,
}

/// A scope: `account` needs `venue` and `account`, `strategy` needs `strategy`, `instrument`
/// needs `instrument`, `node` needs none; any other field is refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ScopeSettings {
    pub scope: ScopeKind,
    pub venue: Option<String>,
    pub account: Option<String>,
    pub strategy: Option<u16>,
    pub instrument: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PrincipalSettings {
    pub tag: u16,
    pub roles: Vec<RoleSetting>,
    pub scopes: Vec<ScopeSettings>,
}

/// Settings the partition cannot be built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidSettings {
    #[error(transparent)]
    Register(#[from] InvalidRegister),
    #[error(transparent)]
    Principals(#[from] InvalidPrincipals),
    #[error(transparent)]
    Config(#[from] InvalidConfig),
    #[error("controls.capacity.holds must be above zero")]
    ZeroHolds,
    #[error("controls.register[control {}]: a period belongs to a timer trigger, and a timer needs one", .control)]
    Period { control: u32 },
    #[error("controls.principals[tag {tag}]: a scope is not valid for its kind")]
    BadScope { tag: u16 },
    #[error("controls.detectors[id {id}]: a scope is not valid for its kind")]
    BadDetectorScope { id: u32 },
    #[error("controls.detectors[id {id}].price_comparison: an instrument or threshold is not valid")]
    BadComparison { id: u32 },
    #[error(
        "controls.detectors[id {id}].capacity: the price comparison takes pending_comparisons, any \
         other detector state_bytes, and neither takes both"
    )]
    DetectorCapacity { id: u32 },
    #[error(transparent)]
    Detector(#[from] InvalidDetector),
    #[error("controls.approval_policy: a scope is not valid for its kind")]
    BadApprovalScope,
    #[error(transparent)]
    Approvals(#[from] InvalidApprovals),
}

fn scope(setting: &ScopeSettings) -> Option<RiskScope> {
    let kind = match setting.scope {
        ScopeKind::Node => risk_engine::ScopeKind::Node,
        ScopeKind::Account => risk_engine::ScopeKind::Account,
        ScopeKind::Strategy => risk_engine::ScopeKind::Strategy,
        ScopeKind::Instrument => risk_engine::ScopeKind::Instrument,
    };
    scope_of(
        kind,
        &setting.venue,
        &setting.account,
        setting.strategy,
        &setting.instrument,
    )
}

impl ControlSettings {
    fn control(&self) -> Result<Control, InvalidSettings> {
        let trigger = match (self.trigger, self.period) {
            (TriggerSetting::BothBarriers, None) => Trigger::BothBarriers,
            (TriggerSetting::PerOrder, None) => Trigger::PerOrder,
            (TriggerSetting::OnFact, None) => Trigger::OnFact,
            (TriggerSetting::Timer, Some(period)) => Trigger::Timer(Duration::from_nanos(period)),
            _ => return Err(InvalidSettings::Period { control: self.id }),
        };
        Ok(Control {
            id: ControlId(self.id),
            risk: self.risk,
            kind: match self.kind {
                ControlTypeSetting::Preventative => ControlType::Preventative,
                ControlTypeSetting::Detective => ControlType::Detective,
            },
            owner: self.owner,
            enforcer: match self.enforcer {
                EnforcerSetting::Data => Enforcer::Data,
                EnforcerSetting::Risk => Enforcer::Risk,
                EnforcerSetting::Controls => Enforcer::Controls,
                EnforcerSetting::Execution => Enforcer::Execution,
                EnforcerSetting::Portfolio => Enforcer::Portfolio,
            },
            mandatory: self.mandatory.map(|which| match which {
                MandatorySetting::StartupReconciliation => Mandatory::StartupReconciliation,
                MandatorySetting::Session => Mandatory::Session,
                MandatorySetting::ReferenceData => Mandatory::ReferenceData,
                MandatorySetting::Holds => Mandatory::Holds,
                MandatorySetting::Approval => Mandatory::Approval,
                MandatorySetting::CommandDeadline => Mandatory::CommandDeadline,
            }),
            risk_rule: self.risk_rule.map(RuleId),
            trigger,
            evidence: EvidenceSchema {
                id: self.evidence_schema,
                version: self.evidence_version,
            },
            version: self.version,
            required: self.required,
            last_test: self.last_test.map_or(LastTest::NotTested, |test| LastTest::Ran {
                test: test.test,
                version: test.version,
                passed: test.passed,
                at: Timestamp::from_unix_nanos(test.at),
            }),
        })
    }
}

impl PrincipalSettings {
    fn principal(&self) -> Result<Principal, InvalidSettings> {
        let scopes = self
            .scopes
            .iter()
            .map(|setting| scope(setting).ok_or(InvalidSettings::BadScope { tag: self.tag }))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Principal {
            tag: PrincipalTag(self.tag),
            scopes,
            roles: self
                .roles
                .iter()
                .map(|role| match role {
                    RoleSetting::ApproveOrder => Role::ApproveOrder,
                    RoleSetting::Activate => Role::Activate,
                    RoleSetting::ReleaseHold => Role::ReleaseHold,
                    RoleSetting::HaltCancel => Role::HaltCancel,
                    RoleSetting::AttestAccounting => Role::AttestAccounting,
                })
                .collect(),
        })
    }
}

impl DetectorSettings {
    fn comparison(&self, pending: usize) -> Option<PriceComparison> {
        let settings = self.price_comparison.as_ref()?;
        let [first, second] = settings.sources;
        Some(PriceComparison {
            sources: [SourceTag::new(first), SourceTag::new(second)],
            instrument: InstrumentId::new(&settings.instrument).ok()?,
            bar_interval: BarInterval(settings.bar_interval),
            field: match settings.field {
                BarFieldSetting::Open => BarField::Open,
                BarFieldSetting::High => BarField::High,
                BarFieldSetting::Low => BarField::Low,
                BarFieldSetting::Close => BarField::Close,
            },
            threshold: Price::from_decimal(Decimal::from_str_exact(&settings.threshold).ok()?).ok()?,
            grace: Duration::from_nanos(settings.grace),
            pending,
        })
    }

    fn registration(&self) -> Result<Registration, InvalidSettings> {
        let capacity = self.capacity;
        let (state_bytes, price_comparison) = match (
            &self.price_comparison,
            capacity.state_bytes,
            capacity.pending_comparisons,
        ) {
            (None, Some(bytes), None) => (bytes, None),
            (Some(_), None, Some(pending)) => (
                0,
                Some(
                    self.comparison(pending)
                        .ok_or(InvalidSettings::BadComparison { id: self.id })?,
                ),
            ),
            _ => return Err(InvalidSettings::DetectorCapacity { id: self.id }),
        };
        Ok(Registration {
            control: ControlId(self.id),
            implementation: self.implementation.clone(),
            scopes: self
                .scopes
                .iter()
                .map(|setting| scope(setting).ok_or(InvalidSettings::BadDetectorScope { id: self.id }))
                .collect::<Result<_, _>>()?,
            subscriptions: self
                .subscriptions
                .iter()
                .map(|kind| match kind {
                    FactSetting::Data => FactKind::Data,
                    FactSetting::Quality => FactKind::Quality,
                    FactSetting::Accounting => FactKind::Accounting,
                    FactSetting::Order => FactKind::Order,
                    FactSetting::Control => FactKind::Control,
                })
                .collect(),
            parameters: self.parameters.clone(),
            state_schema_version: self.state_schema_version,
            restriction: match self.restriction {
                RestrictionSetting::ReduceOnly => Restriction::ReduceOnly,
                RestrictionSetting::Halt => Restriction::Halt,
            },
            release: match self.release {
                ReleaseSetting::Condition => ReleaseRule::Condition,
                ReleaseSetting::Operator => ReleaseRule::Operator,
            },
            state_bytes,
            max_findings: capacity.max_findings,
            price_comparison,
        })
    }
}

impl Settings {
    /// The partition's configuration, with the register and principals validated. `policies` are
    /// the ones the node's risk engine is built from; the register must cover each of their rules.
    /// `implementations` are the application's detectors.
    ///
    /// # Errors
    /// Any problem in the register or the principals, a risk rule with no register entry, a
    /// malformed scope or period, a hold capacity of zero or a detector that cannot be activated.
    pub fn config(
        &self,
        policies: &Policies,
        implementations: &[Arc<dyn Detector>],
    ) -> Result<Config, InvalidSettings> {
        let holds = NonZeroUsize::new(self.capacity.holds).ok_or(InvalidSettings::ZeroHolds)?;
        let controls = self
            .register
            .iter()
            .map(ControlSettings::control)
            .collect::<Result<Vec<_>, _>>()?;
        let principals = self
            .principals
            .iter()
            .map(PrincipalSettings::principal)
            .collect::<Result<Vec<_>, _>>()?;
        let detectors = self
            .detectors
            .iter()
            .map(DetectorSettings::registration)
            .collect::<Result<Vec<_>, _>>()?;
        let rules = self
            .approval_policy
            .iter()
            .map(|entry| {
                Ok(ApprovalRule {
                    scope: scope(&entry.scope).ok_or(InvalidSettings::BadApprovalScope)?,
                    policy: match entry.policy {
                        PolicySetting::EachOrder => ApprovalPolicy::EachOrder,
                        PolicySetting::EachActivation => ApprovalPolicy::EachActivation,
                        PolicySetting::None => ApprovalPolicy::None,
                    },
                })
            })
            .collect::<Result<Vec<_>, InvalidSettings>>()?;
        let approvals = Approvals::new(
            rules,
            Duration::from_nanos(self.approval_ttl.unwrap_or(0)),
            self.capacity.approvals,
        )?;
        Ok(Config::new(
            Arc::new(Register::new(controls)?),
            Arc::new(Principals::new(principals)?),
            holds,
            policies,
        )?
        .with_detectors(
            detectors,
            implementations,
            Duration::from_nanos(self.timer_lateness),
        )?
        .with_approvals(approvals))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(id: u32, mandatory: &str) -> String {
        format!(
            r#"{{"id": {id}, "risk": 1, "kind": "preventative", "owner": 7, "enforcer": "controls",
            "mandatory": "{mandatory}", "trigger": "both_barriers", "evidence_schema": 1,
            "evidence_version": 1, "version": 3, "required": true,
            "last_test": {{"test": 9, "version": 3, "passed": true, "at": 1}}}}"#
        )
    }

    fn json(extra_control: &str, principal: &str, holds: u32) -> String {
        let mandatory = [
            "startup_reconciliation",
            "session",
            "reference_data",
            "holds",
            "approval",
            "command_deadline",
        ];
        let mut controls: Vec<String> = mandatory.iter().zip(1..).map(|(m, id)| control(id, m)).collect();
        controls.push(extra_control.to_owned());
        format!(
            r#"{{"timer_lateness": 5, "approval_ttl": 60, "capacity": {{"holds": {holds}, "approvals": 4}}, "register": [{}], "principals": [{principal}]}}"#,
            controls.join(",")
        )
    }

    const RISK_RULE: &str = r#"{"id": 10, "risk": 2, "kind": "preventative", "owner": 7, "enforcer": "risk",
        "risk_rule": 1, "trigger": "per_order", "evidence_schema": 2, "evidence_version": 1,
        "version": 1, "required": false, "last_test": null}"#;
    const OPERATOR: &str = r#"{"tag": 1, "roles": ["release_hold"], "scopes": [{"scope": "node"}]}"#;

    /// The policies of a risk engine that enforces these rules, made from its own settings.
    fn policies(rules: &[u32]) -> Policies {
        let amount = r#"[{"currency": "USD", "scale": 2, "amount": "100"}]"#;
        let rule = |number: &u32| {
            format!(
                r#"{{"rule": {number}, "scope": "node", "instruments": ["ACME"],
                "allowed_order_types": ["limit"], "allowed_phases": ["continuous"],
                "position_rule": "long_short", "max_position": "10", "max_order_quantity": "10",
                "max_order_notional": {amount},
                "period": {{"window": 10, "quantity": "100", "notional": {amount}}},
                "collar_distance": "5", "rate": {{"window": 10, "max": 10}},
                "max_exposure": {{"quantity": "10", "notional": {amount}}}}}"#
            )
        };
        let rules: Vec<String> = rules.iter().map(rule).collect();
        let risk = format!(
            r#"{{"policy_version": 1, "policies": [{}], "capacity": {{"reservations": 1, "positions": 1,
            "windows": [{{"scope": "node", "retention": 100, "entries": 4}}]}}}}"#,
            rules.join(",")
        );
        serde_json::from_str::<risk_engine::Settings>(&risk)
            .expect("risk settings")
            .policies()
            .expect("policies")
    }

    fn config(text: &str) -> Result<Config, InvalidSettings> {
        serde_json::from_str::<Settings>(text)
            .expect("settings")
            .config(&policies(&[1]), &[])
    }

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let generated = serde_json::to_string_pretty(&schemars::schema_for!(Settings)).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config-schema.json");
        if std::env::var_os("UPDATE_CONFIG_SCHEMA").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            generated,
            "run this test with UPDATE_CONFIG_SCHEMA=1, then update the README"
        );
    }

    #[test]
    fn settings_become_the_config() {
        let config = config(&json(RISK_RULE, OPERATOR, 8)).unwrap();
        assert_eq!(config.holds().get(), 8);
        assert_eq!(config.register().controls().len(), 7);
        assert!(config.principals().allows(
            PrincipalTag(1),
            Role::ReleaseHold,
            RiskScope::Instrument(ids::InstrumentId::new("ACME").unwrap())
        ));
    }

    #[test]
    fn bad_settings_are_refused() {
        assert_eq!(
            config(&json(RISK_RULE, OPERATOR, 0)).unwrap_err(),
            InvalidSettings::ZeroHolds
        );
        // A rule number needs the risk enforcer.
        let wrong = RISK_RULE.replace("\"enforcer\": \"risk\"", "\"enforcer\": \"data\"");
        assert_eq!(
            config(&json(&wrong, OPERATOR, 8)).unwrap_err(),
            InvalidSettings::Register(InvalidRegister::BadRiskRule {
                control: ControlId(10)
            })
        );
        // A period belongs to a timer.
        let period = RISK_RULE.replace("\"per_order\"", "\"per_order\", \"period\": 5");
        assert_eq!(
            config(&json(&period, OPERATOR, 8)).unwrap_err(),
            InvalidSettings::Period { control: 10 }
        );
        let timer = RISK_RULE.replace("\"per_order\"", "\"timer\"");
        assert_eq!(
            config(&json(&timer, OPERATOR, 8)).unwrap_err(),
            InvalidSettings::Period { control: 10 }
        );
        // A scope that has the wrong fields for its kind.
        let scope = OPERATOR.replace(r#"{"scope": "node"}"#, r#"{"scope": "node", "strategy": 1}"#);
        assert_eq!(
            config(&json(RISK_RULE, &scope, 8)).unwrap_err(),
            InvalidSettings::BadScope { tag: 1 }
        );
        // A risk rule the register does not cover.
        let settings = serde_json::from_str::<Settings>(&json(RISK_RULE, OPERATOR, 8)).unwrap();
        assert_eq!(
            settings.config(&policies(&[1, 2]), &[]).unwrap_err(),
            InvalidSettings::Config(InvalidConfig::UncoveredRule { rule: RuleId(2) })
        );
        // Nobody could recover the node.
        let desk = OPERATOR.replace("release_hold", "approve_order");
        assert_eq!(
            config(&json(RISK_RULE, &desk, 8)).unwrap_err(),
            InvalidSettings::Principals(InvalidPrincipals::NoRecoveryAuthority)
        );
    }

    #[test]
    fn unknown_keys_and_unsupported_enforcers_are_refused() {
        let extra = json(RISK_RULE, OPERATOR, 8).replace("\"capacity\"", "\"approvals\": [], \"capacity\"");
        assert!(serde_json::from_str::<Settings>(&extra).is_err());
        let enforcer = RISK_RULE.replace("\"enforcer\": \"risk\"", "\"enforcer\": \"strategy\"");
        assert!(serde_json::from_str::<Settings>(&json(&enforcer, OPERATOR, 8)).is_err());
    }

    #[test]
    fn approval_settings_are_validated() {
        let with = |from: &str, to: &str| config(&json(RISK_RULE, OPERATOR, 8).replace(from, to));
        // Approval of each order is the default, and it needs a lifetime and room.
        assert_eq!(
            with("\"approval_ttl\": 60, ", "").unwrap_err(),
            InvalidSettings::Approvals(InvalidApprovals::NoTtl)
        );
        assert_eq!(
            with(", \"approvals\": 4", "").unwrap_err(),
            InvalidSettings::Approvals(InvalidApprovals::NoCapacity)
        );
        let off = r#""approval_policy": [{"scope": {"scope": "node"}, "policy": "none"}], "#;
        let config_without = json(RISK_RULE, OPERATOR, 8)
            .replace("\"approval_ttl\": 60, ", off)
            .replace(", \"approvals\": 4", "");
        assert!(config(&config_without).is_ok());
        let twice = r#""approval_ttl": 60, "approval_policy": [
            {"scope": {"scope": "node"}, "policy": "none"},
            {"scope": {"scope": "node"}, "policy": "each_order"}], "#;
        assert_eq!(
            with("\"approval_ttl\": 60, ", twice).unwrap_err(),
            InvalidSettings::Approvals(InvalidApprovals::DuplicateScope)
        );
        let bad = r#""approval_ttl": 60, "approval_policy": [
            {"scope": {"scope": "node", "strategy": 1}, "policy": "none"}], "#;
        assert_eq!(
            with("\"approval_ttl\": 60, ", bad).unwrap_err(),
            InvalidSettings::BadApprovalScope
        );
    }

    #[test]
    fn a_price_comparison_is_read_with_its_own_capacity() {
        let detector = |capacity: &str, threshold: &str| {
            format!(
                r#"{{"id": 20, "implementation": "cross_source_price",
                "scopes": [{{"scope": "node"}}], "subscriptions": ["data"],
                "state_schema_version": 1, "restriction": "halt", "release": "operator",
                "capacity": {capacity},
                "price_comparison": {{"sources": [2, 3], "instrument": "ACME", "bar_interval": 1,
                "field": "close", "threshold": "{threshold}", "grace": 5}}}}"#
            )
        };
        let registration = |text: &str| {
            serde_json::from_str::<DetectorSettings>(text)
                .expect("settings")
                .registration()
        };
        let capacity = r#"{"max_findings": 2, "pending_comparisons": 3}"#;
        let read = registration(&detector(capacity, "0.05")).unwrap();
        let comparison = read.price_comparison.expect("comparison");
        assert_eq!((comparison.pending, read.state_bytes), (3, 0));
        assert_eq!(comparison.threshold.to_decimal(), Decimal::new(5, 2));
        assert_eq!(
            registration(&detector(capacity, "5 cents")).unwrap_err(),
            InvalidSettings::BadComparison { id: 20 }
        );
        for wrong in [
            r#"{"max_findings": 2}"#,
            r#"{"max_findings": 2, "state_bytes": 8}"#,
            r#"{"max_findings": 2, "state_bytes": 8, "pending_comparisons": 3}"#,
        ] {
            assert_eq!(
                registration(&detector(wrong, "0.05")).unwrap_err(),
                InvalidSettings::DetectorCapacity { id: 20 }
            );
        }
    }
}
