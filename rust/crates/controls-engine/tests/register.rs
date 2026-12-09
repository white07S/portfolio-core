#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests fail by panicking"
)]

mod common;

use std::time::Duration;

use common::{at, control, controls};
use controls_engine::{
    Control, ControlId, Enforcer, EvidenceSchema, InvalidRegister, LastTest, Mandatory, Principal,
    Principals, Register, Role, Trigger,
};
use ids::PrincipalTag;
use risk_engine::{RiskScope, RuleId};

fn with(edit: impl FnOnce(&mut Vec<Control>)) -> Result<Register, InvalidRegister> {
    let mut list = controls();
    edit(&mut list);
    Register::new(list)
}

#[test]
fn a_complete_register_is_sorted_and_found_by_id() {
    let mut list = controls();
    list.reverse();
    let register = Register::new(list).unwrap();
    let ids: Vec<u32> = register.controls().iter().map(|c| c.id.0).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5, 6, 10]);
    assert_eq!(register.get(ControlId(10)).unwrap().enforcer, Enforcer::Risk);
    assert_eq!(register.mandatory(Mandatory::Holds).unwrap().id, ControlId(4));
    assert_eq!(register.covers_rules([RuleId(1)]), Ok(()));
    assert_eq!(register.covers_rules([RuleId(1), RuleId(2)]), Err(RuleId(2)));
}

#[test]
fn an_empty_or_repeating_register_is_refused() {
    assert_eq!(Register::new(vec![]), Err(InvalidRegister::Empty));
    assert_eq!(
        with(|list| list.push(control(10))),
        Err(InvalidRegister::DuplicateId {
            control: ControlId(10)
        })
    );
}

#[test]
fn a_control_without_an_owner_is_refused() {
    assert_eq!(
        with(|list| list[6].owner = 0),
        Err(InvalidRegister::MissingOwner {
            control: ControlId(10)
        })
    );
}

#[test]
fn an_enforcer_that_cannot_enforce_is_refused() {
    // The mandatory controls are controls' own.
    assert_eq!(
        with(|list| list[0].enforcer = Enforcer::Execution),
        Err(InvalidRegister::UnsupportedEnforcer {
            control: ControlId(1)
        })
    );
    // A rule number belongs to a risk entry.
    assert_eq!(
        with(|list| list[6].enforcer = Enforcer::Portfolio),
        Err(InvalidRegister::BadRiskRule {
            control: ControlId(10)
        })
    );
}

#[test]
fn a_rule_is_covered_once() {
    let twice = Control {
        enforcer: Enforcer::Risk,
        risk_rule: Some(RuleId(1)),
        ..control(11)
    };
    assert_eq!(
        with(|list| list.push(twice)),
        Err(InvalidRegister::BadRiskRule {
            control: ControlId(11)
        })
    );
}

#[test]
fn a_zero_timer_or_missing_evidence_schema_is_refused() {
    assert_eq!(
        with(|list| list[6].trigger = Trigger::Timer(Duration::ZERO)),
        Err(InvalidRegister::BadTrigger {
            control: ControlId(10)
        })
    );
    assert_eq!(
        with(|list| list[6].evidence = EvidenceSchema { id: 1, version: 0 }),
        Err(InvalidRegister::NoEvidenceSchema {
            control: ControlId(10)
        })
    );
}

#[test]
fn each_mandatory_control_appears_exactly_once() {
    assert_eq!(
        with(|list| {
            list.remove(3);
        }),
        Err(InvalidRegister::MissingMandatory {
            mandatory: Mandatory::Holds
        })
    );
    assert_eq!(
        with(|list| list[1].mandatory = Some(Mandatory::StartupReconciliation)),
        Err(InvalidRegister::DuplicateMandatory {
            control: ControlId(2)
        })
    );
}

#[test]
fn a_required_control_needs_passing_evidence_of_its_configured_version() {
    let needs = |edit: fn(&mut Control)| {
        with(|list| {
            list[6].required = true;
            edit(&mut list[6]);
        })
    };
    assert!(needs(|_| {}).is_ok());
    let none = Err(InvalidRegister::NoPassingTest {
        control: ControlId(10),
        version: 3,
    });
    assert_eq!(needs(|c| c.last_test = LastTest::NotTested), none);
    assert_eq!(
        needs(|c| c.last_test = LastTest::Ran {
            test: 1,
            version: 3,
            passed: false,
            at: at(1)
        }),
        none
    );
    // A pass for another version is not evidence for this one.
    assert_eq!(
        needs(|c| c.last_test = LastTest::Ran {
            test: 1,
            version: 2,
            passed: true,
            at: at(1)
        }),
        none
    );
}

#[test]
fn a_mandatory_control_needs_evidence_whether_or_not_it_says_required() {
    assert_eq!(
        with(|list| list[0].last_test = LastTest::NotTested),
        Err(InvalidRegister::NoPassingTest {
            control: ControlId(1),
            version: 3
        })
    );
}

#[test]
fn a_control_that_needs_no_evidence_may_be_untested() {
    assert!(with(|list| list[6].last_test = LastTest::NotTested).is_ok());
}

#[test]
fn principals_need_a_recovery_authority_and_no_repeats() {
    let node = |tag, roles| Principal {
        tag: PrincipalTag(tag),
        scopes: vec![RiskScope::Node],
        roles,
    };
    assert_eq!(
        Principals::new(vec![node(1, vec![Role::ApproveOrder])]),
        Err(controls_engine::InvalidPrincipals::NoRecoveryAuthority)
    );
    assert_eq!(
        Principals::new(vec![
            node(1, vec![Role::ReleaseHold]),
            node(1, vec![Role::Activate])
        ]),
        Err(controls_engine::InvalidPrincipals::Duplicate { tag: PrincipalTag(1) })
    );
    assert_eq!(
        Principals::new(vec![node(1, vec![])]),
        Err(controls_engine::InvalidPrincipals::Empty { tag: PrincipalTag(1) })
    );
    assert!(Principals::new(vec![node(1, vec![Role::ReleaseHold])]).is_ok());
}

#[test]
fn a_mandatory_control_is_preventative_and_runs_at_both_barriers() {
    use controls_engine::{ControlType, InvalidRegister::*};
    assert_eq!(
        with(|list| list[3].kind = ControlType::Detective),
        Err(MandatoryNotPreventative {
            control: ControlId(4)
        })
    );
    for trigger in [
        Trigger::PerOrder,
        Trigger::OnFact,
        Trigger::Timer(Duration::from_secs(1)),
    ] {
        assert_eq!(
            with(|list| list[3].trigger = trigger),
            Err(MandatoryNotAtBarriers {
                control: ControlId(4)
            })
        );
    }
}

#[test]
fn the_configuration_needs_the_register_to_cover_every_rule_risk_is_built_from() {
    use common::policies;
    use controls_engine::{Config, InvalidConfig};
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    let register = Arc::new(Register::new(controls()).unwrap());
    let principals = Arc::new(common::principals());
    let holds = NonZeroUsize::new(4).unwrap();
    assert!(Config::new(register.clone(), principals.clone(), holds, &policies(&[1])).is_ok());
    // The register has an entry for rule 1 only; the policies enforce rule 2 as well.
    assert_eq!(
        Config::new(register.clone(), principals.clone(), holds, &policies(&[1, 2])).unwrap_err(),
        InvalidConfig::UncoveredRule { rule: RuleId(2) }
    );
    assert_eq!(
        Config::new(register, principals.clone(), holds, &policies(&[2, 1])).unwrap_err(),
        InvalidConfig::UncoveredRule { rule: RuleId(2) }
    );
    // A register with no risk-rule entry cannot be activated while risk has rules.
    let bare: Vec<_> = controls().into_iter().filter(|c| c.risk_rule.is_none()).collect();
    assert_eq!(
        Config::new(
            Arc::new(Register::new(bare).unwrap()),
            principals,
            holds,
            &policies(&[1])
        )
        .unwrap_err(),
        InvalidConfig::UncoveredRule { rule: RuleId(1) }
    );
}
