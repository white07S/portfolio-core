//! The ordinary turn and both controls barriers, run through test engines.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

mod engines;
#[path = "engines/wiring.rs"]
mod wiring;

use cache::{Read, Write};
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId};
use engines::{controls, execution, risk, strategy};
use journal::{Disposition, RecordSeq, TurnId};
use market_data::SourceTag;
use node::{
    BreachCause, Code, CommandResult, ControlsEmitter, ControlsViews, DataEmitter, DataFact, DataViews,
    Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact, HoldRequest, Input, LifecycleInput, Node,
    NodeConfig, Output, PortfolioEmitter, PortfolioViews, Reason, ReceivedInput, Restriction, RiskEmitter,
    RiskViews, Scope, StateConfig, StrategyEmitter, StrategyViews, SubscriptionError, Subscriptions, Tag,
    TurnError, ValidatorsEmitter, Verdict, Views,
};
use wiring::Test;

fn refused(_: engines::Refused) -> TurnError {
    TurnError {
        code: Code::CapacityReached,
        scope: Scope::Node,
        correlation: node::Correlation::default(),
    }
}

/// What the scripted engines do in a turn.
#[derive(Default, Clone, Copy)]
struct Script {
    refuse_data: bool,
    data_requests_hold: bool,
    portfolio_requests_hold: bool,
    intents: u32,
    cancel: bool,
    /// Request a hold while judging the command of this quantity.
    hold_while_judging: Option<u32>,
    /// Refuse the command of this quantity. Risk then reacts so that nothing else may leave.
    refuse: Option<u32>,
    /// Emit notices until refused, and ignore the refusal.
    flood: bool,
}

struct Scripted {
    script: Script,
    /// The calls in order, in storage reserved up front.
    trace: Vec<&'static str>,
    held: bool,
}

impl Scripted {
    fn new(script: Script) -> Self {
        Self {
            script,
            trace: Vec::with_capacity(128),
            held: false,
        }
    }

    fn hold<E>(request: E) -> Result<(), TurnError>
    where
        E: FnOnce(Scope, Reason, Restriction) -> Result<(), node::QueueFull>,
    {
        request(Scope::Node, Reason::Fault(Code::StaleData), Restriction::Halt).unwrap();
        Ok(())
    }
}

impl Engines<Test> for Scripted {
    fn validators(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        _: Views<'_, Test>,
        _: ValidatorsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("validators");
        Ok(())
    }

    fn data(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        mut state: Write<'_, engines::Counter>,
        _: DataViews<'_, Test>,
        mut out: DataEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("data");
        state.get_mut().0 += 1;
        let invalid = TurnError {
            code: Code::InvalidInput,
            scope: Scope::Node,
            correlation: node::Correlation::default(),
        };
        let accepted = DataFact::Accepted(node::MarketData::InstrumentRevision {
            instrument: ids::InstrumentId::new("instrument-1").unwrap(),
            revision: 1,
        });
        let fact = if self.script.refuse_data {
            DataFact::Rejected(invalid)
        } else {
            accepted
        };
        out.data(fact).unwrap();
        if self.script.data_requests_hold {
            Self::hold(|a, b, c| out.request_hold(a, b, c))?;
        }
        if self.script.flood {
            while out
                .notice(
                    node::Severity::Info,
                    Code::StaleData,
                    Scope::Node,
                    node::Correlation::default(),
                )
                .is_ok()
            {}
        }
        Ok(())
    }

    fn strategy(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        state: Write<'_, engines::Counter>,
        _: StrategyViews<'_, Test>,
        mut out: StrategyEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("strategy");
        let mut state = state;
        for _ in 0..self.script.intents {
            let state = Write::new(state.get_mut());
            strategy::decide(state, &mut out).map_err(refused)?;
        }
        Ok(())
    }

    fn risk(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        _: Write<'_, engines::Counter>,
        _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("risk");
        self.held = true;
        Ok(())
    }

    fn execution(
        &mut self,
        _: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, engines::Counter>,
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("execution");
        if self.script.cancel && matches!(event, Event::Input(_)) {
            execution::cancel(&mut out).unwrap();
        }
        Ok(())
    }

    fn portfolio(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        _: Write<'_, engines::Counter>,
        _: PortfolioViews<'_, Test>,
        mut out: PortfolioEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("portfolio");
        if self.script.portfolio_requests_hold {
            Self::hold(|a, b, c| out.request_hold(a, b, c))?;
        }
        Ok(())
    }

    fn breaches(
        &mut self,
        _: &ReceivedInput,
        _: BreachCause,
        _: Read<'_, engines::Counter>,
        _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("breaches");
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        intent: strategy::Intent,
        state: Write<'_, engines::Counter>,
        _: RiskViews<'_, Test>,
        mut out: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("check");
        risk::check(intent, state, &mut out).map_err(refused)?;
        Ok(())
    }

    fn clear(
        &mut self,
        _: &ReceivedInput,
        order: risk::Passed,
        _: Write<'_, wiring::Holds>,
        _: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("clear");
        controls::clear(order, &mut out).map_err(refused)?;
        Ok(())
    }

    fn place(
        &mut self,
        _: &ReceivedInput,
        order: controls::Cleared,
        state: Write<'_, engines::Counter>,
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("place");
        execution::place(order, state, &mut out).map_err(refused)?;
        Ok(())
    }

    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        _: HoldRequest,
        _: Write<'_, wiring::Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("apply_hold");
        self.held = true;
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, wiring::Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        self.trace.push("preventative");
        Ok(())
    }

    fn permit(
        &mut self,
        _: &ReceivedInput,
        command: &execution::Command,
        _: Read<'_, wiring::Holds>,
        _: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        self.trace.push("permit");
        let held = self.held;
        if self.script.hold_while_judging == Some(command.quantity()) && !held {
            Self::hold(|a, b, c| out.request_hold(a, b, c))?;
        }
        Ok(if held || self.script.refuse == Some(command.quantity()) {
            Verdict::Refuse {
                code: Code::StaleData,
            }
        } else {
            Verdict::Permit
        })
    }
}

fn node(messages: usize, outputs: usize) -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    // Registered against the delivery order on purpose.
    for engine in [Engine::Execution, Engine::Data, Engine::Validators] {
        subscriptions.subscribe(Tag::LifecycleInput, engine).unwrap();
    }
    for engine in [Engine::Portfolio, Engine::Strategy] {
        subscriptions.subscribe(Tag::DataFact, engine).unwrap();
    }
    subscriptions.subscribe(Tag::CommandFact, Engine::Risk).unwrap();
    Node::try_new(NodeConfig {
        messages,
        outputs,
        timer_burst_limit: None,
        timer_late_after: std::time::Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 1,
            calendars: [].into(),
            data: (),
            strategy: (),
            risk: (),
            controls: (),
            execution: (),
            portfolio: (),
        },
    })
    .unwrap()
}

fn received() -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: Timestamp::from_unix_nanos(1),
        source: SourceTag::new(1),
        source_key: None,
        // A lifecycle input that asks for nothing by itself.
        input: Input::Lifecycle(LifecycleInput::DeliveryCheck {
            record: RecordSeq::FIRST,
            command_id: CommandId::new("command-1").unwrap(),
            client_order_id: ClientOrderId::new("order-1").unwrap(),
            code: Code::StaleClearance,
        }),
    }
}

/// A short label for each output.
fn labels(outputs: &[node::OutputEnvelope<execution::Command>]) -> Vec<(&'static str, u32)> {
    outputs
        .iter()
        .zip(0..)
        .map(|(envelope, index)| {
            assert_eq!(envelope.index(), index);
            match envelope.output() {
                Output::Command(command) => ("command", command.quantity()),
                Output::Fact(Fact::Command {
                    result: CommandResult::Refused(_),
                    ..
                }) => ("refused", 0),
                Output::Fact(_) => ("fact", 0),
                Output::Notice(_) => ("notice", 0),
                Output::StrategyRecord(_) => ("strategy_record", 0),
                Output::HoldRequest(_) => ("hold", 0),
            }
        })
        .collect()
}

fn run(script: Script) -> (Vec<&'static str>, Vec<(&'static str, u32)>) {
    let mut node = node(32, 16);
    let mut engines = Scripted::new(script);
    let outputs = labels(node.step(&received(), &mut engines).outputs());
    (engines.trace, outputs)
}

#[test]
fn the_chain_runs_breadth_first_in_a_fixed_order() {
    let script = Script {
        intents: 2,
        ..Script::default()
    };
    let (trace, outputs) = run(script);
    assert_eq!(
        trace,
        [
            "validators",
            "data",
            "execution",
            "preventative",
            "strategy",
            "portfolio",
            "breaches",
            "check",
            "check",
            "clear",
            "clear",
            "place",
            "place",
            "permit",
            "permit",
        ]
    );
    assert_eq!(outputs, [("fact", 0), ("command", 1), ("command", 2)]);
    assert_eq!(run(script), (trace, outputs));
}

#[test]
fn a_hold_requested_before_the_strategy_is_applied_before_it_runs() {
    let (trace, _) = run(Script {
        data_requests_hold: true,
        ..Script::default()
    });
    assert_eq!(
        trace[3..6],
        ["apply_hold", "preventative", "strategy"],
        "{trace:?}"
    );
}

#[test]
fn a_later_finding_refuses_an_earlier_staged_command() {
    let (_, outputs) = run(Script {
        intents: 1,
        portfolio_requests_hold: true,
        ..Script::default()
    });
    assert_eq!(outputs, [("fact", 0), ("hold", 0), ("refused", 0)]);
}

#[test]
fn a_finding_during_the_final_check_judges_every_command_again() {
    let (trace, outputs) = run(Script {
        intents: 2,
        hold_while_judging: Some(2),
        ..Script::default()
    });
    assert_eq!(
        outputs,
        [("fact", 0), ("hold", 0), ("refused", 0), ("refused", 0)]
    );
    assert_eq!(trace.iter().filter(|call| **call == "permit").count(), 4);
}

#[test]
fn a_reaction_to_a_refusal_judges_the_earlier_commands_again() {
    let (_, outputs) = run(Script {
        intents: 2,
        refuse: Some(2),
        ..Script::default()
    });
    assert_eq!(outputs, [("fact", 0), ("refused", 0), ("refused", 0)]);
}

#[test]
fn a_cancel_leaves_while_a_hold_refuses_the_rest() {
    let (trace, outputs) = run(Script {
        intents: 1,
        cancel: true,
        data_requests_hold: true,
        ..Script::default()
    });
    assert_eq!(
        outputs,
        [("fact", 0), ("hold", 0), ("refused", 0), ("command", 0)]
    );
    assert_eq!(trace.iter().filter(|call| **call == "permit").count(), 1);
}

#[test]
fn a_strategy_never_sees_refused_data() {
    let (trace, _) = run(Script {
        refuse_data: true,
        ..Script::default()
    });
    assert!(!trace.contains(&"strategy"));
    assert!(!trace.contains(&"preventative"));
}

#[test]
fn a_strategy_subscribes_only_to_accepted_data_accounting_and_timers() {
    let mut subscriptions = Subscriptions::new();
    for tag in [
        Tag::DataFact,
        Tag::PortfolioFact,
        Tag::FeeFact,
        Tag::MovementFact,
        Tag::ConversionFact,
        Tag::TimerInput,
    ] {
        subscriptions.subscribe(tag, Engine::Strategy).unwrap();
    }
    for tag in [
        Tag::MarketInput,
        Tag::VenueInput,
        Tag::OperatorInput,
        Tag::ApprovalInput,
        Tag::LifecycleInput,
        Tag::RejectedFact,
        Tag::OrderFact,
        Tag::TimerScheduledFact,
        Tag::TimerCancelledFact,
        Tag::HoldFact,
        Tag::CommandFact,
        Tag::ReconciliationFact,
    ] {
        assert_eq!(
            subscriptions.subscribe(tag, Engine::Strategy),
            Err(SubscriptionError::NotForStrategy { tag })
        );
    }
}

fn data_count(node: &Node<Test>) -> u32 {
    node.read(|state| state.get().views().data.get().0)
}

#[test]
fn only_a_committed_candidate_changes_the_state() {
    let mut node = node(32, 16);
    let mut engines = Scripted::new(Script::default());
    let _ = node.step(&received(), &mut engines);
    assert_eq!(data_count(&node), 0);
    node.step(&received(), &mut engines).commit();
    assert_eq!(data_count(&node), 1);
}

#[test]
fn exhausted_capacity_abandons_the_turn() {
    let flood = Script {
        flood: true,
        ..Script::default()
    };
    let orders = Script {
        intents: 2,
        ..Script::default()
    };
    // Too few messages, an ignored refusal, and too few outputs for the released commands.
    for (messages, outputs, script) in [(4, 16, orders), (8, 16, flood), (32, 2, orders)] {
        let mut node = node(messages, outputs);
        let mut engines = Scripted::new(script);
        let candidate = node.step(&received(), &mut engines);
        assert_eq!(candidate.disposition(), Disposition::NotApplied);
        assert_eq!(candidate.fault().unwrap().code, Code::CapacityReached);
        let labels = labels(candidate.outputs());
        assert_eq!(labels, [("notice", 0), ("hold", 0), ("fact", 0)]);
        candidate.commit();
        assert_eq!(data_count(&node), 0);
    }
}

#[test]
fn a_turn_allocates_nothing_after_construction() {
    let mut node = node(32, 16);
    let mut engines = Scripted::new(Script {
        intents: 2,
        cancel: true,
        hold_while_judging: Some(2),
        ..Script::default()
    });
    let received = received();
    let allocated = allocation_counter::measure(|| {
        for _ in 0..100 {
            engines.trace.clear();
            engines.held = false;
            node.step(&received, &mut engines).commit();
        }
    });
    assert_eq!(allocated.count_total, 0);
}
