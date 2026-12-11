#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "shared by test files, each using some; tests fail by panicking and use small invented numbers"
)]

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use controls_engine::{
    Approvals, Config, Control, ControlId, ControlType, ControlsSnapshot, ControlsState, Emitter, Emitters,
    Enforcer, EvidenceSchema, HoldId, HoldRequest, LastRun, LastTest, Mandatory, Principal, Principals,
    Reason, Register, ReleaseRule, Restriction, Role, RunResult, StartupPrerequisite, Trigger,
};
use ids::{ExecutionPhase, InstrumentId, PhaseId, PrincipalTag, SessionId, StrategyTag};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Notional, Price, Quantity, Size};
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use portfolio::{Balance, Book, Limits};
use risk_engine::{
    CurrencyCaps, ExposureCaps, Mark, OrderKind, Owner, PassedOrder, Period, Policies, Policy, PositionRule,
    Rate, RiskScope, RiskState, RuleId, View, WindowConfig,
};
use rust_decimal::Decimal;
use strategy_engine::Proposal;

pub const ME: StrategyTag = StrategyTag(1);
pub const OPERATOR: PrincipalTag = PrincipalTag(1);
pub const DESK: PrincipalTag = PrincipalTag(2);
pub const APPROVER: PrincipalTag = PrincipalTag(3);
/// May halt and cancel for the instrument ACME only.
pub const HALTER: PrincipalTag = PrincipalTag(4);
/// May halt and cancel for the account A2 only.
pub const ELSEWHERE: PrincipalTag = PrincipalTag(5);
/// May release holds of the account A1 only.
pub const RELEASER: PrincipalTag = PrincipalTag(6);

pub fn at(secs: i64) -> Timestamp {
    Timestamp::from_unix_nanos(secs * 1_000_000_000)
}
pub fn account() -> Scope {
    Scope::new("V1", "A1").unwrap()
}
pub fn instrument(id: &str) -> InstrumentId {
    InstrumentId::new(id).unwrap()
}
fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}
fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}
fn price(text: &str) -> Price {
    Price::from_decimal(dec(text)).unwrap()
}
fn qty(text: &str) -> Quantity {
    Quantity::from_decimal(dec(text)).unwrap()
}
fn size(text: &str) -> Size {
    Size::from_decimal(dec(text)).unwrap()
}

pub fn control(id: u32) -> Control {
    Control {
        id: ControlId(id),
        risk: 1,
        kind: ControlType::Preventative,
        owner: 7,
        enforcer: Enforcer::Controls,
        mandatory: None,
        risk_rule: None,
        trigger: Trigger::BothBarriers,
        evidence: EvidenceSchema { id: 1, version: 1 },
        version: 3,
        required: false,
        last_test: LastTest::Ran {
            test: 9,
            version: 3,
            passed: true,
            at: at(1),
        },
    }
}

pub fn mandatory(id: u32, which: Mandatory) -> Control {
    Control {
        mandatory: Some(which),
        ..control(id)
    }
}

/// The six mandatory controls, ids 1 to 6, and a risk rule entry, id 10, for rule 1.
pub fn controls() -> Vec<Control> {
    let mut list: Vec<Control> = [
        Mandatory::StartupReconciliation,
        Mandatory::Session,
        Mandatory::ReferenceData,
        Mandatory::Holds,
        Mandatory::Approval,
        Mandatory::CommandDeadline,
    ]
    .into_iter()
    .zip(1..)
    .map(|(which, id)| mandatory(id, which))
    .collect();
    list.push(Control {
        enforcer: Enforcer::Risk,
        risk_rule: Some(RuleId(1)),
        trigger: Trigger::PerOrder,
        ..control(10)
    });
    list
}

pub fn principals() -> Principals {
    Principals::new(vec![
        Principal {
            tag: OPERATOR,
            scopes: vec![RiskScope::Node],
            roles: vec![Role::ReleaseHold, Role::HaltCancel],
        },
        Principal {
            tag: DESK,
            scopes: vec![RiskScope::Instrument(instrument("ACME"))],
            roles: vec![Role::ReleaseHold, Role::ApproveOrder],
        },
        Principal {
            tag: APPROVER,
            scopes: vec![RiskScope::Node],
            roles: vec![Role::ApproveOrder, Role::Activate],
        },
        Principal {
            tag: HALTER,
            scopes: vec![RiskScope::Instrument(instrument("ACME"))],
            roles: vec![Role::HaltCancel],
        },
        Principal {
            tag: ELSEWHERE,
            scopes: vec![RiskScope::Account(Scope::new("V1", "A2").unwrap())],
            roles: vec![Role::HaltCancel],
        },
        Principal {
            tag: RELEASER,
            scopes: vec![RiskScope::Account(Scope::new("V1", "A1").unwrap())],
            roles: vec![Role::ReleaseHold],
        },
    ])
    .unwrap()
}

pub fn config(holds: usize) -> Config {
    without_approvals(holds).with_approvals(Approvals::none())
}

/// As [`config`], with no approval policy set: the default.
pub fn without_approvals(holds: usize) -> Config {
    Config::new(
        Arc::new(Register::new(controls()).unwrap()),
        Arc::new(principals()),
        NonZeroUsize::new(holds).unwrap(),
        &policies(&[1]),
    )
    .unwrap()
}

/// The configuration of `config(2)` with one more control, which has an entry but enforces no rule.
pub fn config_with_control(id: u32) -> Config {
    let mut list = controls();
    list.push(control(id));
    Config::new(
        Arc::new(Register::new(list).unwrap()),
        Arc::new(principals()),
        NonZeroUsize::new(2).unwrap(),
        &policies(&[1]),
    )
    .unwrap()
}

/// Every startup prerequisite met, as of now.
pub fn ready(state: &mut ControlsState) {
    for prerequisite in [
        StartupPrerequisite::Reconciliation,
        StartupPrerequisite::OrderReport,
        StartupPrerequisite::DataUsable,
        StartupPrerequisite::SessionUsable,
        StartupPrerequisite::ActivationApproved,
    ] {
        state.record_startup(prerequisite, true);
    }
}

/// The id of the startup hold.
pub fn startup_id(state: &ControlsState) -> HoldId {
    state
        .holds()
        .find(|hold| hold.key.reason() == Reason::Startup)
        .unwrap()
        .id
}

/// The emitter of control 10, which enforces risk rule 1.
pub fn ten() -> Emitter {
    emitters(1).take_control(ControlId(10)).unwrap()
}

/// The emitters of a partition built from `config(holds)`.
pub fn emitters(holds: usize) -> Emitters {
    ControlsState::new(&config(holds)).unwrap().1
}

/// A snapshot of `state`, owned.
pub fn snap(state: &mut ControlsState) -> ControlsSnapshot {
    state.snapshot().clone()
}

/// The control ran and passed at `secs`.
pub fn passes(state: &mut ControlsState, control: u32, secs: i64) {
    let emitter = emitters(1).take_control(ControlId(control)).unwrap();
    assert!(state.record_run(
        &emitter,
        LastRun {
            at: Some(at(secs)),
            result: Some(RunResult::Pass),
            finding: None,
        },
    ));
}

/// A node that has finished startup: reconciled and its startup hold released.
pub fn running(holds: usize) -> ControlsState {
    let mut state = ControlsState::try_new(&config(holds)).unwrap();
    ready(&mut state);
    let id = startup_id(&state);
    assert!(state.release_by_operator(id, OPERATOR, at(1)).result.is_ok());
    state
}

/// A request of control 10 for a hold with the finding code `reason`.
pub fn request(scope: RiskScope, reason: u16, restriction: Restriction, release: ReleaseRule) -> HoldRequest {
    ten().request(scope, Reason::Finding(reason), restriction, release)
}

pub fn owner(name: &str) -> Owner {
    Owner {
        account: account(),
        strategy: ME,
        instrument: instrument(name),
    }
}

/// Risk state and a book with the strategy long 100 ACME, so a sale reduces and a purchase does
/// not.
pub struct Risk {
    state: RiskState,
    book: Book,
    policies: Policies,
    marks: Vec<Mark>,
}

fn risk_config() -> risk_engine::Config {
    risk_engine::Config {
        reservations: NonZeroUsize::new(16).unwrap(),
        positions: NonZeroUsize::new(8).unwrap(),
        windows: vec![WindowConfig {
            scope: RiskScope::Node,
            retention: Duration::from_secs(100),
            entries: NonZeroUsize::new(32).unwrap(),
        }],
    }
}

/// A rule covering the node and the instruments ACME and OTHER, numbered `rule`.
pub fn policy(rule: u32) -> Policy {
    Policy {
        rule: RuleId(rule),
        scope: RiskScope::Node,
        instruments: vec![instrument("ACME"), instrument("OTHER")],
        order_kinds: vec![OrderKind::Limit],
        phases: vec![ExecutionPhase::Continuous],
        position_rule: PositionRule::LongShort,
        max_position: size("1000"),
        max_order_quantity: size("1000"),
        max_order_notional: CurrencyCaps(vec![(usd(), Notional::from_decimal(dec("1000000")).unwrap())]),
        period: Period {
            window: Duration::from_secs(10),
            quantity: size("10000"),
            notional: CurrencyCaps(vec![(usd(), Notional::from_decimal(dec("10000000")).unwrap())]),
        },
        collar_distance: price("50"),
        rate: Rate {
            window: Duration::from_secs(10),
            max: 100,
        },
        max_exposure: ExposureCaps {
            quantity: size("1000"),
            notional: CurrencyCaps(vec![(usd(), Notional::from_decimal(dec("10000000")).unwrap())]),
        },
    }
}

/// The policies of a risk engine that enforces these rules.
pub fn policies(rules: &[u32]) -> Policies {
    Policies::new(
        7,
        rules.iter().map(|rule| policy(*rule)).collect(),
        &risk_config(),
    )
    .unwrap()
}

pub fn risk() -> Risk {
    let mut book = Book::new(
        account(),
        Limits {
            positions: 4,
            lots_per_position: 8,
            currencies: 2,
            accounting_identities: 4,
            waiting_fees: 2,
        },
        vec![Balance::new(dec("1000000"), usd())],
    )
    .unwrap();
    let mut state = RiskState::try_new(&risk_config()).unwrap();
    // Book a purchase of 100 ACME as the ledger, the book and the risk state see it.
    let mut ledger = ExecutionLedger::new(100, Duration::from_secs(3600)).unwrap();
    ledger.restore(at(0), []).unwrap();
    let order = ClientOrderId::new("held-1").unwrap();
    let execution = Execution {
        scope: account(),
        instrument: instrument("ACME"),
        client_order_id: order,
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new("exec-1").unwrap(),
            quantity: qty("100"),
            price: price("100"),
            executed_at: at(0),
        },
        currency: usd(),
    };
    let place = PlaceOrder::new(
        CommandId::new("place-1").unwrap(),
        order,
        account(),
        instrument("ACME"),
        OrderSide::Buy,
        qty("100"),
        None,
        phase(),
        1000,
    );
    let Admission::New(new) = ledger.admit(execution, at(0)).unwrap() else {
        panic!("expected a new execution")
    };
    new.apply(&mut Order::new(&place), &mut book).unwrap();
    state
        .book_unreserved_fill(&owner("ACME"), OrderSide::Buy, qty("100"))
        .unwrap();
    Risk {
        state,
        book,
        policies: policies(&[1]),
        marks: vec![Mark {
            instrument: instrument("ACME"),
            currency: usd(),
            revision: 1,
            reference: Some(price("100")),
            closed: false,
        }],
    }
}

fn phase() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase: ExecutionPhase::Continuous,
    }
}

impl Risk {
    /// The book with the strategy's 100 ACME, for a risk partition of your own.
    pub fn book(&self) -> &Book {
        &self.book
    }

    /// Risk's proof for a limit order on ACME. A sale of 10 reduces; a purchase does not.
    pub fn passed(&mut self, id: &str, side: OrderSide) -> PassedOrder {
        self.passed_with(id, side, phase(), at(1000), at(5))
    }

    /// [`Self::passed`] in `phase`, with `deadline`, decided at `now`.
    pub fn passed_with(
        &mut self,
        id: &str,
        side: OrderSide,
        phase: PhaseId,
        deadline: Timestamp,
        now: Timestamp,
    ) -> PassedOrder {
        let proposal = Proposal {
            client_order_id: ClientOrderId::new(id).unwrap(),
            account: account(),
            instrument: instrument("ACME"),
            side,
            quantity: qty("10"),
            limit: price("100"),
            phase,
            deadline,
        };
        let spec =
            InstrumentSpec::new(dec("0.01"), dec("1"), Decimal::ZERO, usd(), PriceSign::Positive).unwrap();
        let view = View {
            now,
            spec,
            spec_revision: 1,
            marks: &self.marks,
            books: &[&self.book],
        };
        self.state.admit(&self.policies, &view, ME, &proposal).unwrap()
    }

    /// The proof of a reserved order checked again at `now`.
    pub fn recheck(&mut self, proposal: &Proposal, generation: u64, now: Timestamp) -> PassedOrder {
        let spec =
            InstrumentSpec::new(dec("0.01"), dec("1"), Decimal::ZERO, usd(), PriceSign::Positive).unwrap();
        let view = View {
            now,
            spec,
            spec_revision: 1,
            marks: &self.marks,
            books: &[&self.book],
        };
        self.state
            .recheck(&self.policies, &view, ME, proposal, generation)
            .unwrap()
    }
}
