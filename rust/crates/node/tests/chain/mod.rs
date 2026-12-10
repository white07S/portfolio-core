//! The production chain's configuration and composition, shared by the tests that drive it in
//! single turns and by those that drive it with the commit runner.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "shared by test files; tests fail by panicking and use small invented numbers"
)]

#[path = "../../../controls-engine/tests/common/mod.rs"]
pub(crate) mod common;
#[path = "../../../data-engine/tests/common/mod.rs"]
pub(crate) mod data;
#[path = "../../../controls-engine/tests/common/market.rs"]
pub(crate) mod market;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use clock::Timestamp;
use common::instrument;
use controls_engine::{
    ApprovalPolicy, ApprovalRule, Approvals, Control, ControlId, ControlType, Detector, DetectorFault,
    Emitters, FactKind, Finding, Findings, Outcome, Register, Registration, ReleaseRule, Restriction,
    Severity, Trigger,
};
use data_engine::DataConfig;
use market::{milliseconds, ns};
use market_data::SourceTag;
use money::{Currency, Notional};
use node::{Node, NodeConfig, Production, ProductionChain, StateConfig};
use risk_engine::{Policies, RiskScope};
use rust_decimal::Decimal;
use strategy_engine::Strategy;

pub(crate) const MONITOR: SourceTag = SourceTag::new(9);
pub(crate) const GRACE_MS: i64 = 100;

pub(crate) fn ms(millis: i64) -> Timestamp {
    ns(millis * 1_000_000)
}

pub(crate) fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Setup {
    pub(crate) each_order: bool,
    pub(crate) audit: bool,
    pub(crate) each_activation: bool,
    /// A detector that finds once, at the instrument's scope.
    pub(crate) detector: bool,
    /// How old the reference quote may grow; 20 seconds if not set.
    pub(crate) quote_max_age_ms: Option<u64>,
    /// Venue `V1` guarantees that a command it has not seen never takes effect.
    pub(crate) final_absence: bool,
}

/// Raises one finding on the first hold it hears of.
pub(crate) struct Probe;

impl Detector for Probe {
    fn name(&self) -> &str {
        "probe"
    }

    fn version(&self) -> u32 {
        3
    }

    fn evaluate(
        &self,
        _: &controls_engine::Context<'_>,
        _: controls_engine::Fact<'_>,
        state: &mut [u8],
        out: &mut Findings<'_>,
    ) -> Result<(), DetectorFault> {
        if std::mem::replace(&mut state[0], 1) != 0 {
            return Ok(());
        }
        out.push(Outcome::Found(Finding {
            scope: RiskScope::Instrument(instrument("ACME")),
            severity: Severity::Critical,
            reason: 3,
            restriction: Restriction::Halt,
            observed: [None, None],
            limit: None,
            comparison: None,
        }))
    }
}

pub(crate) fn policies() -> Policies {
    let mut policy = common::policy(1);
    policy.max_exposure.notional = risk_engine::CurrencyCaps(vec![(
        usd(),
        Notional::from_decimal(Decimal::from(5_000)).unwrap(),
    )]);
    let config = risk_config();
    Policies::new(7, vec![policy], &config).unwrap()
}

pub(crate) fn risk_config() -> risk_engine::Config {
    risk_engine::Config {
        reservations: NonZeroUsize::new(8).unwrap(),
        positions: NonZeroUsize::new(8).unwrap(),
        windows: vec![risk_engine::WindowConfig {
            scope: RiskScope::Node,
            retention: Duration::from_secs(100),
            entries: NonZeroUsize::new(32).unwrap(),
        }],
    }
}

pub(crate) fn controls_config(setup: Setup) -> controls_engine::Config {
    let activation = ApprovalRule {
        scope: RiskScope::Node,
        policy: ApprovalPolicy::EachActivation,
    };
    let asked = |rules| Approvals::new(rules, Duration::from_millis(1_000), 4).unwrap();
    let approvals = if setup.each_order {
        asked(Vec::new())
    } else if setup.each_activation {
        asked(vec![activation])
    } else {
        Approvals::none()
    };
    let mut register = common::controls();
    if setup.detector {
        register.push(Control {
            kind: ControlType::Detective,
            trigger: Trigger::Timer(Duration::from_secs(10)),
            ..common::control(20)
        });
    }
    let config = controls_engine::Config::new(
        Arc::new(Register::new(register).unwrap()),
        Arc::new(common::principals()),
        NonZeroUsize::new(8).unwrap(),
        &policies(),
    )
    .unwrap()
    .with_approvals(approvals);
    if !setup.detector {
        return config;
    }
    let registration = Registration {
        control: ControlId(20),
        implementation: "probe".to_owned(),
        scopes: vec![RiskScope::Instrument(instrument("ACME"))],
        subscriptions: vec![FactKind::Control],
        parameters: std::collections::BTreeMap::new(),
        state_schema_version: 1,
        restriction: Restriction::Halt,
        release: ReleaseRule::Operator,
        state_bytes: 1,
        max_findings: 1,
        price_comparison: None,
    };
    config
        .with_detectors(vec![registration], &[Arc::new(Probe)], Duration::from_secs(1))
        .unwrap()
}

pub(crate) fn data_config() -> DataConfig {
    let settings = serde_json::from_value(serde_json::json!({
        "capacity": {"instruments": 1, "revisions": 2, "streams": 1},
        "streams": [{
            "source": 1, "instrument": "ACME", "revision": 1, "kind": "quote",
            "continuity": "ingress_counter", "generation": 7, "baseline_sequence": 0,
            "venue": "V1", "max_age": 20_000_000_000_u64,
            "bounds": {"min_price": "1", "max_price": "1000", "max_quantity": "1000"}
        }],
        "references": [{"instrument": "ACME", "source": 1, "field": "midpoint"}]
    }))
    .unwrap();
    DataConfig {
        settings,
        revisions: data::config().revisions,
        calendar: Arc::new(milliseconds()),
    }
}

pub(crate) fn state_config(controls: controls_engine::Config) -> StateConfig<ProductionChain> {
    let strategy = serde_json::from_value(serde_json::json!({
        "registrations": [{
            "tag": common::ME.0, "implementation": "scripted", "version": 1, "state_schema_version": 1,
            "accounts": [{"venue": "V1", "account": "A1"}], "instruments": ["ACME"],
            "capacity": {"state_bytes": 1, "pending": 8, "timers": 1, "emissions": 2}
        }]
    }))
    .unwrap();
    let execution = serde_json::from_value(serde_json::json!({
        "id_namespace": "node-a",
        "command_ttl": 5_000_000_000_u64,
        "capacity": {"orders": 8, "report_rows": 8, "report_step": 8, "sweep_step": 1},
        "ledger": {"capacity": 8, "retention": 100_000_000_000_u64}
    }))
    .unwrap();
    let book = |account: &str| {
        serde_json::json!({
            "venue": "V1", "account": account,
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "1000"}],
            "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": [{"source": 1, "kinds": ["fee"]}]
        })
    };
    let portfolio = serde_json::from_value(serde_json::json!({
        "books": [book("A1"), book("A2")],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": GRACE_MS * 1_000_000,
        "report_max_age": 100_000_000_000_u64,
        "capacity": {"report_rows": 8, "comparison_step": 8, "foreign_evidence": 4}
    }))
    .unwrap();
    StateConfig {
        timers: 8,
        calendars: Vec::new().into(),
        data: data_config(),
        strategy,
        risk: risk_config(),
        controls,
        execution,
        portfolio,
    }
}

/// A node and its chain, built as a process would build them, with `strategy` as the one
/// registration's implementation and `bundle` in place of the configuration's own emitters.
pub(crate) fn compose<S: Strategy>(
    setup: Setup,
    bundle: Option<Emitters>,
    strategy: S,
) -> (Node<ProductionChain>, Production<S>) {
    let (controls, emitters) = controls_config(setup).issue_emitters();
    let mut state = state_config(controls);
    if let Some(age) = setup.quote_max_age_ms {
        state.data.settings.streams[0].max_age = Some(age * 1_000_000);
    }
    if setup.final_absence {
        let venue = serde_json::json!({"venue": "V1", "behaviour": {"duplicate_send": "refused", "absence_is_final": true}});
        state.execution.venues = vec![serde_json::from_value(venue).unwrap()];
    }
    let chain = Production::try_new(
        &state,
        bundle.unwrap_or(emitters),
        policies(),
        vec![(common::ME, strategy)],
        setup.audit.then_some(MONITOR),
    )
    .unwrap();
    let node = Node::try_new(NodeConfig {
        messages: 64,
        outputs: 64,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(100),
        subscriptions: Production::<S>::subscriptions().unwrap(),
        state,
    })
    .unwrap();
    (node, chain)
}
