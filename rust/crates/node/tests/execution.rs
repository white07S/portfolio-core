//! The execution partition in whole turns: a passed order to a staged command, the final
//! barrier's refusal, the fill into the books and the saved state.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

#[path = "../../controls-engine/tests/common/mod.rs"]
mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;
mod engines;
#[path = "../../controls-engine/tests/common/market.rs"]
mod market;
#[path = "engines/wiring.rs"]
mod wiring;

use std::time::Duration;

use cache::{Read, Write};
use clock::Timestamp;
use common::{Risk, account, instrument, risk, running};
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use controls_engine::{ClearedOrder, ControlsState as Clearing, Market};
use data_engine::DataState;
use engines::Counter;
use execution_engine::{Command, ExecutionState, Query, ReportEnd, SendState, Settings};
use journal::{
    BuildId, Codec, Disposition, Limits, Manifest, ManifestData, ManifestId, Record, RecordSeq, StreamId,
    TurnId,
};
use market::{CONTINUOUS, listed, milliseconds, ns, quoted};
use market_data::SourceTag;
use money::{Currency, Price, Quantity};
use node::{
    Books, Chain, Code, CommandData, CommandResult, ControlsEmitter, ControlsViews, Durable, DurableTurn,
    Engine, Engines, Event, ExecutionEmitter, ExecutionViews, Fact, FillViews, HoldRequest, Input,
    LifecycleInput, Node, NodeConfig, NodeData, OperatorCommand, OperatorInput, OutputData, Partitions,
    Persist, PrincipalTag, ReceivedInput, ReconciliationResult, ReconciliationRow, Recorder, RiskEmitter,
    RiskViews, StateConfig, StateRefused, Subscriptions, Tag, TurnError, VenueFact, Verdict, execution_code,
    fill_code, report_row,
};
use orders::{CommandOutcome, Execution, Fill, Status};
use portfolio_engine::PortfolioState;
use risk_engine::PassedOrder;
use rust_decimal::Decimal;
use timers::Calendar;
use wiring::Holds;

struct Test;

impl Chain for Test {
    type Intent = ();
    type Passed = PassedOrder;
    type Cleared = ClearedOrder;
    type Command = Command;

    fn is_cancel(command: &Command) -> bool {
        command.is_cancel()
    }

    fn command_id(command: &Command) -> CommandId {
        command.command_id()
    }
}

impl Partitions for Test {
    type Data = Counter;
    type Strategy = Counter;
    type Risk = Counter;
    type Controls = Holds;
    type Execution = ExecutionState;
    type Portfolio = PortfolioState;
}

impl Durable for Test {
    type CommandData = CommandData;

    fn command_data(command: &Command) -> CommandData {
        CommandData::from(command)
    }
}

macro_rules! unsaved {
    ($($partition:ty),*) => {$(
        impl Persist for $partition {
            type Data = ();
            fn empty_data(&self) {}
            fn save(&self, (): &mut ()) {}
            fn restore(&mut self, (): &()) -> Result<(), StateRefused> {
                Ok(())
            }
        }
    )*};
}

unsaved!(Counter, Holds);

/// The composition: risk hands over a prepared passed order, controls is the real barrier and
/// execution the real engine.
struct Wired {
    passed: Option<PassedOrder>,
    controls: Clearing,
    data: DataState,
    calendar: Calendar,
}

impl Wired {
    fn market(&self) -> Market<'_> {
        Market {
            calendar: &self.calendar,
            data: &self.data,
        }
    }
}

fn failed(code: Code) -> TurnError {
    TurnError {
        code,
        scope: node::Scope::Node,
        correlation: node::Correlation::default(),
    }
}

impl Engines<Test> for Wired {
    fn risk(
        &mut self,
        _: &ReceivedInput,
        _: Event<'_>,
        _: Write<'_, Counter>,
        _: RiskViews<'_, Test>,
        mut out: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        if let Some(order) = self.passed.take() {
            out.passed(order).unwrap();
        }
        Ok(())
    }

    fn check(
        &mut self,
        _: &ReceivedInput,
        (): (),
        _: Write<'_, Counter>,
        _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn clear(
        &mut self,
        received: &ReceivedInput,
        order: PassedOrder,
        _: Write<'_, Holds>,
        views: ControlsViews<'_, Test>,
        mut out: ControlsEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let ttl = views.execution.get().command_ttl();
        let market = Market {
            calendar: &self.calendar,
            data: &self.data,
        };
        let (cleared, _) = self.controls.clear(order, market, ttl, received.now).unwrap();
        out.cleared(cleared).unwrap();
        Ok(())
    }

    fn place(
        &mut self,
        received: &ReceivedInput,
        order: ClearedOrder,
        mut state: Write<'_, ExecutionState>,
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        state
            .get_mut()
            .place(order, received.now, &mut out)
            .map_err(|error| failed(execution_code(&error)))
    }

    fn execution(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, ExecutionState>,
        _: ExecutionViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        let state = state.get_mut();
        match event {
            Event::Input(Input::Venue(VenueFact::Order {
                scope,
                client_order_id,
                event,
            })) => state.venue_event(*scope, *client_order_id, event, &mut out),
            Event::Fact(Fact::Command {
                command_id,
                result: CommandResult::Refused(_),
            }) => state.command_refused(*command_id, &mut out),
            Event::Input(Input::Venue(VenueFact::CommandDelivery {
                command_id,
                client_order_id,
                outcome,
            })) => state.delivery(*command_id, *client_order_id, outcome, received.now, &mut out),
            Event::Input(Input::Venue(VenueFact::CommandNotFound {
                scope,
                command_id,
                client_order_id,
                observed_at,
            })) => state
                .not_found(
                    *scope,
                    *command_id,
                    *client_order_id,
                    *observed_at,
                    received.now,
                    &mut out,
                )
                .map(drop),
            Event::Input(Input::Venue(VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            })) => {
                state.report_row(*request_id, *scope, report_row(row));
                Ok(())
            }
            Event::Input(Input::Venue(VenueFact::ReconciliationEnd {
                request_id,
                scope,
                rows,
                cutoff,
                complete,
            })) => {
                let end = ReportEnd {
                    rows: *rows,
                    complete: *complete,
                    cutoff: *cutoff,
                };
                state.report_end(*request_id, *scope, end, &mut out)
            }
            Event::Input(Input::Lifecycle(LifecycleInput::ReportContinue { request_id, scope })) => {
                state.report_continue(*request_id, *scope, &mut out)
            }
            Event::Input(Input::Operator(OperatorInput {
                command_id,
                command: OperatorCommand::Reconcile { scope },
                ..
            })) if command_id.as_str() != "op-1" => {
                state.reconcile(*command_id, *scope, received.now, &mut out)
            }
            Event::Input(_) | Event::Fact(_) => Ok(()),
        }
        .map_err(|error| failed(execution_code(&error)))
    }

    fn fill(
        &mut self,
        received: &ReceivedInput,
        execution: &Execution,
        mut state: Write<'_, ExecutionState>,
        books: Books<'_, PortfolioState>,
        _: FillViews<'_, Test>,
        mut out: ExecutionEmitter<'_, Test>,
    ) -> Result<(), TurnError> {
        state
            .get_mut()
            .fill(execution, received.now, books, &mut out)
            .map_err(|error| failed(fill_code(&error)))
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
        received: &ReceivedInput,
        command: &Command,
        _: Read<'_, Holds>,
        _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>,
    ) -> Result<Verdict, TurnError> {
        let clearance = command.clearance().expect("a cancel is not asked about");
        Ok(
            match self.controls.recheck(clearance, self.market(), received.now) {
                Ok(_) => Verdict::Permit,
                Err(_) => Verdict::Refuse {
                    code: Code::CommandExpired,
                },
            },
        )
    }
}

fn node() -> Node<Test> {
    configured(execution(serde_json::json!([])))
}

/// The `execution` section whose `venues` is `venues`.
fn execution(venues: serde_json::Value) -> Settings {
    serde_json::from_value(serde_json::json!({
        "venues": venues,
        "id_namespace": "node-a",
        "command_ttl": 5_000_000,
        "capacity": {"orders": 4, "report_rows": 4, "report_step": 1, "sweep_step": 1},
        "ledger": {"capacity": 8, "retention": 1_000_000_000}
    }))
    .unwrap()
}

/// A node with these execution settings.
fn configured(execution: Settings) -> Node<Test> {
    let portfolio: portfolio_engine::Settings = serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "V1", "account": "A1",
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "100000"}],
            "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": []
        }],
        "accounting_capacity": 4,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": 100
    }))
    .unwrap();
    let mut subscriptions = Subscriptions::new();
    subscriptions.subscribe(Tag::OperatorInput, Engine::Risk).unwrap();
    subscriptions
        .subscribe(Tag::VenueInput, Engine::Execution)
        .unwrap();
    subscriptions
        .subscribe(Tag::OperatorInput, Engine::Execution)
        .unwrap();
    subscriptions
        .subscribe(Tag::LifecycleInput, Engine::Execution)
        .unwrap();
    subscriptions
        .subscribe(Tag::CommandFact, Engine::Execution)
        .unwrap();
    Node::try_new(NodeConfig {
        messages: 16,
        outputs: 16,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 1,
            calendars: Vec::new().into(),
            data: (),
            strategy: (),
            risk: (),
            controls: (),
            execution,
            portfolio,
        },
    })
    .unwrap()
}

fn received(now: Timestamp, input: Input) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now,
        source: SourceTag::new(1),
        source_key: None,
        input,
    }
}

/// The input whose turn hands the passed order to the chain.
fn go(now: Timestamp) -> ReceivedInput {
    received(
        now,
        Input::Operator(OperatorInput {
            command_id: CommandId::new("op-1").unwrap(),
            principal: PrincipalTag(1),
            command: OperatorCommand::Reconcile { scope: account() },
        }),
    )
}

/// Risk's proof, decided at `now`, and the composition that carries it.
fn wired(risk: &mut Risk, now: Timestamp, calendar: Calendar) -> Wired {
    let passed = risk.passed_with("a", OrderSide::Sell, CONTINUOUS, ns(1_000_000_000), now);
    Wired {
        passed: Some(passed),
        controls: running(4),
        data: quoted(500),
        calendar,
    }
}

fn outputs(node: &mut Node<Test>, input: &ReceivedInput, wired: &mut Wired) -> Vec<OutputData<CommandData>> {
    let candidate = node.step(input, wired);
    assert_eq!(
        candidate.disposition(),
        Disposition::Applied,
        "{:?}",
        candidate.fault()
    );
    let outputs = candidate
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
    outputs
}

fn status(node: &Node<Test>) -> Option<Status> {
    node.read(|state| {
        let views = state.get().views();
        let id = ClientOrderId::new("a").unwrap();
        views
            .execution
            .get()
            .order(&id)
            .map(|tracked| tracked.order().status())
    })
}

/// One millisecond in, on [`milliseconds`].
const NOW: Timestamp = Timestamp::from_unix_nanos(1_000_000);

fn fill(quantity: i64) -> ReceivedInput {
    let execution = Execution {
        scope: account(),
        instrument: instrument("ACME"),
        client_order_id: ClientOrderId::new("a").unwrap(),
        side: OrderSide::Sell,
        fill: Fill {
            execution_id: ExecutionId::new("exec-1").unwrap(),
            quantity: Quantity::from_decimal(Decimal::from(quantity)).unwrap(),
            price: Price::from_decimal(Decimal::from(100)).unwrap(),
            executed_at: NOW,
        },
        currency: Currency::new("USD", 2).unwrap(),
    };
    received(ns(2_000_000), Input::Venue(VenueFact::Execution(execution)))
}

#[test]
fn a_deadline_inside_the_running_millisecond_stages_nothing() {
    let (mut node, mut risk) = (node(), risk());
    let mut wired = wired(&mut risk, ns(600), listed());
    // The order is placed in the turn it was decided in.
    let produced = outputs(&mut node, &go(ns(600)), &mut wired);
    // 700 ns rounds down to millisecond 0, which has begun: never sent.
    assert!(
        !produced
            .iter()
            .any(|output| matches!(output, OutputData::Command(_)))
    );
    assert_eq!(status(&node), Some(Status::NeverSent));
}

#[test]
fn a_command_that_passes_both_barriers_leaves_and_its_record_reads_back() {
    let (mut node, mut risk) = (node(), risk());
    let mut wired = wired(&mut risk, NOW, milliseconds());
    let produced = outputs(&mut node, &go(NOW), &mut wired);
    let Some(OutputData::Command(command)) = produced.last() else {
        panic!("{produced:?}")
    };
    let text = serde_json::to_string(command).unwrap();
    assert_eq!(&serde_json::from_str::<CommandData>(&text).unwrap(), command);
    let orders::Command::Place(place) = orders::Command::from(command.clone()) else {
        panic!("a place")
    };
    assert_eq!((place.scope, place.instrument), (account(), instrument("ACME")));
    assert_eq!(status(&node), Some(Status::PendingNew));

    let produced = outputs(&mut node, &fill(10), &mut wired);
    assert!(
        matches!(
            produced.as_slice(),
            [OutputData::Fact(Fact::Order(order)), OutputData::Fact(Fact::Portfolio(change))]
                if order.status == Status::Filled && change.quantity == Decimal::from(-10)
        ),
        "{produced:?}"
    );
}

#[test]
fn a_command_refused_at_the_final_barrier_closes_its_order() {
    let (mut node, mut risk) = (node(), risk());
    let mut wired = wired(&mut risk, NOW, milliseconds());
    // A hold placed after clearance makes the proof stale at the final check.
    let mut held = Held(&mut wired);
    let candidate = node.step(&go(NOW), &mut held);
    assert!(
        !candidate
            .outputs()
            .iter()
            .any(|envelope| matches!(envelope.output(), node::Output::Command(_)))
    );
    candidate.commit();
    assert_eq!(status(&node), Some(Status::NeverSent));
}

/// As [`Wired`], but the final check refuses.
struct Held<'a>(&'a mut Wired);

#[rustfmt::skip]
impl Engines<Test> for Held<'_> {
    fn risk(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, Counter>, d: RiskViews<'_, Test>,
        e: RiskEmitter<'_, Test>) -> Result<(), TurnError> { self.0.risk(a, b, c, d, e) }
    fn check(&mut self, a: &ReceivedInput, b: (), c: Write<'_, Counter>, d: RiskViews<'_, Test>,
        e: RiskEmitter<'_, Test>) -> Result<(), TurnError> { self.0.check(a, b, c, d, e) }
    fn clear(&mut self, a: &ReceivedInput, b: PassedOrder, c: Write<'_, Holds>, d: ControlsViews<'_, Test>,
        e: ControlsEmitter<'_, Test>) -> Result<(), TurnError> { self.0.clear(a, b, c, d, e) }
    fn place(&mut self, a: &ReceivedInput, b: ClearedOrder, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, Test>, e: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        self.0.place(a, b, c, d, e)
    }
    fn execution(&mut self, a: &ReceivedInput, b: Event<'_>, c: Write<'_, ExecutionState>,
        d: ExecutionViews<'_, Test>, e: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        self.0.execution(a, b, c, d, e)
    }
    fn apply_hold(&mut self, _: &ReceivedInput, _: HoldRequest, _: Write<'_, Holds>,
        _: ControlsViews<'_, Test>, _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> { Ok(()) }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Holds>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> { Ok(()) }
    fn permit(&mut self, _: &ReceivedInput, _: &Command, _: Read<'_, Holds>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<Verdict, TurnError> {
        Ok(Verdict::Refuse { code: Code::TradingHalted })
    }
}

#[test]
fn the_execution_partition_is_saved_and_restored() {
    let (mut source, mut risk) = (node(), risk());
    let mut wired = wired(&mut risk, NOW, milliseconds());
    outputs(&mut source, &go(NOW), &mut wired);
    outputs(&mut source, &fill(4), &mut wired);

    let stream = StreamId::new([1; 16]);
    let manifest = ManifestId::new([2; 16]);
    let mut data: NodeData<Test> = source.empty_data();
    let codec = Codec::new(Limits::new(16, 65_536, 65_536).unwrap());
    let mut bytes = vec![0; 1 << 16];
    let length = {
        let snapshot = source.snapshot(stream, manifest, &mut data).unwrap();
        codec.encode_snapshot(&snapshot, &mut bytes).unwrap()
    };
    let snapshot = node::decode_snapshot(codec, &bytes[..length], &mut vec![0; 1 << 16]).unwrap();
    let mut restored = node();
    restored.restore(stream, manifest, &snapshot).unwrap();

    let mut again: NodeData<Test> = restored.empty_data();
    restored.snapshot(stream, manifest, &mut again).unwrap();
    assert_eq!(
        serde_json::to_string(&again).unwrap(),
        serde_json::to_string(&data).unwrap()
    );
    assert_eq!(status(&restored), Some(Status::PartiallyFilled));
}

fn venue(fact: VenueFact) -> ReceivedInput {
    received(ns(2_000_000), Input::Venue(fact))
}

#[test]
fn a_lost_reply_and_its_report_are_recovered_through_whole_turns() {
    let (mut source, mut risk) = (node(), risk());
    let mut wired = wired(&mut risk, NOW, milliseconds());
    let produced = outputs(&mut source, &go(NOW), &mut wired);
    let Some(OutputData::Command(CommandData::Place {
        command_id,
        client_order_id,
        ..
    })) = produced.last()
    else {
        panic!("{produced:?}")
    };
    let (command_id, client_order_id) = (*command_id, *client_order_id);

    let lost = venue(VenueFact::CommandDelivery {
        command_id,
        client_order_id,
        outcome: CommandOutcome::Unknown,
    });
    let produced = outputs(&mut source, &lost, &mut wired);
    let asked = Query::Command {
        scope: account(),
        command_id,
        client_order_id,
    };
    assert!(
        produced.contains(&OutputData::Fact(Fact::VenueQuery(asked))),
        "{produced:?}"
    );
    assert!(
        produced
            .iter()
            .any(|output| matches!(output, OutputData::HoldRequest(_))),
        "{produced:?}"
    );

    let absent = venue(VenueFact::CommandNotFound {
        scope: account(),
        command_id,
        client_order_id,
        observed_at: ns(2_000_000),
    });
    let produced = outputs(&mut source, &absent, &mut wired);
    // The command's deadline is long past: it stays unknown and nothing is sent.
    assert!(
        !produced
            .iter()
            .any(|output| matches!(output, OutputData::Command(_))),
        "{produced:?}"
    );
    assert_eq!(status(&source), Some(Status::PendingNew));

    let request_id = CommandId::new("reconcile-1").unwrap();
    let reconcile = received(
        ns(2_000_000),
        Input::Operator(OperatorInput {
            command_id: request_id,
            principal: PrincipalTag(1),
            command: OperatorCommand::Reconcile { scope: account() },
        }),
    );
    outputs(&mut source, &reconcile, &mut wired);
    let row = venue(VenueFact::ReconciliationRow {
        request_id,
        scope: account(),
        row: ReconciliationRow::Order {
            client_order_id,
            venue_order_id: ids::VenueOrderId::new("venue-1").unwrap(),
            quantity: Quantity::from_decimal(Decimal::from(10)).unwrap(),
            filled: money::Size::ZERO,
            phase: CONTINUOUS,
        },
    });
    outputs(&mut source, &row, &mut wired);

    // The staged report and the unknown delivery are part of the saved state.
    let mut restored = reopened(&mut source);
    restored.read(|state| {
        let views = state.get().views();
        let execution = views.execution.get();
        assert_eq!(execution.report_orders().len(), 1);
        let place = execution.order(&client_order_id).unwrap().place().unwrap();
        assert!(matches!(place.send, SendState::Unknown { .. }));
    });

    let end = venue(VenueFact::ReconciliationEnd {
        request_id,
        scope: account(),
        rows: 1,
        cutoff: ns(2_000_000),
        complete: true,
    });
    let produced = outputs(&mut restored, &end, &mut wired);
    // One row or order a turn: the listed row now, the partition's order in the next.
    assert!(
        produced.contains(&OutputData::Fact(Fact::ReportPending {
            request_id,
            scope: account(),
        })),
        "{produced:?}"
    );

    // So is how far the comparison has come.
    let mut restored = reopened(&mut restored);
    let go_on = received(
        ns(2_000_000),
        Input::Lifecycle(LifecycleInput::ReportContinue {
            request_id,
            scope: account(),
        }),
    );
    let produced = outputs(&mut restored, &go_on, &mut wired);
    assert!(
        produced.contains(&OutputData::Fact(Fact::Reconciliation {
            request_id,
            result: ReconciliationResult::Differs,
        })),
        "{produced:?}"
    );
}

/// A new node restored from a snapshot of `source`.
fn reopened(source: &mut Node<Test>) -> Node<Test> {
    let (stream, manifest) = (StreamId::new([1; 16]), ManifestId::new([2; 16]));
    let mut data: NodeData<Test> = source.empty_data();
    let codec = Codec::new(Limits::new(16, 65_536, 65_536).unwrap());
    let mut bytes = vec![0; 1 << 16];
    let length = {
        let snapshot = source.snapshot(stream, manifest, &mut data).unwrap();
        codec.encode_snapshot(&snapshot, &mut bytes).unwrap()
    };
    let snapshot = node::decode_snapshot(codec, &bytes[..length], &mut vec![0; 1 << 16]).unwrap();
    let mut restored = node();
    restored.restore(stream, manifest, &snapshot).unwrap();
    restored
}

/// A manifest whose configuration is the execution settings, the one section the test varies.
type Recorded = Manifest<Settings, (), (), (), ()>;

fn codec() -> Codec {
    Codec::new(Limits::new(16, 65_536, 65_536).unwrap())
}

/// The stored bytes of a manifest declaring `venues`.
fn stored(id: ManifestId, venues: serde_json::Value) -> Vec<u8> {
    let build = BuildId::new("example").unwrap();
    let manifest: Recorded = Manifest::new(
        StreamId::new([1; 16]),
        id,
        ManifestData {
            configuration: execution(venues),
            definitions: (),
            calendar: (),
            initial_balances: (),
            strategy_id: build,
            build_id: build,
            initial_counters: (),
        },
    );
    let mut bytes = vec![0; 1 << 16];
    let length = codec().encode_manifest(&manifest, &mut bytes).unwrap();
    bytes.truncate(length);
    bytes
}

/// A new node built from nothing but the stored manifest.
fn built(manifest: &[u8]) -> (Recorded, Node<Test>) {
    let manifest: Recorded = codec().decode_manifest(manifest).unwrap();
    let node = configured(manifest.data().configuration.clone());
    (manifest, node)
}

/// Steps `node`, keeps what the journal would store of the turn and commits it.
fn journalled(
    node: &mut Node<Test>,
    manifest: &Recorded,
    input: &ReceivedInput,
    wired: &mut Wired,
) -> DurableTurn<CommandData> {
    let (stream, id) = (manifest.stream_id(), manifest.manifest_id());
    let mut recorder = Recorder::try_new(node, stream, id, SourceTag::new(2)).unwrap();
    let candidate = node.step(input, wired);
    assert_eq!(
        candidate.disposition(),
        Disposition::Applied,
        "{:?}",
        candidate.fault()
    );
    let turn = recorder.record(&candidate).unwrap();
    candidate.commit();
    turn
}

/// The turns of a place whose reply is lost and whose command the venue then says it has not
/// seen, on a node of the stored `manifest`.
fn lost_and_not_found(manifest: &[u8]) -> Vec<DurableTurn<CommandData>> {
    let ((manifest, mut source), mut risk) = (built(manifest), risk());
    let mut wired = wired(&mut risk, NOW, milliseconds());
    let placed = journalled(&mut source, &manifest, &go(NOW), &mut wired);
    let Some(OutputData::Command(CommandData::Place {
        command_id,
        client_order_id,
        ..
    })) = placed.outputs().last().map(Record::payload)
    else {
        panic!("{placed:?}")
    };
    let (command_id, client_order_id) = (*command_id, *client_order_id);
    let facts = [
        VenueFact::CommandDelivery {
            command_id,
            client_order_id,
            outcome: CommandOutcome::Unknown,
        },
        VenueFact::CommandNotFound {
            scope: account(),
            command_id,
            client_order_id,
            observed_at: NOW,
        },
    ];
    let mut turns = vec![placed];
    for fact in facts {
        let input = received(NOW, Input::Venue(fact));
        turns.push(journalled(&mut source, &manifest, &input, &mut wired));
    }
    turns
}

/// The turns a node of the stored `manifest` makes of the inputs `recorded` holds, and no venue.
fn replayed(recorded: &[DurableTurn<CommandData>], manifest: &[u8]) -> Vec<DurableTurn<CommandData>> {
    let ((manifest, mut node), mut risk) = (built(manifest), risk());
    let mut wired = wired(&mut risk, NOW, milliseconds());
    recorded
        .iter()
        .map(|turn| {
            let input = node::received_input(turn.input()).unwrap();
            journalled(&mut node, &manifest, &input, &mut wired)
        })
        .collect()
}

#[test]
fn a_replayed_retry_decision_reads_only_the_declared_behaviour() {
    let nothing = stored(ManifestId::new([2; 16]), serde_json::json!([]));
    let resend = stored(
        ManifestId::new([3; 16]),
        serde_json::json!([{"venue": "V1", "behaviour": {"duplicate_send": "idempotent"}}]),
    );
    // Only a resend that is not proven safe is refused as a delivery still unknown.
    let refused = |turns: &[DurableTurn<CommandData>]| {
        turns.last().unwrap().outputs().iter().any(|record| {
            matches!(record.payload(), OutputData::Fact(Fact::Rejected(error)) if error.code == Code::DeliveryUnknown)
        })
    };
    for (manifest, unproven) in [(&nothing, true), (&resend, false)] {
        let recorded = lost_and_not_found(manifest);
        assert_eq!(refused(&recorded), unproven, "{recorded:?}");
        assert_eq!(replayed(&recorded, manifest), recorded);
    }
    // The same inputs under the other manifest decide the other way.
    assert!(refused(&replayed(&lost_and_not_found(&resend), &nothing)));
}
