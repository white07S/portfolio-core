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
    ApprovalPolicy, ApprovalRule, Approvals, BarField, CROSS_SOURCE, Control, ControlId, ControlType,
    Detector, DetectorFault, Emitters, FactKind, Finding, Findings, LastTest, Outcome, PriceComparison,
    Register, Registration, ReleaseRule, Restriction, Severity, Trigger,
};
use data_engine::{BarInterval, DataConfig, Revision};
use ids::{ExecutionPhase, PhaseId, SessionId};
use instruments::{Instrument, InstrumentSet};
use market::{AUCTION, CONTINUOUS, milliseconds, ns};
use market_data::SourceTag;
use money::{Currency, Notional};
use node::{Node, NodeConfig, Production, ProductionChain, StateConfig};
use risk_engine::{Policies, RiskScope};
use rust_decimal::Decimal;
use strategy_engine::Strategy;
use timers::{BarIntervals, BarScheduleId, Calendar, Interval, Listing, PhaseIntervals, SessionIntervals};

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
    /// The most reconcile and release commands remembered; the default if not set.
    pub(crate) commands: Option<usize>,
    pub(crate) audit: bool,
    pub(crate) each_activation: bool,
    /// A detector that finds once, at the instrument's scope.
    pub(crate) detector: bool,
    /// How old the reference quote may grow; 20 seconds if not set.
    pub(crate) quote_max_age_ms: Option<u64>,
    /// Venue `V1` guarantees that a command it has not seen never takes effect.
    pub(crate) final_absence: bool,
    /// A calendar with a closing auction and a weekend instead of one long session.
    pub(crate) sessions: bool,
    /// Bars of ACME from two sources, expected by that calendar. Needs `sessions`.
    pub(crate) bars: bool,
    /// The two bar sources are compared and a divergence halts ACME. Needs `bars`.
    pub(crate) compared: bool,
    /// A second instrument, `OTHER`, with a quote stream that ages out after 300 ms. Needs
    /// `sessions`, whose calendar lists it.
    pub(crate) second: bool,
    /// Room for one order, and executions and closed orders kept for 100 ms.
    pub(crate) one_order: bool,
    /// The most rows of one order report execution stages; 8 if not set.
    pub(crate) report_rows: Option<usize>,
    /// The most rows and orders execution compares in a turn; 8 if not set.
    pub(crate) report_step: Option<usize>,
    /// The most steps of one report's comparison the books take in a turn; 8 if not set.
    pub(crate) comparison_step: Option<usize>,
    /// The checked policies cap an order at this quantity instead of the usual one.
    pub(crate) max_order_quantity: Option<i64>,
    /// The node has a calendar of its own, whose coverage ends then, in milliseconds.
    pub(crate) coverage_end_ms: Option<i64>,
    /// The books also bind source 1 for dividends.
    pub(crate) dividends: bool,
    /// The books also bind source 1 for conversions.
    pub(crate) conversions: bool,
    /// The books also bind source 1 for foreign evidence.
    pub(crate) foreign_evidence: bool,
    /// The most open lots of one position; 4 if not set.
    pub(crate) lots_per_position: Option<usize>,
    /// Each account's book also holds 500 of EUR, beside its 1000 of USD.
    pub(crate) euro_cash: bool,
    /// An additional contract checked only in reports of A1.
    pub(crate) left_out: Option<portfolio::LeftOut>,
}

/// The sources of the two bar streams.
pub(crate) const BARS: [u16; 2] = [2, 3];
/// The length of a bar and the time it may arrive late, in milliseconds.
pub(crate) const BAR_MS: i64 = 500;
pub(crate) const BAR_GRACE_MS: i64 = 100;

fn span(start: i64, end: i64) -> Interval {
    Interval {
        start: ms(start),
        end: ms(end),
    }
}

/// Continuous entry until 1900 ms, a closing auction with entry from 1500 ms and its cut-off at
/// 2200 ms, a close from 3000 ms to 6000 ms, and continuous entry again.
fn weekend(instruments: &[&str]) -> Calendar {
    let session = SessionId::new(1);
    let listings = instruments
        .iter()
        .map(|name| Listing {
            venue: common::account().venue(),
            instrument: instrument(name),
            session,
        })
        .collect();
    let sessions = vec![SessionIntervals {
        id: session,
        intervals: vec![span(0, 3_000), span(6_000, 20_000)],
    }];
    let phase = |id, execution, entry, cut_off| PhaseIntervals {
        id,
        execution,
        entry,
        cut_off: ms(cut_off),
    };
    let bars = [0, 6_000]
        .into_iter()
        .flat_map(|open| (0..6).map(move |n| span(open + n * BAR_MS, open + (n + 1) * BAR_MS)))
        .collect();
    Calendar::new(1, span(0, 20_000), sessions, listings)
        .unwrap()
        .with_bars(vec![BarIntervals {
            id: BarScheduleId::new(1),
            session,
            intervals: bars,
        }])
        .unwrap()
        .with_phases(vec![
            phase(CONTINUOUS, span(0, 2_000), span(0, 2_000), 1_900),
            phase(AUCTION, span(2_000, 3_000), span(1_500, 2_500), 2_200),
            phase(REOPENED, span(6_000, 20_000), span(6_000, 20_000), 15_000),
        ])
        .unwrap()
}

/// Continuous trading after the close.
pub(crate) const REOPENED: PhaseId = PhaseId {
    occurrence: 2,
    ..CONTINUOUS
};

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
    policies_of(policy())
}

pub(crate) fn policy() -> risk_engine::Policy {
    let mut policy = common::policy(1);
    policy.phases.push(ExecutionPhase::ClosingAuction);
    policy.max_exposure.notional = risk_engine::CurrencyCaps(vec![(
        usd(),
        Notional::from_decimal(Decimal::from(5_000)).unwrap(),
    )]);
    policy
}

fn policies_of(policy: risk_engine::Policy) -> Policies {
    Policies::new(7, vec![policy], &risk_config()).unwrap()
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
    let mut checked = policy();
    if let Some(cap) = setup.max_order_quantity {
        checked.max_order_quantity = money::Size::from_decimal(Decimal::from(cap)).unwrap();
    }
    controls_config_with(setup, &policies_of(checked))
}

/// The same configuration, checked against `checked`.
pub(crate) fn controls_config_with(setup: Setup, checked: &Policies) -> controls_engine::Config {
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
    if setup.compared {
        register.push(Control {
            kind: ControlType::Detective,
            trigger: Trigger::OnFact,
            version: 1,
            last_test: LastTest::NotTested,
            ..common::control(21)
        });
    }
    let config = controls_engine::Config::new(
        Arc::new(Register::new(register).unwrap()),
        Arc::new(common::principals()),
        NonZeroUsize::new(8).unwrap(),
        checked,
    )
    .unwrap()
    .with_approvals(approvals)
    .with_command_capacity(
        setup
            .commands
            .map_or(controls_engine::DEFAULT_COMMAND_CAPACITY, |commands| {
                NonZeroUsize::new(commands).unwrap()
            }),
    );
    if setup.compared {
        let registration = Registration {
            control: ControlId(21),
            implementation: CROSS_SOURCE.to_owned(),
            scopes: vec![RiskScope::Instrument(instrument("ACME"))],
            subscriptions: vec![FactKind::Data],
            parameters: std::collections::BTreeMap::new(),
            state_schema_version: 1,
            restriction: Restriction::Halt,
            release: ReleaseRule::Operator,
            state_bytes: 0,
            max_findings: 4,
            price_comparison: Some(PriceComparison {
                sources: BARS.map(SourceTag::new),
                instrument: instrument("ACME"),
                bar_interval: BarInterval(1),
                field: BarField::Close,
                threshold: data::price("0.5"),
                grace: Duration::from_millis(BAR_GRACE_MS.unsigned_abs()),
                pending: 4,
            }),
        };
        return config
            .with_detectors(vec![registration], &[], Duration::from_secs(1))
            .unwrap();
    }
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

pub(crate) fn data_config(setup: Setup) -> DataConfig {
    let bounds = serde_json::json!({"min_price": "1", "max_price": "1000", "max_quantity": "1000"});
    let quotes = |instrument: &str, max_age: u64| {
        serde_json::json!({
            "source": 1, "instrument": instrument, "revision": 1, "kind": "quote",
            "continuity": "ingress_counter", "generation": 7, "baseline_sequence": 0,
            "venue": "V1", "max_age": max_age, "bounds": bounds,
        })
    };
    let mut streams = vec![quotes("ACME", 20_000_000_000)];
    let mut names = vec!["ACME"];
    if setup.second {
        streams.push(quotes("OTHER", 300_000_000));
        names.push("OTHER");
    }
    if setup.bars {
        streams.extend(BARS.map(|source| {
            serde_json::json!({
                "source": source, "instrument": "ACME", "revision": 1, "kind": "bar",
                "bar_interval": 1, "continuity": "ingress_counter", "generation": 1,
                "baseline_sequence": 0, "bar_schedule": 1,
                "bar_grace": BAR_GRACE_MS * 1_000_000, "bounds": bounds,
            })
        }));
    }
    let references: Vec<_> = names
        .iter()
        .map(|name| serde_json::json!({"instrument": name, "source": 1, "field": "midpoint"}))
        .collect();
    let settings = serde_json::from_value(serde_json::json!({
        "capacity": {"instruments": names.len(), "revisions": 2, "streams": streams.len()},
        "streams": streams,
        "references": references,
    }))
    .unwrap();
    let mut revisions = data::config().revisions;
    if setup.second {
        let loaded: Vec<_> = revisions
            .iter()
            .map(|revision| {
                let first = revision.instruments.get(&instrument("ACME")).unwrap().clone();
                let other = Instrument {
                    id: instrument("OTHER"),
                    ..first.clone()
                };
                Revision {
                    revision: revision.revision,
                    instruments: InstrumentSet::new(vec![first, other]).unwrap(),
                }
            })
            .collect();
        revisions = loaded.into();
    }
    let calendar = if setup.sessions {
        weekend(&names)
    } else {
        milliseconds()
    };
    DataConfig {
        settings,
        revisions,
        calendar: Arc::new(calendar),
    }
}

pub(crate) fn state_config(setup: Setup, controls: controls_engine::Config) -> StateConfig<ProductionChain> {
    let instruments: &[&str] = if setup.second {
        &["ACME", "OTHER"]
    } else {
        &["ACME"]
    };
    let strategy = serde_json::from_value(serde_json::json!({
        "registrations": [{
            "tag": common::ME.0, "implementation": "scripted", "version": 1, "state_schema_version": 1,
            "accounts": [{"venue": "V1", "account": "A1"}], "instruments": instruments, "closing_auction": setup.sessions,
            "capacity": {"state_bytes": 1, "pending": 8, "timers": 1, "emissions": 2}
        }]
    }))
    .unwrap();
    let (orders, retention) = if setup.one_order {
        (1, 100_000_000_u64)
    } else {
        (8, 100_000_000_000_u64)
    };
    let execution = serde_json::from_value(serde_json::json!({
        "id_namespace": "node-a",
        "command_ttl": 5_000_000_000_u64,
        "capacity": {"orders": orders, "report_rows": setup.report_rows.unwrap_or(8),
            "report_step": setup.report_step.unwrap_or(8), "sweep_step": 1},
        "ledger": {"capacity": 8, "retention": retention}
    }))
    .unwrap();
    let mut kinds = vec!["fee", "deposit", "adoption"];
    if setup.dividends {
        kinds.push("dividend");
    }
    if setup.conversions {
        kinds.push("conversion");
    }
    if setup.foreign_evidence {
        kinds.push("foreign_evidence");
    }
    let book = |account: &str| {
        let mut opening_cash = vec![serde_json::json!({"currency": "USD", "scale": 2, "amount": "1000"})];
        if setup.euro_cash {
            opening_cash.push(serde_json::json!({"currency": "EUR", "scale": 2, "amount": "500"}));
        }
        serde_json::json!({
            "venue": "V1", "account": account,
            "opening_cash": opening_cash,
            "limits": {"positions": 2, "lots_per_position": setup.lots_per_position.unwrap_or(4),
                "currencies": opening_cash.len()},
            "accounting_sources": [{"source": 1, "kinds": kinds}]
        })
    };
    let mut portfolio: portfolio_engine::Settings = serde_json::from_value(serde_json::json!({
        "books": [book("A1"), book("A2")],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": GRACE_MS * 1_000_000,
        "report_max_age": 100_000_000_000_u64,
        "capacity": {"report_rows": 8, "comparison_step": setup.comparison_step.unwrap_or(8), "foreign_evidence": 4}
    }))
    .unwrap();
    portfolio.books[0].left_out.extend(setup.left_out);
    let calendars: Vec<Calendar> = setup
        .coverage_end_ms
        .map(|end| Calendar::new(1, span(0, end), Vec::new(), Vec::new()).unwrap())
        .into_iter()
        .collect();
    StateConfig {
        timers: 8,
        calendars: calendars.into(),
        data: data_config(setup),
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
    let mut state = state_config(setup, controls);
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
