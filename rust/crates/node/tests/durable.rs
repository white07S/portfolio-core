//! Durable records and snapshots of a node: round trips, refusals and allocations.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test by panicking"
)]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

mod engines;
#[path = "engines/wiring.rs"]
mod wiring;

use std::time::Duration;

use cache::{Read, Write};
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use controls_engine::{BarField, Comparison};
use data_engine::{BarInterval, Defects};
use engines::{Counter, controls, execution, risk, strategy};
use execution_engine::Query;
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, VenueId, VenueOrderId};
use journal::{Codec, Limits, MAX_MESSAGE_BYTES, ManifestId, Record, RecordSeq, SourceKey, StreamId, TurnId};
use market_data::{Aggressor, Bar, Header, Quote, SourceTag, Trade};
use money::{Currency, Price, Quantity, Size};
use node::{
    Approval, Code, CommandResult, ControlsEmitter, ControlsViews, Correlation, DataFact, Durable, Engine,
    Engines, Event, ExecutionEmitter, ExecutionViews, Fact, Finding, HoldChange, HoldRequest, Input,
    InputData, LifecycleInput, MarketData, Node, NodeConfig, NodeData, Notice, OperatorCommand,
    OperatorInput, OrderChange, OutputData, Persist, PortfolioChange, PrincipalTag, Reason, ReceivedInput,
    ReconciliationResult, ReconciliationRow, RecordError, Recorder, RestoreError, Restriction, RiskEmitter,
    RiskViews, Scope, Severity, StateConfig, StateRefused, StrategyEmitter, StrategyTag, StrategyViews,
    Subscriptions, Tag, TimerData, TradingState, TurnError, VenueFact, Verdict, decode_snapshot, decode_turn,
    received_input,
};
use orders::{CommandOutcome, Execution, Fill, OrderEvent, RejectCode, Status};
use portfolio::{Balance, ReportedPosition};
use rust_decimal::Decimal;
use timers::{Calendar, Generation, Interval, TimerFired, TimerId};
use wiring::{Holds, Test};

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
/// The largest counter a partition accepts back.
const LIMIT: u32 = 1_000;

impl Persist for Counter {
    type Data = u32;
    fn empty_data(&self) -> u32 {
        0
    }
    fn save(&self, data: &mut u32) {
        *data = self.0;
    }
    fn restore(&mut self, data: &u32) -> Result<(), StateRefused> {
        if *data > LIMIT {
            return Err(StateRefused);
        }
        self.0 = *data;
        Ok(())
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct HeldCode(#[serde(with = "node::wire::code")] Code);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldsData {
    count: u32,
    fault: Option<HeldCode>,
}

impl Persist for Holds {
    type Data = HoldsData;
    fn empty_data(&self) -> HoldsData {
        HoldsData {
            count: 0,
            fault: None,
        }
    }
    fn save(&self, data: &mut HoldsData) {
        data.count = self.0;
        data.fault = self.1.map(HeldCode);
    }
    fn restore(&mut self, data: &HoldsData) -> Result<(), StateRefused> {
        self.0 = data.count;
        self.1 = data.fault.as_ref().map(|held| held.0);
        Ok(())
    }
}

impl Durable for Test {
    type CommandData = u32;
    fn command_data(command: &execution::Command) -> u32 {
        command.quantity()
    }
}

/// The strategy orders and arms a timer on every lifecycle input.
struct Trading;

impl Engines<Test> for Trading {
    fn controls(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if matches!(event, Event::Input(Input::Lifecycle(_))) {
            let later = Timestamp::from_unix_nanos(received.now.unix_nanos() + 10);
            out.schedule_timer(3, later).unwrap();
        }
        Ok(())
    }

    fn strategy(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        state: Write<'_, Counter>,
        _: StrategyViews<'_, Test>,
        mut out: StrategyEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        strategy::decide(state, &mut out).unwrap();
        Ok(())
    }

    fn data(
        &mut self,
        _: &ReceivedInput,
        event: Event<'_>,
        _: Write<'_, Counter>,
        _: node::DataViews<'_, Test>,
        mut out: node::DataEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if let Event::Input(Input::Market(data)) = event {
            out.data(DataFact::Accepted(*data)).unwrap();
        }
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        intent: strategy::Intent,
        state: Write<'_, Counter>,
        _: RiskViews<'_, Test>,
        mut out: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        risk::check(intent, state, &mut out).unwrap();
        Ok(())
    }

    fn clear(
        &mut self,
        _: &ReceivedInput,
        order: risk::Passed,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        controls::clear(order, &mut out).unwrap();
        Ok(())
    }

    fn place(
        &mut self,
        _: &ReceivedInput,
        order: controls::Cleared,
        state: Write<'_, Counter>,
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        execution::place(order, state, &mut out).unwrap();
        Ok(())
    }

    fn apply_hold(
        &mut self,
        _: &ReceivedInput,
        _: HoldRequest,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn preventative(
        &mut self,
        _: &ReceivedInput,
        _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn permit(
        &mut self,
        _: &ReceivedInput,
        _: &execution::Command,
        _: Read<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn node() -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    for (tag, engine) in [
        (Tag::MarketInput, Engine::Data),
        (Tag::DataFact, Engine::Strategy),
        (Tag::LifecycleInput, Engine::Controls),
    ] {
        subscriptions.subscribe(tag, engine).unwrap();
    }
    let coverage = Interval {
        start: at(0),
        end: at(1_000_000),
    };
    Node::try_new(NodeConfig {
        messages: 16,
        outputs: 8,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 4,
            calendars: [Calendar::new(1, coverage, Vec::new(), Vec::new()).unwrap()].into(),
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

fn codec() -> Codec {
    Codec::new(Limits::new(8, 1024, 64 * 1024).unwrap())
}

fn received(turn: u64, input: Input) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::new(turn).unwrap()).unwrap(),
        now: at(100),
        source: SourceTag::new(4),
        source_key: Some(SourceKey::new("delivery-1").unwrap()),
        input,
    }
}

fn price() -> Price {
    Price::from_decimal(Decimal::new(2501, 2)).unwrap()
}

fn quantity() -> Quantity {
    Quantity::from_decimal(Decimal::TEN).unwrap()
}

fn header() -> Header {
    Header::new(
        InstrumentId::new("EXAMPLE").unwrap(),
        SourceTag::new(1),
        at(-5),
        at(6),
    )
}

fn account() -> orders::Scope {
    orders::Scope::new("example-venue", "ACC-0001").unwrap()
}

fn command_id() -> CommandId {
    CommandId::new("command-1").unwrap()
}

fn order_id() -> ClientOrderId {
    ClientOrderId::new("order-1").unwrap()
}

fn fill() -> Execution {
    Execution {
        scope: account(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        client_order_id: order_id(),
        side: OrderSide::Sell,
        fill: Fill {
            execution_id: ExecutionId::new("e".repeat(64)).unwrap(),
            quantity: quantity(),
            price: price(),
            executed_at: at(7),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

fn bar() -> MarketData {
    MarketData::Bar(Bar::new(
        header(),
        at(1),
        price(),
        price(),
        price(),
        price(),
        Size::ZERO,
    ))
}

fn inputs() -> Vec<Input> {
    let usd = Currency::new("USD", 2).unwrap();
    let venue = VenueId::new("example-venue").unwrap();
    let mut inputs: Vec<Input> = [
        bar(),
        MarketData::Quote(Quote::new(header(), Some((price(), quantity())), None)),
        MarketData::Trade(Trade::new(header(), price(), quantity(), Aggressor::Unknown)),
        MarketData::InstrumentRevision {
            instrument: InstrumentId::new("EXAMPLE").unwrap(),
            revision: 2,
        },
    ]
    .map(Input::Market)
    .into();
    let events = [
        OrderEvent::Acknowledged,
        OrderEvent::Rejected {
            code: RejectCode::Other,
        },
        OrderEvent::Cancelled,
        OrderEvent::Modified {
            quantity: quantity(),
            limit_price: Some(price()),
        },
        OrderEvent::CommandUnknown {
            command_id: command_id(),
        },
        OrderEvent::CommandConfirmed {
            command_id: command_id(),
        },
        OrderEvent::CommandRefused {
            command_id: command_id(),
            code: RejectCode::TooLate,
        },
    ];
    inputs.extend(events.map(|event| {
        Input::Venue(VenueFact::Order {
            scope: account(),
            client_order_id: order_id(),
            event,
        })
    }));
    let rows = [
        ReconciliationRow::LeftOut(portfolio::LeftOut {
            conid: 2002,
            quantity: Decimal::new(-125, 1),
            currency: usd,
        }),
        ReconciliationRow::LeftOutTraded,
        ReconciliationRow::Position(ReportedPosition {
            instrument: InstrumentId::new("EXAMPLE").unwrap(),
            quantity: Decimal::new(-3, 0),
            currency: usd,
        }),
        ReconciliationRow::Cash(Balance::new(Decimal::new(125, 1), usd)),
        ReconciliationRow::Order {
            client_order_id: order_id(),
            venue_order_id: VenueOrderId::new("venue-1").unwrap(),
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            filled: Size::ZERO,
            phase: PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
        },
        ReconciliationRow::Execution(fill()),
        ReconciliationRow::UnattributedExecution {
            execution_id: ExecutionId::new("by-hand-1").unwrap(),
            executed_at: Timestamp::from_unix_nanos(6),
        },
    ];
    inputs.extend(rows.map(|row| {
        Input::Venue(VenueFact::ReconciliationRow {
            request_id: command_id(),
            scope: account(),
            row,
        })
    }));
    inputs.extend(
        [
            VenueFact::Execution(fill()),
            VenueFact::ReconciliationEnd {
                request_id: command_id(),
                scope: account(),
                rows: 7,
                cutoff: Timestamp::from_unix_nanos(7),
                complete: node::Completeness::ALL,
            },
            VenueFact::CommandNotFound {
                scope: account(),
                command_id: command_id(),
                client_order_id: order_id(),
                observed_at: Timestamp::from_unix_nanos(7),
            },
            VenueFact::SessionStatus {
                venue,
                connected: false,
            },
        ]
        .map(Input::Venue),
    );
    inputs.extend(
        [
            CommandOutcome::Success,
            CommandOutcome::Unknown,
            CommandOutcome::Refused {
                code: RejectCode::RateLimited,
            },
        ]
        .map(|outcome| {
            Input::Venue(VenueFact::CommandDelivery {
                command_id: command_id(),
                client_order_id: order_id(),
                outcome,
            })
        }),
    );
    inputs.push(Input::Timer(TimerFired {
        timer_id: TimerId::new(u64::MAX),
        generation: Generation::new(3),
        scheduled_at: at(9),
    }));
    let scopes = [
        Scope::Node,
        Scope::Account(account()),
        Scope::Strategy(StrategyTag(3)),
        Scope::Instrument(InstrumentId::new("EXAMPLE").unwrap()),
    ];
    let commands = scopes.map(|scope| OperatorCommand::Halt { scope });
    let other = [
        OperatorCommand::Cancel {
            client_order_id: order_id(),
        },
        OperatorCommand::Reconcile { scope: account() },
        OperatorCommand::ReleaseHold {
            source: Engine::Kernel,
            scope: Scope::Node,
            reason: Reason::Startup,
        },
    ];
    let other = other
        .into_iter()
        .chain(scopes.map(|scope| OperatorCommand::Kill { scope }));
    inputs.extend(commands.into_iter().chain(other).map(|command| {
        Input::Operator(OperatorInput {
            command_id: command_id(),
            principal: PrincipalTag(5),
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command,
        })
    }));
    inputs.push(Input::Approval(Approval {
        request_id: command_id(),
        approved: true,
        scope: Scope::Node,
        principal: PrincipalTag(5),
        expires_at: at(50),
    }));
    inputs.extend(
        [
            LifecycleInput::Start,
            LifecycleInput::Stop,
            LifecycleInput::IngressGap {
                source: SourceTag::new(2),
            },
            LifecycleInput::DeliveryCheck {
                record: RecordSeq::FIRST,
                command_id: command_id(),
                client_order_id: order_id(),
                code: Code::StaleClearance,
            },
            LifecycleInput::DeliveryFailed {
                record: RecordSeq::FIRST,
                command_id: command_id(),
                client_order_id: order_id(),
                code: Code::DeliveryUnknown,
            },
            LifecycleInput::ReportContinue {
                request_id: command_id(),
                scope: account(),
            },
            LifecycleInput::SweepContinue,
        ]
        .map(Input::Lifecycle),
    );
    let lot = portfolio::AdoptedLot {
        quantity: Decimal::ONE,
        cost: price(),
        opened_at: Some(at(i64::MIN)),
    };
    let adoption = portfolio::Adoption::new(
        account(),
        InstrumentId::new("EXAMPLE").unwrap(),
        ids::EvidenceId::new("holding-1").unwrap(),
        Some(StrategyTag(1)),
        &[lot; 7],
    )
    .unwrap();
    inputs.push(Input::Accounting(node::AccountingInput::Adoption(adoption)));
    inputs
}

#[test]
fn an_unattributed_row_is_written_under_its_name() {
    let fact = VenueFact::ReconciliationRow {
        request_id: command_id(),
        scope: account(),
        row: ReconciliationRow::UnattributedExecution {
            execution_id: ExecutionId::new("by-hand-1").unwrap(),
            executed_at: Timestamp::from_unix_nanos(6),
        },
    };
    let written = serde_json::to_value(node::InputData(Input::Venue(fact))).unwrap();
    assert_eq!(
        written["venue"]["reconciliation_row"]["row"],
        serde_json::json!({
            "unattributed_execution": {"execution_id": "by-hand-1", "executed_at": 6}
        })
    );
}

#[test]
fn every_input_reads_back_as_recorded_within_the_message_bound() {
    let codec = codec();
    let mut bytes = vec![0; MAX_MESSAGE_BYTES];
    for input in inputs() {
        let expected = received(1, input.clone());
        let record = Record::input(
            STREAM,
            RecordSeq::FIRST,
            expected.now,
            expected.source,
            expected.source_key,
            InputData(input),
        )
        .unwrap();
        let len = codec.encode_record(&record, &mut bytes).unwrap();
        assert!(len <= 1024, "a record grew to {len} bytes");
        let decoded: Record<InputData> = codec.decode_record(&bytes[..len]).unwrap();
        assert_eq!(received_input(&decoded).unwrap(), expected);
    }
    assert_eq!(size_of::<InputData>(), size_of::<Input>());
}

fn finding(comparison: Option<Comparison>) -> Finding {
    Finding {
        id: 1,
        control: 20,
        version: 1,
        scope: Scope::Node,
        severity: Severity::Critical,
        reason: Some(2),
        restriction: Restriction::Halt,
        observed: [Some(Decimal::TEN), None],
        limit: Some(Decimal::ONE),
        comparison,
    }
}

#[test]
fn every_kind_of_output_reads_back() {
    let error = TurnError {
        code: Code::StaleData,
        scope: Scope::Node,
        correlation: Correlation {
            command_id: Some(command_id()),
            client_order_id: None,
            execution_id: None,
        },
    };
    let timer = TimerFired {
        timer_id: TimerId::new(1),
        generation: Generation::new(1),
        scheduled_at: at(1),
    };
    let facts = [
        Fact::Data(DataFact::Accepted(bar())),
        Fact::Data(DataFact::Rejected(error)),
        Fact::Rejected(error),
        Fact::RiskRefused {
            strategy: ids::StrategyTag(1),
            client_order_id: order_id(),
            refusal: risk_engine::RuleRefusal {
                check: risk_engine::Check::PriceCollar,
                rule: Some(risk_engine::RuleId(1)),
                scope: Some(risk_engine::RiskScope::Account(account())),
                measurement: Some(risk_engine::Measurement {
                    measured: Decimal::ONE,
                    partial: false,
                    cap: Decimal::ZERO,
                    unit: risk_engine::Unit::Price(Currency::new("USD", 2).unwrap()),
                }),
                unmarked: None,
            },
        },
        Fact::Order(OrderChange {
            client_order_id: order_id(),
            status: Status::PartiallyFilled,
            filled: Size::ZERO,
        }),
        Fact::Portfolio(PortfolioChange {
            scope: account(),
            instrument: InstrumentId::new("EXAMPLE").unwrap(),
            execution_id: ExecutionId::new("execution-1").unwrap(),
            client_order_id: order_id(),
            side: OrderSide::Sell,
            filled: Quantity::from_decimal(Decimal::new(15, 1)).unwrap(),
            price: Price::from_decimal(Decimal::TEN).unwrap(),
            quantity: Decimal::new(-15, 1),
            cash: Balance::new(Decimal::new(1015, 0), Currency::new("USD", 2).unwrap()),
            realized: Balance::new(Decimal::ZERO, Currency::new("USD", 2).unwrap()),
            revision: 7,
        }),
        Fact::TimerScheduled(timer),
        Fact::TimerCancelled(timer),
        Fact::Hold(HoldChange {
            hold: HoldRequest::fault(Code::CapacityReached),
            placed: true,
            state: TradingState::Halted,
        }),
        Fact::Command {
            command_id: command_id(),
            result: CommandResult::Refused(Code::StaleData),
        },
        Fact::Reconciliation {
            request_id: command_id(),
            result: ReconciliationResult::Differs,
        },
        Fact::VenueQuery(Query::Report {
            scope: account(),
            request_id: command_id(),
            since: at(1),
        }),
        Fact::ReportPending {
            request_id: command_id(),
            scope: account(),
        },
        Fact::Sweep { due: 1 },
        Fact::Finding(finding(None)),
        Fact::Finding(finding(Some(Comparison {
            sources: [SourceTag::new(1), SourceTag::new(2)],
            bar_interval: BarInterval(1),
            field: BarField::Close,
            close_time: at(10),
            quality: [Defects::NONE, Defects::GAP],
            deadline: at(15),
        }))),
    ];
    let notice = Notice {
        hold_reason: None,
        source: Engine::Risk,
        severity: Severity::Warning,
        code: Code::TimerLate,
        scope: Scope::Node,
        correlation: Correlation::default(),
    };
    let request = HoldRequest {
        source: Engine::Controls,
        scope: Scope::Node,
        reason: Reason::Shutdown,
        restriction: Restriction::ReduceOnly,
    };
    // The stored names of the local order states are fixed.
    for (status, name) in [
        (Status::WaitingForApproval, "waiting_for_approval"),
        (Status::NeverSent, "never_sent"),
    ] {
        let output = OutputData::<u32>::Fact(Fact::Order(OrderChange {
            client_order_id: order_id(),
            status,
            filled: Size::ZERO,
        }));
        let text = serde_json::to_string(&output).unwrap();
        assert!(text.contains(&format!("\"{name}\"")), "{text}");
        assert_eq!(serde_json::from_str::<OutputData<u32>>(&text).unwrap(), output);
    }
    let outputs = facts.map(OutputData::<u32>::Fact).into_iter().chain([
        OutputData::Command(7),
        OutputData::Notice(notice),
        OutputData::StrategyRecord(node::StrategyRecord {
            strategy: StrategyTag(1),
            decision: strategy_engine::DecisionRecord {
                code: u16::MAX,
                order: Some(order_id()),
                values: [Some(-1), None, Some(0), None],
                instrument: Some(InstrumentId::new("ACME").unwrap()),
            },
        }),
        OutputData::HoldRequest(request),
    ]);
    for output in outputs {
        let text = serde_json::to_string(&output).unwrap();
        assert_eq!(serde_json::from_str::<OutputData<u32>>(&text).unwrap(), output);
    }
}

#[test]
fn a_strategy_record_has_a_closed_versioned_payload() {
    use serde_json::json;

    let output = OutputData::<u32>::StrategyRecord(node::StrategyRecord {
        strategy: StrategyTag(7),
        decision: strategy_engine::DecisionRecord {
            code: 1,
            order: None,
            values: [None; 4],
            instrument: None,
        },
    });
    let wire = serde_json::to_value(&output).unwrap();
    assert_eq!(
        wire,
        json!({"strategy_record": {
            "message_version": 1, "strategy": 7, "code": 1, "order": null,
            "values": [null, null, null, null], "instrument": null
        }})
    );
    assert_eq!(
        serde_json::from_value::<OutputData<u32>>(wire.clone()).unwrap(),
        output
    );
    // A reader with only the previous output tags cannot silently skip this one.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum PreviousOutput {
        Command(serde::de::IgnoredAny),
        Fact(serde::de::IgnoredAny),
        Notice(serde::de::IgnoredAny),
        HoldRequest(serde::de::IgnoredAny),
    }
    assert!(serde_json::from_value::<PreviousOutput>(wire.clone()).is_err());
    for key in ["message_version", "order", "instrument"] {
        let mut missing = wire.clone();
        missing["strategy_record"].as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<OutputData<u32>>(missing).is_err());
    }
    for (field, value) in [
        ("message_version", json!(2)),
        ("code", json!(65536)),
        ("values", json!([1, 2, 3, 4, 5])),
        ("text", json!("extra")),
    ] {
        let mut invalid = wire.clone();
        invalid["strategy_record"][field] = value;
        assert!(serde_json::from_value::<OutputData<u32>>(invalid).is_err());
    }
    assert!(serde_json::from_value::<OutputData<u32>>(json!({"unknown": wire["strategy_record"]})).is_err());
}

#[test]
fn a_recorded_turn_replays_to_the_same_records_without_allocating() {
    let mut live = node();
    let codec = codec();
    let mut recorder = Recorder::try_new(&live, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    let mut bytes = vec![0; codec.limits().turn_bytes()];
    let input = received(1, Input::Market(bar()));
    let mut len = 0;
    let allocated = allocation_counter::measure(|| {
        let candidate = live.step(&input, &mut Trading);
        let turn = recorder.record(&candidate).unwrap();
        len = codec.encode_turn(&turn, &mut bytes).unwrap();
        recorder.recycle(turn);
        candidate.commit();
    });
    assert_eq!(allocated.count_total, 0);

    let mut scratch = vec![0; bytes.len()];
    let stored = decode_turn::<u32>(codec, &bytes[..len], &mut scratch).unwrap();
    assert!(
        stored
            .outputs()
            .iter()
            .any(|record| matches!(record.payload(), OutputData::Command(1)))
    );
    let replayed = received_input(stored.input()).unwrap();
    assert_eq!(replayed, input);
    let mut replay = node();
    let candidate = replay.step(&replayed, &mut Trading);
    assert_eq!(recorder.record(&candidate).unwrap(), stored);
}

#[test]
fn a_refused_record_keeps_the_storage_and_allocates_nothing() {
    let mut live = node();
    let mut recorder = Recorder::try_new(&live, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    let input = received(1, Input::Market(bar()));
    let candidate = live.step(&input, &mut Trading);
    let held = recorder.record(&candidate).unwrap();
    let mut refused = None;
    let allocated = allocation_counter::measure(|| refused = recorder.record(&candidate).err());
    assert_eq!(refused, Some(RecordError::NotRecycled));
    assert_eq!(allocated.count_total, 0);
    recorder.recycle(held);
    drop(candidate);

    // There is no position left for the outputs of this turn.
    let last = ReceivedInput {
        turn: TurnId::new(RecordSeq::MAX).unwrap(),
        ..input.clone()
    };
    let candidate = live.step(&last, &mut Trading);
    let allocated = allocation_counter::measure(|| refused = recorder.record(&candidate).err());
    assert!(matches!(refused, Some(RecordError::Journal(_))));
    assert_eq!(allocated.count_total, 0);
    drop(candidate);

    let candidate = live.step(&input, &mut Trading);
    let allocated = allocation_counter::measure(|| {
        let turn = recorder.record(&candidate).unwrap();
        recorder.recycle(turn);
    });
    assert_eq!(allocated.count_total, 0);
}

#[test]
fn only_the_canonical_document_is_accepted() {
    let mut live = node();
    let codec = codec();
    let mut recorder = Recorder::try_new(&live, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    let input = received(1, Input::Lifecycle(LifecycleInput::Start));
    let turn = recorder.record(&live.step(&input, &mut Trading)).unwrap();
    let mut bytes = vec![0; codec.limits().turn_bytes()];
    let len = codec.encode_turn(&turn, &mut bytes).unwrap();
    let text = String::from_utf8(bytes[..len].to_vec()).unwrap();
    let mut scratch = vec![0; bytes.len()];
    // The same value in another spelling.
    let spaced = text.replacen(':', ": ", 1);
    assert!(matches!(
        decode_turn::<u32>(codec, spaced.as_bytes(), &mut scratch),
        Err(RestoreError::NotCanonical)
    ));
    for broken in [
        text.replace("\"start\"", "\"restart\""),
        text.replace("\"lifecycle\"", "\"other\""),
    ] {
        assert!(matches!(
            decode_turn::<u32>(codec, broken.as_bytes(), &mut scratch),
            Err(RestoreError::Codec(_))
        ));
    }
}

/// A node after two turns, one of them failed, and its snapshot document.
fn snapshotted() -> (Node<Test>, Vec<u8>) {
    let mut live = node();
    live.step(
        &received(1, Input::Lifecycle(LifecycleInput::Start)),
        &mut Trading,
    )
    .commit();
    let stale = Input::Timer(TimerFired {
        timer_id: TimerId::new(0),
        generation: Generation::new(99),
        scheduled_at: at(1),
    });
    live.step(&received(3, stale), &mut Trading).commit();
    let codec = codec();
    let mut data = live.empty_data();
    let mut bytes = vec![0; codec.limits().snapshot_bytes()];
    let mut len = 0;
    let allocated = allocation_counter::measure(|| {
        let snapshot = live.snapshot(STREAM, MANIFEST, &mut data).unwrap();
        len = codec.encode_snapshot(&snapshot, &mut bytes).unwrap();
    });
    assert_eq!(allocated.count_total, 0);
    bytes.truncate(len);
    (live, bytes)
}

fn read(bytes: &[u8]) -> journal::Snapshot<NodeData<Test>> {
    let mut scratch = vec![0; bytes.len()];
    decode_snapshot(codec(), bytes, &mut scratch).unwrap()
}

fn document(node: &Node<Test>) -> Vec<u8> {
    let mut data = node.empty_data();
    let snapshot = node.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let mut bytes = vec![0; codec().limits().snapshot_bytes()];
    let len = codec().encode_snapshot(&snapshot, &mut bytes).unwrap();
    bytes.truncate(len);
    bytes
}

#[test]
fn a_snapshot_restores_the_whole_state_without_allocating() {
    let (mut live, bytes) = snapshotted();
    let snapshot = read(&bytes);
    // The failed turn's input and three fault outputs end at position 6.
    assert_eq!(snapshot.at().get(), 6);
    let mut restored = node();
    let allocated = allocation_counter::measure(|| {
        restored.restore(STREAM, MANIFEST, &snapshot).unwrap();
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(document(&restored), bytes);

    // Both continue alike, with the same timer generations and the fault hold still in force.
    for node in [&mut live, &mut restored] {
        node.step(
            &received(7, Input::Lifecycle(LifecycleInput::Start)),
            &mut Trading,
        )
        .commit();
        node.step(&received(9, Input::Market(bar())), &mut Trading)
            .commit();
    }
    assert_eq!(document(&restored), document(&live));
}

#[test]
fn a_refused_snapshot_changes_nothing() {
    let (_, bytes) = snapshotted();
    let mut target = node();
    target
        .step(&received(1, Input::Market(bar())), &mut Trading)
        .commit();
    let before = document(&target);

    let other = StreamId::new([9; 16]);
    assert!(matches!(
        target.restore(other, MANIFEST, &read(&bytes)),
        Err(RestoreError::WrongStream)
    ));

    let refused = |target: &mut Node<Test>, change: &dyn Fn(&mut NodeData<Test>)| {
        let original = read(&bytes);
        // Decode the state again, to own a copy to change.
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let mut data: NodeData<Test> = serde_json::from_value(value["state"].clone()).unwrap();
        change(&mut data);
        let changed = journal::Snapshot::new(STREAM, MANIFEST, original.at(), data).unwrap();
        target.restore(STREAM, MANIFEST, &changed).unwrap_err()
    };
    let timer = |timer_id, generation, nanos| TimerData {
        timer_id,
        generation,
        scheduled_at: at(nanos),
        suspended: false,
    };
    let controls_timer = (2 << 32) | 3;
    for bad in [
        // The same id twice, a generation never given out, an owner the node does not have,
        // a coverage timer away from the end of its calendar and more timers than room.
        vec![timer(controls_timer, 1, 5), timer(controls_timer, 2, 5)],
        vec![timer(controls_timer, 50, 5)],
        vec![timer(9 << 32, 1, 5)],
        vec![timer(0, 1, 5)],
        (0..5).map(|n| timer((1 << 32) | n, n + 1, 5)).collect(),
    ] {
        let error = refused(&mut target, &|data| {
            data.kernel.timers.clone_from(&bad);
            data.kernel.last_generation = 10;
        });
        assert!(matches!(error, RestoreError::Timers), "{bad:?}");
    }
    // A later partition refuses after earlier ones were loaded.
    let error = refused(&mut target, &|data| data.portfolio = LIMIT + 1);
    assert!(matches!(
        error,
        RestoreError::Partition {
            engine: Engine::Portfolio
        }
    ));
    assert_eq!(document(&target), before);
}

#[test]
fn a_movement_fact_in_the_earlier_form_is_refused() {
    // The totals as they were before conversions had one of their own.
    let earlier = r#"{"fact":{"movement":{"scope":{"venue":"XNAS","account":"ACC-0001"},"id":"move-1","kind":"deposit","evidence":"statement-1","amount":{"amount":"1","currency":{"code":"USD","scale":2}},"cash":"1001","totals":{"currency":{"code":"USD","scale":2},"deposits":"1","withdrawals":"0","interest":"0","dividends":"0","charges":"0"},"net_income":"0","revision":1}}}"#;
    let refused = serde_json::from_str::<OutputData<u32>>(earlier).unwrap_err();
    assert!(refused.to_string().contains("conversions"), "{refused}");

    let mut whole: serde_json::Value = serde_json::from_str(earlier).unwrap();
    whole["fact"]["movement"]["totals"]["conversions"] = serde_json::json!("0");
    serde_json::from_str::<OutputData<u32>>(&whole.to_string()).unwrap();
}

#[test]
fn a_booked_fact_in_the_earlier_form_is_refused() {
    // The fact as it was before it named the order and what the fill did.
    let earlier = r#"{"fact":{"portfolio":{"scope":{"venue":"XNAS","account":"ACC-0001"},"instrument":"ACME","execution_id":"execution-1","quantity":"1"}}}"#;
    assert!(serde_json::from_str::<OutputData<u32>>(earlier).is_err());

    // No field that was added since is read with a default.
    let added = [
        ("client_order_id", serde_json::json!("order-1")),
        ("side", serde_json::json!("buy")),
        ("filled", serde_json::json!("1")),
        ("price", serde_json::json!("10")),
        (
            "cash",
            serde_json::json!({"amount": "990", "currency": {"code": "USD", "scale": 2}}),
        ),
        (
            "realized",
            serde_json::json!({"amount": "0", "currency": {"code": "USD", "scale": 2}}),
        ),
        ("revision", serde_json::json!(1)),
    ];
    let mut whole: serde_json::Value = serde_json::from_str(earlier).unwrap();
    for (name, value) in &added {
        whole["fact"]["portfolio"][*name] = value.clone();
    }
    // Read from text, as stored records are.
    let read =
        |fact: &serde_json::Value| serde_json::from_str::<OutputData<u32>>(&fact.to_string()).map(drop);
    read(&whole).unwrap();
    for (name, _) in added {
        let mut without = whole.clone();
        without["fact"]["portfolio"].as_object_mut().unwrap().remove(name);
        let refused = read(&without).unwrap_err();
        assert!(refused.to_string().contains(name), "{name}: {refused}");
    }
}
