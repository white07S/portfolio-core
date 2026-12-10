//! The production chain in whole turns: the six real engines with fake ports.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../controls-engine/tests/common/mod.rs"]
mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;
#[path = "../../controls-engine/tests/common/market.rs"]
mod market;

use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use cache::{Read, Write};
use clock::Timestamp;
use common::{APPROVER, OPERATOR, account, instrument};
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use controls_engine::{
    ApprovalStatus, Approvals, ControlsState, DecisionCode, Emitters, Reason as HoldReason, Register,
    TradingState,
};
use data_engine::{DataConfig, DataState};
use execution_engine::{Command, ExecutionState};
use journal::{Disposition, RecordSeq, TurnId};
use market::{CONTINUOUS, milliseconds, ns};
use market_data::SourceTag;
use money::{Currency, Notional, Price, Quantity};
use node::{
    AUDIT_LOG_VENUE, AccountingInput, Approval, ApprovalFact, Books, BreachCause, Cleared, Code, CommandData,
    ControlsEmitter, ControlsViews, DataEmitter, DataViews, Engine, Engines, Event, ExecutionEmitter,
    ExecutionViews, Fact, FillViews, HoldRequest, Input, LifecycleInput, MarketData, Node, NodeConfig,
    OperatorCommand, OperatorInput, OrderChange, OutputData, Passed, PortfolioEmitter, PortfolioViews,
    Production, ProductionChain, ReceivedInput, ReconciliationRow, RiskEmitter, RiskViews, Scope, Selection,
    StateConfig, StrategyEmitter, StrategyViews, TurnError, VenueFact, Verdict, Views,
};
use orders::{Execution, Fill, Status};
use portfolio::{Balance, ExecutionFee, ReportedPosition};
use portfolio_engine::PortfolioState;
use risk_engine::{Policies, RiskScope, RiskState};
use rust_decimal::Decimal;
use strategy_engine::{
    Context, Emitter as Out, Intent, OrderFact, Proposal, Strategy, StrategyFault, StrategyState,
};

const MONITOR: SourceTag = SourceTag::new(9);
const GRACE_MS: i64 = 100;
type Outputs = Vec<OutputData<CommandData>>;

fn ms(millis: i64) -> Timestamp {
    ns(millis * 1_000_000)
}

fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

fn other_account() -> orders::Scope {
    orders::Scope::new("V1", "A2").unwrap()
}

/// The order the strategy proposes at its next observation.
#[derive(Debug, Clone, Copy)]
struct Wish {
    id: &'static str,
    quantity: i64,
    /// In nanoseconds.
    deadline: i64,
}

#[derive(Debug, Default)]
struct Script {
    next: Option<Wish>,
    /// Ask for a halt of itself in the same callback as the next order.
    halt: bool,
    /// The order facts the strategy was told.
    told: Vec<OrderFact>,
    /// The attributed position it read at its last observation.
    attributed: Option<Decimal>,
}

#[derive(Debug, Clone, Default)]
struct Scripted(Rc<RefCell<Script>>);

impl Strategy for Scripted {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Context<'_>,
        _: &mut [u8],
        out: &mut Out<'_, O>,
    ) -> Result<(), StrategyFault> {
        let mut script = self.0.borrow_mut();
        match context.event {
            strategy_engine::Event::Observation(_) => {
                script.attributed = context.attribution.positions().map(|held| held.quantity).next();
            }
            strategy_engine::Event::Order(fact) => script.told.push(fact),
            strategy_engine::Event::Timer { .. }
            | strategy_engine::Event::Fee { .. }
            | strategy_engine::Event::Movement(_) => return Ok(()),
        }
        if let Some(wish) = script.next.take() {
            let side = if wish.quantity < 0 {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            };
            out.place(Proposal {
                client_order_id: ClientOrderId::new(wish.id).unwrap(),
                account: account(),
                instrument: instrument("ACME"),
                side,
                quantity: Quantity::from_decimal(Decimal::from(wish.quantity.abs())).unwrap(),
                limit: Price::from_decimal(Decimal::from(10)).unwrap(),
                phase: CONTINUOUS,
                deadline: ns(wish.deadline),
            })?;
            if std::mem::take(&mut script.halt) {
                out.request_hold(strategy_engine::Hold::Halt)?;
            }
        }

        Ok(())
    }
}

/// The production chain, able to fail one sweep turn.
struct Chain {
    chain: Production<Scripted>,
    fail_sweep: bool,
}

#[rustfmt::skip]
impl Engines<ProductionChain> for Chain {
    fn data(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, DataState>,
        d: DataViews<'_, ProductionChain>, e: DataEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.data(a, b, c, d, e)
    }
    fn strategy(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, StrategyState>,
        d: StrategyViews<'_, ProductionChain>, e: StrategyEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.strategy(a, b, c, d, e)
    }
    fn disposition(&mut self, a: &ReceivedInput, b: &OrderChange, c: Write<'_, StrategyState>,
        d: StrategyViews<'_, ProductionChain>, e: StrategyEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.disposition(a, b, c, d, e)
    }
    fn continuation(&self, a: Views<'_, ProductionChain>) -> Option<LifecycleInput> {
        self.chain.continuation(a)
    }
    fn breaches(&mut self, a: &ReceivedInput, b: BreachCause, c: Read<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.breaches(a, b, c, d, e)
    }
    fn risk(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.risk(a, b, c, d, e)
    }
    fn check(&mut self, a: &ReceivedInput, b: Intent, c: Write<'_, RiskState>,
        d: RiskViews<'_, ProductionChain>, e: RiskEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.check(a, b, c, d, e)
    }
    fn controls(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.controls(a, b, c, d, e)
    }
    fn clear(&mut self, a: &ReceivedInput, b: Passed, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.clear(a, b, c, d, e)
    }
    fn apply_hold(&mut self, a: &ReceivedInput, b: HoldRequest, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.apply_hold(a, b, c, d, e)
    }
    fn preventative(&mut self, a: &ReceivedInput, c: Write<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.preventative(a, c, d, e)
    }
    fn permit(&mut self, a: &ReceivedInput, b: &Command, c: Read<'_, ControlsState>,
        d: ControlsViews<'_, ProductionChain>, e: ControlsEmitter<'_, ProductionChain>) -> Result<Verdict, TurnError> {
        self.chain.permit(a, b, c, d, e)
    }
    fn place(&mut self, a: &ReceivedInput, b: Cleared, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, ProductionChain>, e: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.place(a, b, c, d, e)
    }
    fn execution(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, ProductionChain>, e: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        if matches!(b, Event::Input(Input::Lifecycle(LifecycleInput::SweepContinue)))
            && std::mem::take(&mut self.fail_sweep)
        {
            return Err(TurnError {
                code: Code::CapacityReached,
                scope: Scope::Node,
                correlation: node::Correlation::default(),
            });
        }
        self.chain.execution(a, b, c, d, e)
    }
    fn fill(&mut self, a: &ReceivedInput, b: &Execution, c: Write<'_, ExecutionState>,
        d: Books<'_, PortfolioState>, e: FillViews<'_, ProductionChain>,
        f: ExecutionEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.fill(a, b, c, d, e, f)
    }
    fn portfolio(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, PortfolioState>,
        d: PortfolioViews<'_, ProductionChain>, e: PortfolioEmitter<'_, ProductionChain>) -> Result<(), TurnError> {
        self.chain.portfolio(a, b, c, d, e)
    }
}

#[derive(Clone, Copy, Default)]
struct Setup {
    each_order: bool,
    audit: bool,
}

fn policies() -> Policies {
    let mut policy = common::policy(1);
    policy.max_exposure.notional = risk_engine::CurrencyCaps(vec![(
        usd(),
        Notional::from_decimal(Decimal::from(5_000)).unwrap(),
    )]);
    let config = risk_config();
    Policies::new(7, vec![policy], &config).unwrap()
}

fn risk_config() -> risk_engine::Config {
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

fn controls_config(setup: Setup) -> controls_engine::Config {
    let approvals = if setup.each_order {
        Approvals::new(Vec::new(), Duration::from_millis(1_000), 4).unwrap()
    } else {
        Approvals::none()
    };
    controls_engine::Config::new(
        Arc::new(Register::new(common::controls()).unwrap()),
        Arc::new(common::principals()),
        NonZeroUsize::new(8).unwrap(),
        &policies(),
    )
    .unwrap()
    .with_approvals(approvals)
}

fn data_config() -> DataConfig {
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

fn state_config(controls: controls_engine::Config) -> StateConfig<ProductionChain> {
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

/// A node and its chain, built as a process would build them.
fn build(setup: Setup, bundle: Option<Emitters>) -> (Node<ProductionChain>, Chain, Scripted) {
    let (controls, emitters) = controls_config(setup).issue_emitters();
    let state = state_config(controls);
    let scripted = Scripted::default();
    scripted.0.borrow_mut().told.reserve(64);
    let chain = Production::try_new(
        &state,
        bundle.unwrap_or(emitters),
        policies(),
        vec![(common::ME, scripted.clone())],
        setup.audit.then_some(MONITOR),
    )
    .unwrap();
    let node = Node::try_new(NodeConfig {
        messages: 64,
        outputs: 64,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(100),
        subscriptions: Production::<Scripted>::subscriptions().unwrap(),
        state,
    })
    .unwrap();
    let chain = Chain {
        chain,
        fail_sweep: false,
    };
    (node, chain, scripted)
}

struct Run {
    setup: Setup,
    node: Node<ProductionChain>,
    chain: Chain,
    script: Scripted,
    turns: u64,
    quotes: u64,
    reports: u32,
    /// What a restart replays: each input with the order its strategy then wished for.
    log: Vec<(i64, SourceTag, Input, Option<Wish>)>,
}

impl Run {
    fn new(setup: Setup) -> Self {
        let (node, chain, script) = build(setup, None);
        Self {
            setup,
            node,
            chain,
            script,
            turns: 0,
            quotes: 0,
            reports: 0,
            log: Vec::new(),
        }
    }

    /// A started, reconciled and activated node.
    fn active() -> Self {
        Self::activated(Setup::default())
    }

    fn activated(setup: Setup) -> Self {
        let mut run = Self::new(setup);
        run.start(100);
        run.activate(110);
        assert_eq!(run.trading(), TradingState::Active);
        run
    }

    /// `Start`, a connected venue and a first quote.
    fn start(&mut self, now: i64) {
        self.step(now, Input::Lifecycle(LifecycleInput::Start));
        self.session(now);
        self.quote(now);
    }

    /// Both accounts reconciled, then the operator's release.
    fn activate(&mut self, now: i64) -> Outputs {
        self.report(account(), 0, 1_000, now);
        self.report(other_account(), 0, 1_000, now + 1);
        self.release(Engine::Kernel, Scope::Node, now + 2)
    }

    fn session(&mut self, now: i64) -> Outputs {
        let venue = ids::VenueId::new("V1").unwrap();
        self.step(
            now,
            Input::Venue(VenueFact::SessionStatus {
                venue,
                connected: true,
            }),
        )
    }

    fn audit(&mut self, healthy: bool, now: i64) -> Outputs {
        let venue = ids::VenueId::new(AUDIT_LOG_VENUE).unwrap();
        self.step_from(
            MONITOR,
            now,
            Input::Venue(VenueFact::SessionStatus {
                venue,
                connected: healthy,
            }),
        )
    }

    fn step(&mut self, now: i64, input: Input) -> Outputs {
        self.step_from(SourceTag::new(1), now, input)
    }

    fn step_from(&mut self, source: SourceTag, now: i64, input: Input) -> Outputs {
        let wish = self.script.0.borrow().next;
        self.log.push((now, source, input.clone(), wish));
        let (outputs, disposition) = self.apply(source, now, input);
        assert_eq!(disposition, Disposition::Applied, "{outputs:?}");
        outputs
    }

    fn apply(&mut self, source: SourceTag, now: i64, input: Input) -> (Outputs, Disposition) {
        self.turns += 1;
        let received = ReceivedInput {
            turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(self.turns * 100).unwrap()).unwrap(),
            now: ms(now),
            source,
            source_key: None,
            input,
        };
        let candidate = self.node.step(&received, &mut self.chain);
        let disposition = candidate.disposition();
        let outputs: Outputs = candidate
            .outputs()
            .iter()
            .map(|envelope| match envelope.output() {
                node::Output::Command(command) => OutputData::Command(CommandData::from(command)),
                node::Output::Fact(fact) => OutputData::Fact(*fact),
                node::Output::Notice(notice) => OutputData::Notice(*notice),
                node::Output::HoldRequest(request) => OutputData::HoldRequest(*request),
            })
            .collect();
        candidate.commit();
        // Every output has a journal form that reads back.
        for output in &outputs {
            let text = serde_json::to_string(output).unwrap();
            let read: OutputData<CommandData> = serde_json::from_str(&text).unwrap();
            assert_eq!(&read, output);
        }
        (outputs, disposition)
    }

    /// A new process that replays everything this one admitted.
    fn restart(&self) -> Self {
        let mut next = Self::new(self.setup);
        for (now, source, input, wish) in &self.log {
            next.script.0.borrow_mut().next = *wish;
            next.apply(*source, *now, input.clone());
        }
        next.quotes = self.quotes;
        next.reports = self.reports;
        next.log = self.log.clone();
        next
    }

    fn quote_at(&mut self, price: &str, now: i64) -> Outputs {
        self.quotes += 1;
        let quote = data::quote(self.quotes, now * 1_000_000, price, price);
        self.step(now, Input::Market(MarketData::Observation(quote)))
    }

    fn quote(&mut self, now: i64) -> Outputs {
        self.quote_at("10", now)
    }

    fn propose(&mut self, id: &'static str, quantity: i64, now: i64) -> Outputs {
        self.propose_by(id, quantity, 9_000_000_000, now)
    }

    fn propose_by(&mut self, id: &'static str, quantity: i64, deadline: i64, now: i64) -> Outputs {
        self.script.0.borrow_mut().next = Some(Wish {
            id,
            quantity,
            deadline,
        });
        self.quote(now)
    }

    fn operator(&mut self, command: OperatorCommand, now: i64) -> Outputs {
        let input = OperatorInput {
            command_id: CommandId::new("op-1").unwrap(),
            principal: OPERATOR,
            command,
        };
        self.step(now, Input::Operator(input))
    }

    fn release(&mut self, source: Engine, scope: Scope, now: i64) -> Outputs {
        self.operator(OperatorCommand::ReleaseHold { source, scope }, now)
    }

    fn answer(&mut self, request: ApprovalFact, approved: bool, now: i64) -> Outputs {
        let approval = Approval {
            request_id: request.request_id,
            approved,
            scope: request.scope,
            principal: APPROVER,
            expires_at: ms(now + 500),
        };
        self.step(now, Input::Approval(approval))
    }

    /// Acknowledge nothing: fill the whole of `order` at 10.
    fn fill(&mut self, order: &str, execution: &str, quantity: i64, now: i64) -> Outputs {
        let execution = filled(order, execution, quantity, now);
        self.step(now, Input::Venue(VenueFact::Execution(execution)))
    }

    /// A report of `account`'s cash and position, asked for, observed and ended at `now`.
    fn report(&mut self, scope: orders::Scope, position: i64, cash: i64, now: i64) -> Outputs {
        self.report_of(scope, position, cash, &[], now, true, now)
    }

    #[allow(clippy::too_many_arguments, reason = "one report, spelled out")]
    fn report_of(
        &mut self,
        scope: orders::Scope,
        position: i64,
        cash: i64,
        executions: &[Execution],
        cutoff: i64,
        complete: bool,
        now: i64,
    ) -> Outputs {
        self.reports += 1;
        let request_id = CommandId::new(format!("report-{}", self.reports)).unwrap();
        let asked = OperatorInput {
            command_id: request_id,
            principal: OPERATOR,
            command: OperatorCommand::Reconcile { scope },
        };
        let mut outputs = self.step(now, Input::Operator(asked));
        let held = (position != 0).then(|| {
            ReconciliationRow::Position(ReportedPosition {
                instrument: instrument("ACME"),
                quantity: Decimal::from(position),
                currency: usd(),
            })
        });
        let rows: Vec<ReconciliationRow> = held
            .into_iter()
            .chain([ReconciliationRow::Cash(Balance::new(Decimal::from(cash), usd()))])
            .chain(executions.iter().cloned().map(ReconciliationRow::Execution))
            .collect();
        let count = rows.len() as u64;
        for row in rows {
            let fact = VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            };
            outputs.extend(self.step(now, Input::Venue(fact)));
        }
        let end = VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows: count,
            cutoff: ms(cutoff),
            complete,
        };
        outputs.extend(self.step(now, Input::Venue(end)));
        outputs
    }

    /// Fire the next timer due by `now`, on time.
    fn fire(&mut self, now: i64) -> Outputs {
        let Selection::Timer(fired) = self.node.select(ms(now), false) else {
            panic!("a timer is due")
        };
        let due = (fired.scheduled_at.unix_nanos() + 999_999) / 1_000_000;
        self.step(due, Input::Timer(fired))
    }

    fn trading(&self) -> TradingState {
        self.node
            .read(|state| state.get().views().controls.get().state_at(RiskScope::Node))
    }

    fn account_trading(&self) -> TradingState {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().state_at(RiskScope::Account(account()))
        })
    }

    fn holds(&self) -> Vec<HoldReason> {
        self.node.read(|state| {
            let controls = state.get().views().controls;
            controls.get().holds().map(|hold| hold.key.reason()).collect()
        })
    }

    fn status(&self, id: &str) -> Option<Status> {
        let id = ClientOrderId::new(id).unwrap();
        self.node.read(|state| {
            let execution = state.get().views().execution;
            execution.get().order(&id).map(|tracked| tracked.order().status())
        })
    }

    fn reserved(&self) -> Vec<String> {
        self.node.read(|state| {
            let risk = state.get().views().risk;
            risk.get()
                .reservations()
                .map(|held| held.order().to_string())
                .collect()
        })
    }
}

fn filled(order: &str, execution: &str, quantity: i64, at: i64) -> Execution {
    Execution {
        scope: account(),
        instrument: instrument("ACME"),
        client_order_id: ClientOrderId::new(order).unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(execution).unwrap(),
            quantity: Quantity::from_decimal(Decimal::from(quantity)).unwrap(),
            price: Price::from_decimal(Decimal::from(10)).unwrap(),
            executed_at: ms(at),
        },
        currency: usd(),
    }
}

fn commands(outputs: &Outputs) -> Vec<&CommandData> {
    outputs
        .iter()
        .filter_map(|output| match output {
            OutputData::Command(command) => Some(command),
            OutputData::Fact(_) | OutputData::Notice(_) | OutputData::HoldRequest(_) => None,
        })
        .collect()
}

fn facts(outputs: &Outputs) -> impl Iterator<Item = &Fact> {
    outputs.iter().filter_map(|output| match output {
        OutputData::Fact(fact) => Some(fact),
        OutputData::Command(_) | OutputData::Notice(_) | OutputData::HoldRequest(_) => None,
    })
}

fn decisions(outputs: &Outputs) -> Vec<DecisionCode> {
    facts(outputs)
        .filter_map(|fact| match fact {
            Fact::Evidence(evidence) => Some(evidence.decision),
            Fact::Data(_)
            | Fact::Rejected(_)
            | Fact::Breach { .. }
            | Fact::Order(_)
            | Fact::Portfolio(_)
            | Fact::Fee(_)
            | Fact::Movement(_)
            | Fact::AccountingRefused(_)
            | Fact::BookReport(_)
            | Fact::BookDifference(_)
            | Fact::TimerScheduled(_)
            | Fact::TimerCancelled(_)
            | Fact::Hold(_)
            | Fact::Command { .. }
            | Fact::Reconciliation { .. }
            | Fact::Finding(_)
            | Fact::Approval(_)
            | Fact::ApprovalRecheckFailed { .. }
            | Fact::Unplaced { .. }
            | Fact::VenueQuery(_)
            | Fact::ReportPending { .. }
            | Fact::Sweep { .. } => None,
        })
        .collect()
}

fn request(outputs: &Outputs) -> ApprovalFact {
    outputs
        .iter()
        .find_map(|output| match output {
            OutputData::Fact(Fact::Approval(approval)) => Some(*approval),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::HoldRequest(_) => None,
        })
        .expect("an approval fact")
}

#[test]
fn an_order_runs_the_chain_and_its_facts_reach_the_strategy_later() {
    let mut run = Run::active();
    let outputs = run.propose("a", 5, 200);
    assert_eq!(commands(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(run.status("a"), Some(Status::PendingNew));
    assert_eq!(run.reserved(), ["a"]);
    // The fact is queued; the strategy is not called again in the turn.
    assert!(run.script.0.borrow().told.is_empty());
    run.fire(201);
    assert_eq!(run.script.0.borrow().told[0].status, Status::PendingNew);

    run.fill("a", "exec-1", 5, 202);
    assert_eq!(run.status("a"), Some(Status::Filled));
    assert!(run.reserved().is_empty());
    run.quote(203);
    assert_eq!(run.script.0.borrow().attributed, Some(Decimal::from(5)));
}

#[test]
fn a_place_execution_will_not_record_releases_that_reservation_alone() {
    let mut run = Run::active();
    run.propose("first", 1, 200);
    run.propose("a", 5, 201);
    run.fill("a", "exec-1", 5, 202);
    // Execution still holds the id of the filled order.
    let outputs = run.propose("a", 5, 203);
    assert!(commands(&outputs).is_empty());
    assert!(facts(&outputs).any(|fact| matches!(fact, Fact::Unplaced { .. })));
    assert_eq!(run.reserved(), ["first"]);

    // A deadline within this millisecond has passed for a command: recorded, never sent.
    let outputs = run.propose_by("late", 5, 204 * 1_000_000 + 500_000, 204);
    assert!(commands(&outputs).is_empty(), "{outputs:?}");
    assert_eq!(run.status("late"), Some(Status::NeverSent));
    assert_eq!(run.reserved(), ["first"]);
}

#[test]
fn a_hold_raised_after_clearance_stops_the_staged_command_and_frees_it() {
    let mut run = Run::active();
    run.propose("keep", 1, 200);
    // A turn with no market data: the order is proposed on the fact of the first one.
    {
        let mut script = run.script.0.borrow_mut();
        script.next = Some(Wish {
            id: "a",
            quantity: 5,
            deadline: 9_000_000_000,
        });
        script.halt = true;
    }
    let outputs = run.fire(201);
    // Cleared and staged before the hold applied; the final barrier refuses it.
    assert!(commands(&outputs).is_empty(), "{outputs:?}");
    assert!(decisions(&outputs).contains(&DecisionCode::Held), "{outputs:?}");
    assert_eq!(run.status("a"), Some(Status::NeverSent));
    assert_eq!(run.reserved(), ["keep"]);
}

#[test]
fn every_end_of_an_approval_leaves_no_order_waiting() {
    let setup = Setup {
        each_order: true,
        ..Setup::default()
    };
    let mut run = Run::activated(setup);
    // An approved order, which none of the ends below may touch.
    let kept = request(&run.propose("keep", 1, 200));
    run.answer(kept, true, 200);
    let waiting = |run: &mut Run, id, now| {
        let outputs = run.propose(id, 5, now);
        assert!(commands(&outputs).is_empty());
        assert_eq!(run.status(id), Some(Status::WaitingForApproval));
        request(&outputs)
    };
    let closed = |run: &Run, id| {
        assert_eq!(run.status(id), Some(Status::NeverSent), "{id}");
        assert_eq!(run.reserved(), ["keep"], "{id}");
    };

    let asked = waiting(&mut run, "a", 201);
    let outputs = run.answer(asked, true, 202);
    assert_eq!(commands(&outputs).len(), 1, "{outputs:?}");
    assert_eq!(run.status("a"), Some(Status::PendingNew));
    run.fill("a", "exec-1", 5, 203);

    let asked = waiting(&mut run, "denied", 204);
    run.answer(asked, false, 205);
    closed(&run, "denied");

    waiting(&mut run, "expired", 206);
    // The strategy's notification timer is due first.
    run.fire(1_300);
    while run.status("expired") == Some(Status::WaitingForApproval) {
        run.fire(1_300);
    }
    closed(&run, "expired");

    waiting(&mut run, "cancelled", 1_301);
    let outputs = run.operator(
        OperatorCommand::Cancel {
            client_order_id: ClientOrderId::new("cancelled").unwrap(),
        },
        1_302,
    );
    assert_eq!(request(&outputs).status, ApprovalStatus::Withdrawn);
    closed(&run, "cancelled");

    // The market has left the collar by the time it is approved: risk's recheck fails.
    let asked = waiting(&mut run, "moved", 1_303);
    run.quote_at("200", 1_304);
    let outputs = run.answer(asked, true, 1_305);
    assert!(commands(&outputs).is_empty());
    assert!(facts(&outputs).any(|fact| matches!(fact, Fact::ApprovalRecheckFailed { .. })));
    closed(&run, "moved");
}

#[test]
fn a_kill_sweeps_by_itself_through_a_failed_turn_and_a_restart() {
    let mut run = Run::active();
    for (id, now) in [("a", 200), ("b", 201), ("c", 202)] {
        run.propose(id, 1, now);
    }
    assert_eq!(run.node.continuation(&run.chain), None);
    let outputs = run.operator(OperatorCommand::Kill { scope: Scope::Node }, 300);
    assert!(commands(&outputs).is_empty());
    assert!(facts(&outputs).any(|fact| matches!(fact, Fact::Sweep { due: 3 })));

    let sweep = |run: &mut Run, now| {
        assert_eq!(
            run.node.continuation(&run.chain),
            Some(LifecycleInput::SweepContinue)
        );
        run.step(now, Input::Lifecycle(LifecycleInput::SweepContinue))
    };
    assert_eq!(commands(&sweep(&mut run, 301)).len(), 1);

    run.chain.fail_sweep = true;
    let go = Input::Lifecycle(LifecycleInput::SweepContinue);
    let (_, disposition) = run.apply(SourceTag::new(1), 302, go);
    assert_eq!(disposition, Disposition::NotApplied);
    assert_eq!(commands(&sweep(&mut run, 303)).len(), 1);

    // The process stops in the middle of the sweep.
    let mut run = run.restart();
    run.step(400, Input::Lifecycle(LifecycleInput::Start));
    assert_eq!(commands(&sweep(&mut run, 401)).len(), 1);
    assert_eq!(run.node.continuation(&run.chain), None);
}

#[test]
fn activation_needs_a_watched_and_healthy_audit_log() {
    let setup = Setup {
        audit: true,
        ..Setup::default()
    };
    let mut run = Run::new(setup);
    run.start(100);
    let outputs = run.activate(110);
    assert!(
        decisions(&outputs).contains(&DecisionCode::ReleaseStartupNotApproved),
        "{outputs:?}"
    );
    assert_eq!(run.holds(), [HoldReason::Startup, HoldReason::AuditLog]);

    // A healthy reading lifts that hold and no other.
    run.audit(true, 120);
    assert_eq!(run.holds(), [HoldReason::Startup]);
    run.release(Engine::Kernel, Scope::Node, 121);
    assert_eq!(run.trading(), TradingState::Active);

    run.audit(false, 130);
    assert_eq!(run.trading(), TradingState::Halted);
    assert!(commands(&run.propose("a", 1, 131)).is_empty());
    run.audit(true, 132);
    assert_eq!(run.trading(), TradingState::Active);
}

/// A bought position of 10 at 10.
fn holding() -> Run {
    let mut run = Run::active();
    run.propose("a", 10, 200);
    run.fill("a", "exec-1", 10, 201);
    run
}

fn breach(outputs: &Outputs) -> Option<BreachCause> {
    outputs.iter().find_map(|output| match output {
        OutputData::Fact(Fact::Breach { cause, .. }) => Some(*cause),
        OutputData::Command(_) | OutputData::Fact(_) | OutputData::Notice(_) | OutputData::HoldRequest(_) => {
            None
        }
    })
}

fn fee(id: &str, execution: &str, amount: i64, effective: i64) -> Input {
    let fee = ExecutionFee::new(
        account(),
        ids::FeeId::new(id).unwrap(),
        ExecutionId::new(execution).unwrap(),
        Balance::new(Decimal::from(amount), usd()),
        ms(effective),
        ids::EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap();
    Input::Accounting(AccountingInput::Fee(fee))
}

#[test]
fn a_mark_and_a_fee_break_a_limit_and_leave_the_account_reducing_only() {
    let mut run = holding();
    assert_eq!(run.account_trading(), TradingState::Active);
    // 10 at 600 is over the exposure cap of 5000.
    let outputs = run.quote_at("600", 300);
    assert_eq!(breach(&outputs), Some(BreachCause::Mark), "{outputs:?}");
    assert_eq!(run.trading(), TradingState::ReduceOnly);

    let mut run = holding();
    let outputs = run.step(300, fee("fee-1", "exec-9", 2_000, 299));
    assert_eq!(breach(&outputs), Some(BreachCause::Fee), "{outputs:?}");
    assert_eq!(run.account_trading(), TradingState::ReduceOnly);
}

#[test]
fn an_overdue_fee_is_released_only_on_the_books_own_evidence() {
    let mut run = holding();
    run.propose("b", 1, 250);
    run.step(300, fee("fee-1", "exec-2", 1, 299));
    run.fire(300 + GRACE_MS);
    while run.account_trading() != TradingState::Halted {
        run.fire(300 + GRACE_MS);
    }
    // Whether the fee's hold stands after the operator asked, and what controls decided.
    let release = |run: &mut Run, now| {
        let outputs = run.release(Engine::Controls, Scope::Account(account()), now);
        let stands = run.holds().contains(&HoldReason::FeeOverdue);
        (stands, decisions(&outputs))
    };
    let refused = |run: &mut Run, why: DecisionCode, now| {
        let (stands, decided) = release(run, now);
        assert!(stands && decided.contains(&why), "at {now}: {decided:?}");
    };
    use DecisionCode::{ReleaseAccountNotReconciled as Unreconciled, ReleaseFeesUnresolved as Unresolved};
    // The fee is still overdue.
    refused(&mut run, Unresolved, 410);
    // The second order's fill is the execution the fee names; the halt still stands.
    let outputs = run.fill("b", "exec-2", 1, 411);
    assert!(
        facts(&outputs).any(|fact| matches!(fact, Fact::Fee(_))),
        "{outputs:?}"
    );
    refused(&mut run, Unreconciled, 412);
    let executions = [filled("a", "exec-1", 10, 201), filled("b", "exec-2", 1, 411)];
    let cash = 1_000 - 100 - 10 - 1;
    // Incomplete, unaligned, another account's and different reports release nothing.
    run.report_of(account(), 11, cash, &executions, 420, false, 420);
    refused(&mut run, Unreconciled, 421);
    run.report_of(account(), 11, cash, &executions, 250, true, 430);
    refused(&mut run, Unreconciled, 431);
    run.report(other_account(), 0, 1_000, 440);
    refused(&mut run, Unreconciled, 441);
    run.report_of(account(), 11, cash + 5, &executions, 450, true, 450);
    refused(&mut run, Unreconciled, 451);
    // A good one, made out of date by a later input.
    run.report_of(account(), 11, cash, &executions, 460, true, 460);
    run.step(461, fee("fee-2", "exec-1", 1, 459));
    refused(&mut run, Unreconciled, 462);
    run.report_of(account(), 11, cash - 1, &executions, 470, true, 470);
    let (stands, decided) = release(&mut run, 471);
    assert!(
        !stands && decided.contains(&DecisionCode::HoldReleased),
        "{decided:?}"
    );
}

#[test]
fn an_emitter_of_another_bundle_places_no_hold() {
    let (_, other) = controls_config(Setup::default()).issue_emitters();
    let (node, chain, script) = build(Setup::default(), Some(other));
    let mut run = Run {
        node,
        chain,
        script,
        ..Run::new(Setup::default())
    };
    run.start(100);
    // The audit log is off and nothing asks for a hold until an engine does: a refused record.
    let quote = data::quote(1, 90 * 1_000_000, "10", "10");
    let (_, disposition) = run.apply(
        SourceTag::new(1),
        120,
        Input::Market(MarketData::Observation(quote)),
    );
    assert_eq!(disposition, Disposition::NotApplied);
}

#[test]
fn a_whole_order_turn_allocates_nothing() {
    let mut run = Run::active();
    run.propose("a", 1, 200);
    run.script.0.borrow_mut().next = Some(Wish {
        id: "b",
        quantity: 1,
        deadline: 9_000_000_000,
    });
    let quote = data::quote(run.quotes + 1, 201 * 1_000_000, "10", "10");
    let received = ReceivedInput {
        turn: TurnId::new(RecordSeq::BEFORE_FIRST.checked_add(100_000).unwrap()).unwrap(),
        now: ms(201),
        source: SourceTag::new(1),
        source_key: None,
        input: Input::Market(MarketData::Observation(quote)),
    };
    let allocated = allocation_counter::measure(|| {
        let candidate = run.node.step(&received, &mut run.chain);
        assert_eq!(candidate.disposition(), Disposition::Applied);
        candidate.commit();
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(run.status("b"), Some(Status::PendingNew));
}
