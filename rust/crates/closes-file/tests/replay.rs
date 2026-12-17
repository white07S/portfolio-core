//! A node with the data and controls engines, fed by a broker source and the file of closes: the
//! price comparison finds a divergence and a missing close, and a replay of the journal
//! reproduces them. A close alone is never a reference price.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

mod common;
#[path = "../../controls-engine/tests/common/mod.rs"]
mod controls;

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use cache::{Read, State, Write};
use clock::{Clock, Timestamp};
use common::*;
use contracts::{ClientOrderId, OrderSide};
use controls_engine::{
    BarField, CROSS_SOURCE, Config as ControlsConfig, Control, ControlId, ControlType, ControlsState,
    DecisionCode, Fact as Seen, FactKind, Market, PriceComparison, Register, Registration, ReleaseRule,
    Restriction, SOURCE_DIVERGENCE, SOURCE_MISSING, Trigger,
};
use data_engine::{BarInterval, DataState, Observation, Unusable, Value};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, VenueId};
use instruments::{InstrumentSpec, PriceSign};
use journal::{
    BuildId, Capacity, Codec, Frame, Journal, Limits, MAX_MESSAGE_BYTES, Manifest, ManifestData, ManifestId,
    MemoryStore, RecordSeq, StreamId,
};
use market_data::{Bar, Header, SourceTag};
use money::{Currency, Notional, Quantity, Size};
use node::*;
use node_runtime::*;
use portfolio::{Balance, Book, Limits as BookLimits, RestoredAccounting, RestoredPosition};
use risk_engine::{
    Check, Config as RiskConfig, CurrencyCaps, Denial, Mark, Policies, RiskScope, RiskState, RuleRefusal,
    View, WindowConfig,
};
use strategy_engine::Proposal;
use timers::{Calendar, Listing, PhaseIntervals, SessionIntervals};

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const OWN: SourceTag = SourceTag::new(0);
const BROKER: SourceTag = SourceTag::new(2);
const COMPARISON: u32 = 20;
const OUTPUTS: usize = 32;
const TURN_BYTES: usize = 128 * 1024;

#[derive(Debug)]
struct Empty;
impl State for Empty {
    type Config = ();
    type Error = Infallible;
    fn try_new((): &()) -> Result<Self, Infallible> {
        Ok(Self)
    }
    fn copy_from(&mut self, _: &Self) {}
}
impl Persist for Empty {
    type Data = u32;
    fn empty_data(&self) -> u32 {
        0
    }
    fn save(&self, _: &mut u32) {}
    fn restore(&mut self, _: &u32) -> Result<(), StateRefused> {
        Ok(())
    }
}

/// The controls partition, which the node cannot save yet. The replay here starts from genesis
/// and compares outputs, so nothing of it is saved or restored.
struct Controls(ControlsState);
impl State for Controls {
    type Config = <ControlsState as State>::Config;
    type Error = <ControlsState as State>::Error;
    fn try_new(config: &Self::Config) -> Result<Self, Self::Error> {
        ControlsState::try_new(config).map(Self)
    }
    fn copy_from(&mut self, source: &Self) {
        self.0.copy_from(&source.0);
    }
}
impl node::ControlsState for Controls {
    fn apply_fault_hold(&mut self, code: Code, now: Timestamp) -> HoldChange {
        node::ControlsState::apply_fault_hold(&mut self.0, code, now)
    }
    fn fault_hold(&self) -> Option<Code> {
        node::ControlsState::fault_hold(&self.0)
    }
}
impl Persist for Controls {
    type Data = u32;
    fn empty_data(&self) -> u32 {
        0
    }
    fn save(&self, _: &mut u32) {}
    fn restore(&mut self, _: &u32) -> Result<(), StateRefused> {
        Ok(())
    }
}

struct Composition;
impl Chain for Composition {
    type Intent = ();
    type Passed = ();
    type Cleared = ();
    type Command = ();
    fn is_cancel((): &()) -> bool {
        false
    }
    fn command_id((): &()) -> ids::CommandId {
        ids::CommandId::new("command-1").unwrap()
    }
}
impl Partitions for Composition {
    type Data = DataState;
    type Strategy = Empty;
    type Risk = Empty;
    type Controls = Controls;
    type Execution = Empty;
    type Portfolio = Empty;
}
impl Durable for Composition {
    type CommandData = u32;
    fn command_data((): &()) -> u32 {
        0
    }
}

fn failed<E>(_: E) -> TurnError {
    TurnError {
        code: Code::InvariantViolation,
        scope: Scope::Node,
        correlation: Correlation::default(),
    }
}

struct Wiring;
#[rustfmt::skip]
impl Engines<Composition> for Wiring {
    fn data(&mut self, received: &ReceivedInput, _: Event<'_>, state: Write<'_, DataState>,
        _: DataViews<'_, Composition>, mut out: DataEmitter<'_, Composition>) -> Result<(), TurnError> {
        match &received.input {
            Input::Market(MarketData::Observation(observation)) => {
                data_engine::admit(state, received.source, received.now, observation, &mut out).map_err(failed)
            }
            Input::Timer(_) | Input::Lifecycle(_) => {
                data_engine::check(state, received.now, &mut out).map_err(failed)
            }
            Input::Market(_)
            | Input::Venue(_)
            | Input::Operator(_)
            | Input::Approval(_)
            | Input::Accounting(_) => Ok(()),
        }
    }
    fn controls(&mut self, received: &ReceivedInput, event: Event<'_>, mut state: Write<'_, Controls>,
        views: ControlsViews<'_, Composition>, mut out: ControlsEmitter<'_, Composition>) -> Result<(), TurnError> {
        let (state, data, now) = (&mut state.get_mut().0, views.data.get(), received.now);
        match event {
            Event::Fact(Fact::Data(DataFact::Admitted(admitted))) => {
                state.observe(Seen::Data(admitted), data, now, &mut out).map_err(failed)
            }
            Event::Input(Input::Timer(fired)) => match controls_timer_owner(fired.timer_id) {
                Some(owner) => state
                    .fire_detector(owner, fired.scheduled_at, data, now, &mut out)
                    .map_err(failed),
                None => Ok(()),
            },
            Event::Input(Input::Lifecycle(_)) => state.arm_detectors(data, now, &mut out).map_err(failed),
            Event::Input(_) | Event::Fact(_) => Ok(()),
        }
    }
    fn check(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Empty>, _: RiskViews<'_, Composition>,
        _: RiskEmitter<'_, Composition>) -> Result<(), TurnError> { Ok(()) }
    fn clear(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Controls>,
        _: ControlsViews<'_, Composition>, _: ControlsEmitter<'_, Composition>) -> Result<(), TurnError> { Ok(()) }
    fn place(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Empty>, _: ExecutionViews<'_, Composition>,
        _: ExecutionEmitter<'_, Composition>) -> Result<(), TurnError> { Ok(()) }
    fn apply_hold(&mut self, _: &ReceivedInput, _: HoldRequest, _: Write<'_, Controls>,
        _: ControlsViews<'_, Composition>, _: ControlsEmitter<'_, Composition>) -> Result<(), TurnError> { Ok(()) }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Controls>,
        _: ControlsViews<'_, Composition>, _: ControlsEmitter<'_, Composition>) -> Result<(), TurnError> { Ok(()) }
    fn permit(&mut self, _: &ReceivedInput, (): &(), _: Read<'_, Controls>,
        _: ControlsViews<'_, Composition>, _: ControlsEmitter<'_, Composition>) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

fn node() -> Node<Composition> {
    let mut register = controls::controls();
    register.push(Control {
        id: ControlId(COMPARISON),
        kind: ControlType::Detective,
        trigger: Trigger::OnFact,
        version: 1,
        last_test: controls_engine::LastTest::NotTested,
        ..controls::control(COMPARISON)
    });
    let controls = ControlsConfig::new(
        Arc::new(Register::new(register).unwrap()),
        Arc::new(controls::principals()),
        NonZeroUsize::new(4).unwrap(),
        &controls::policies(&[1]),
    )
    .unwrap()
    .with_detectors(
        vec![Registration {
            control: ControlId(COMPARISON),
            implementation: CROSS_SOURCE.to_owned(),
            scopes: vec![RiskScope::Instrument(acme())],
            subscriptions: vec![FactKind::Data],
            parameters: BTreeMap::new(),
            state_schema_version: 1,
            restriction: Restriction::ReduceOnly,
            release: ReleaseRule::Operator,
            state_bytes: 0,
            max_findings: 4,
            price_comparison: Some(PriceComparison {
                sources: [BROKER, SourceTag::new(3)],
                instrument: acme(),
                bar_interval: BarInterval(1),
                field: BarField::Close,
                threshold: data::price("0.5"),
                grace: Duration::from_nanos((3 * HOUR).unsigned_abs()),
                pending: 4,
            }),
        }],
        &[],
        Duration::from_nanos((24 * HOUR).unsigned_abs()),
    )
    .unwrap();
    let mut subscriptions = Subscriptions::new();
    for tag in [Tag::MarketInput, Tag::TimerInput, Tag::LifecycleInput] {
        subscriptions.subscribe(tag, Engine::Data).unwrap();
    }
    for tag in [Tag::DataFact, Tag::TimerInput, Tag::LifecycleInput] {
        subscriptions.subscribe(tag, Engine::Controls).unwrap();
    }
    Node::try_new(NodeConfig {
        messages: 32,
        outputs: OUTPUTS,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(24 * 3_600),
        subscriptions,
        state: StateConfig {
            timers: 4,
            calendars: [].into(),
            data: data_config(&data_settings()),
            strategy: (),
            risk: (),
            controls,
            execution: (),
            portfolio: (),
        },
    })
    .unwrap()
}

fn codec() -> Codec {
    Codec::new(Limits::new(OUTPUTS, MAX_MESSAGE_BYTES, TURN_BYTES).unwrap())
}

fn manifest() -> Manifest<u32, (), (), (), ()> {
    let id = BuildId::new("example").unwrap();
    Manifest::new(
        STREAM,
        MANIFEST,
        ManifestData {
            configuration: 1,
            definitions: (),
            calendar: (),
            initial_balances: (),
            strategy_id: id,
            build_id: id,
            initial_counters: (),
        },
    )
}

struct Released;
impl Release<u32> for Released {
    fn destination(&self, _: &OutputData<u32>) -> Option<journal::Destination> {
        None
    }
    fn release(&mut self, _: &DurableTurn<u32>) {}
}

struct SharedClock(Arc<Wound>);
impl Clock for SharedClock {
    fn now(&self) -> Timestamp {
        self.0.now()
    }
}

#[derive(Default)]
struct Feed(VecDeque<External>);
impl Arrivals for Feed {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.0.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

type Subject = Runner<Composition, Wiring, MemoryStore, SharedClock, Released>;

fn runner(clock: Arc<Wound>) -> Subject {
    let capacity = Capacity {
        turns: 64,
        bytes: 1024 * 1024,
        obligations: 64,
    };
    let store = MemoryStore::new(codec(), &manifest(), capacity).unwrap();
    let config = Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: OWN,
        limits: codec().limits(),
        ingress: NonZeroUsize::new(4).unwrap(),
    };
    Runner::try_new(node(), Wiring, store, SharedClock(clock), Released, config).unwrap()
}

/// Run turns until nothing is queued or due.
async fn settle(runner: &mut Subject, inputs: impl IntoIterator<Item = External>) {
    let mut feed = Feed(inputs.into_iter().collect());
    for _ in 0..32 {
        match runner.turn(&mut feed).await.unwrap() {
            Turned::Idle => return,
            Turned::Committed { disposition, .. } => {
                assert_eq!(disposition, journal::Disposition::Applied);
            }
            other @ (Turned::ShutDown | Turned::AlreadyRecorded { .. }) => panic!("{other:?}"),
        }
    }
    panic!("the node does not settle");
}

fn broker(day: i64, sequence: u64, close: &str, received: i64) -> External {
    let price = data::price(close);
    let header = Header::new(
        acme(),
        BROKER,
        Timestamp::from_unix_nanos(at(day, CLOSE)),
        Timestamp::from_unix_nanos(received),
    );
    let open = Timestamp::from_unix_nanos(at(day, 14 * HOUR));
    let bar = Bar::new(
        header,
        open,
        price,
        price,
        price,
        price,
        Size::from_decimal(data::decimal("1")).unwrap(),
    );
    let observation = Observation {
        value: Value::Bar(bar, BarInterval(1)),
        revision: 1,
        generation: 1,
        sequence,
    };
    External::new(BROKER, None, Input::Market(MarketData::Observation(observation))).unwrap()
}

async fn turns(runner: &mut Subject) -> Vec<DurableTurn<u32>> {
    let mut bytes = vec![0; 1024 * 1024];
    let mut frames = [Frame::default(); 64];
    let page = runner
        .journal_mut()
        .read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)
        .await
        .unwrap();
    let mut scratch = vec![0; TURN_BYTES];
    let mut used = 0;
    frames[..page.turns]
        .iter()
        .map(|frame| {
            let document = &bytes[used..used + frame.len];
            used += frame.len;
            decode_turn(codec(), document, &mut scratch).unwrap()
        })
        .collect()
}

/// Each finding's reason, expected close and the two values compared.
fn findings(turns: &[DurableTurn<u32>]) -> Vec<(u16, i64, [Option<String>; 2])> {
    turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|record| match record.payload() {
            OutputData::Fact(Fact::Finding(finding)) => Some(finding),
            OutputData::Fact(_)
            | OutputData::Command(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .map(|finding| {
            let compared = finding.comparison.unwrap();
            (
                finding.reason.unwrap(),
                compared.close_time.unix_nanos(),
                finding
                    .observed
                    .map(|value| value.map(|value| value.normalize().to_string())),
            )
        })
        .collect()
}

fn reference(runner: &Subject) -> Result<money::Price, Unusable> {
    let now = runner
        .node()
        .read(|state| state.get().views().kernel.get().last_now);
    runner
        .node()
        .read(|state| state.get().views().data.get().reference(&acme(), now))
}

#[tokio::test]
async fn a_divergence_and_a_missing_close_are_found_again_by_replay() {
    // The file has the first day, far from the broker, and nothing of the second.
    let mut closes = Run::new(
        "instrument,date,close\nACME,2026-01-05,101\n",
        at(0, CLOSE + HOUR / 2),
    );
    let clock = closes.clock.clone();
    let mut live = runner(clock.clone());
    settle(&mut live, []).await;

    let close = closes.next().await;
    settle(&mut live, [broker(0, 1, "100", clock.now().unix_nanos()), close]).await;
    clock.set(at(1, CLOSE + HOUR / 2));
    settle(&mut live, [broker(1, 2, "100", clock.now().unix_nanos())]).await;
    closes.assert_quiet().await;
    // Past the comparison's grace for the second day.
    clock.set(at(2, HOUR / 2));
    settle(&mut live, []).await;

    // The reference stayed the broker's.
    assert_eq!(reference(&live), Ok(data::price("100")));
    let history = turns(&mut live).await;
    let value = |text: &str| Some(text.to_owned());
    assert_eq!(
        findings(&history),
        [
            (SOURCE_DIVERGENCE, at(0, CLOSE), [value("100"), value("101")]),
            (SOURCE_MISSING, at(1, CLOSE), [value("100"), None]),
        ]
    );

    // Replay compares every output of every turn, the findings among them.
    let mut replay = Replay::try_new(node(), Wiring, &manifest(), &manifest(), OWN).unwrap();
    for turn in &history {
        replay.turn(turn).unwrap();
    }
}

/// The calendar the barrier asks for a phase: the test account's venue takes orders for ACME
/// through the first day.
fn trading() -> Calendar {
    let day = data::span(at(0, 0), at(1, 0));
    let listing = Listing {
        venue: VenueId::new(controls::account().venue().as_str()).unwrap(),
        instrument: acme(),
        session: PHASE.session,
    };
    let sessions = vec![SessionIntervals {
        id: PHASE.session,
        intervals: vec![day],
    }];
    Calendar::new(1, day, sessions, vec![listing])
        .unwrap()
        .with_phases(vec![PhaseIntervals {
            id: PHASE,
            execution: day,
            entry: day,
            cut_off: day.end,
        }])
        .unwrap()
}

const PHASE: PhaseId = PhaseId {
    session: SessionId::new(1),
    occurrence: 1,
    phase: ExecutionPhase::Continuous,
};

/// What each consumer of a reference price makes of the node's data state: the controls barrier,
/// risk pricing a sale of ACME at `limit`, and risk valuing a holding of 100 ACME to admit a
/// purchase of OTHER.
fn consumers(runner: &Subject, limit: &str) -> (Result<(), DecisionCode>, [Result<(), Denial>; 2]) {
    let now = runner
        .node()
        .read(|state| state.get().views().kernel.get().last_now);
    runner.node().read(|state| {
        let views = state.get().views();
        let data = views.data.get();
        let calendar = trading();
        let market = Market {
            calendar: &calendar,
            data,
        };
        let barrier = controls::running(2)
            .permission(&controls::owner("ACME"), PHASE, market, now)
            .map(drop)
            .map_err(|refused| refused.evidence.decision);

        let usd = Currency::new("USD", 2).unwrap();
        let other = InstrumentId::new("OTHER").unwrap();
        let mark = |instrument, reference| Mark {
            instrument,
            currency: usd,
            revision: 1,
            reference,
            closed: false,
        };
        // As a node builds its marks: from the data state's reference and nothing else.
        let marks = [
            mark(acme(), data.reference(&acme(), now).ok()),
            mark(other, Some(self::data::price("50"))),
        ];
        let mut book = Book::new(
            controls::account(),
            BookLimits {
                positions: 2,
                lots_per_position: 1,
                currencies: 1,
                accounting_identities: 1,
                waiting_fees: 1,
            },
            vec![Balance::new(self::data::decimal("1000000"), usd)],
        )
        .unwrap();
        book.restore(
            [Balance::new(self::data::decimal("1000000"), usd)],
            [RestoredPosition {
                instrument: acme(),
                quantity: self::data::decimal("100"),
                realized: Balance::new(self::data::decimal("0"), usd),
                filled: false,
                lots: [(self::data::decimal("100"), self::data::price("90"), None)],
            }],
            RestoredAccounting {
                fees: [],
                movements: [],
                conversions: [],
                fee_totals: [],
                movement_totals: [],
                adoptions: [],
            },
        )
        .unwrap();
        // The collar and the exposure cap are met at the broker's 100, not at the file's 101.
        let mut policy = controls::policy(1);
        policy.collar_distance = self::data::price("0.5");
        policy.max_exposure.notional = CurrencyCaps(vec![(
            usd,
            Notional::from_decimal(self::data::decimal("10500")).unwrap(),
        )]);
        let config = RiskConfig {
            reservations: NonZeroUsize::new(2).unwrap(),
            positions: NonZeroUsize::new(2).unwrap(),
            windows: vec![WindowConfig {
                scope: RiskScope::Node,
                retention: Duration::from_secs(100),
                entries: NonZeroUsize::new(4).unwrap(),
            }],
        };
        let policies = Policies::new(1, vec![policy], &config).unwrap();
        let spec = InstrumentSpec::new(
            self::data::decimal("0.01"),
            self::data::decimal("1"),
            self::data::decimal("0"),
            usd,
            PriceSign::Positive,
        )
        .unwrap();
        let risk = [(acme(), OrderSide::Sell, limit), (other, OrderSide::Buy, "50")].map(
            |(instrument, side, limit)| {
                let view = View {
                    now,
                    spec,
                    spec_revision: 1,
                    marks: &marks,
                    books: &[&book],
                };
                let proposal = Proposal {
                    client_order_id: ClientOrderId::new("order-1").unwrap(),
                    account: controls::account(),
                    instrument,
                    side,
                    quantity: Quantity::from_decimal(self::data::decimal("10")).unwrap(),
                    limit: self::data::price(limit),
                    phase: PHASE,
                    deadline: Timestamp::from_unix_nanos(at(1, 0)),
                };
                RiskState::try_new(&config)
                    .unwrap()
                    .admit(&policies, &view, controls::ME, &proposal)
                    .map(drop)
            },
        );
        (barrier, risk)
    })
}

#[tokio::test]
async fn a_close_alone_is_never_a_reference_price() {
    let mut closes = Run::new(
        "instrument,date,close\nACME,2026-01-05,101\n",
        at(0, CLOSE + HOUR / 2),
    );
    let clock = closes.clock.clone();
    let mut live = runner(clock.clone());
    settle(&mut live, []).await;
    let close = closes.next().await;
    settle(&mut live, [close]).await;

    // Only the file has a bar. There is no reference, so each consumer refuses it, at the
    // file's own price too.
    assert_eq!(reference(&live), Err(Unusable::NoObservation));
    let unavailable = |unmarked| {
        Err(Denial::Rule(RuleRefusal {
            check: Check::ReferenceUnavailable,
            rule: None,
            scope: None,
            measurement: None,
            unmarked,
        }))
    };
    let (barrier, [pricing, valuation]) = consumers(&live, "101");
    assert_eq!(barrier, Err(DecisionCode::DataUnusable));
    assert_eq!(pricing, unavailable(None));
    assert!(
        matches!(
            valuation,
            Err(Denial::Rule(RuleRefusal {
                check: Check::ReferenceUnavailable,
                unmarked: Some(instrument),
                ..
            })) if instrument == acme()
        ),
        "{valuation:?}"
    );

    // With the broker's bar the same consumers accept, at its price and not the file's.
    settle(&mut live, [broker(0, 1, "100", clock.now().unix_nanos())]).await;
    assert_eq!(consumers(&live, "100"), (Ok(()), [Ok(()), Ok(())]));

    clock.set(at(1, HOUR / 2));
    settle(&mut live, []).await;
    assert_eq!(reference(&live), Ok(data::price("100")));
}

#[tokio::test]
async fn a_missing_broker_bar_is_found_and_the_file_does_not_replace_it() {
    let mut closes = Run::new(
        "instrument,date,close\nACME,2026-01-05,101\n",
        at(0, CLOSE + HOUR / 2),
    );
    let clock = closes.clock.clone();
    let mut live = runner(clock.clone());
    settle(&mut live, []).await;
    let close = closes.next().await;
    settle(&mut live, [close]).await;
    clock.set(at(1, HOUR / 2));
    settle(&mut live, []).await;

    assert_eq!(reference(&live), Err(Unusable::NoObservation));
    assert_eq!(
        findings(&turns(&mut live).await),
        [(SOURCE_MISSING, at(0, CLOSE), [None, Some("101".to_owned())])]
    );
}
