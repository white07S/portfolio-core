//! A node that only counts, the in-memory journal with an inbox beside it, and the facts
//! settings of a made-up connector.

#![allow(dead_code, reason = "each test uses its own part")]
#![allow(clippy::unwrap_used, reason = "a test helper fails by panicking")]

use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::time::Duration;

use cache::{Read, Write};
use clock::{Clock, Timestamp};
use contracts::{
    AccountId, ClientOrderId, CommandId, Envelope, Event, EventId, ExecutionId, OrderAcknowledged,
    OrderFilled, OrderSide, Source, Subject, VenueId,
};
use facts_nats::{Publisher, Settings};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use inbox::{Delivery, InboxStore, Lookup, Parked, Poison, PoisonHandler, PoisonReason, ReceiptRef};
use instruments::{InstrumentSpec, PriceSign};
use journal::{
    Append, Appended, BuildId, Capacity, Codec, Destination, Frame, Journal, Limits, Manifest, ManifestData,
    ManifestId, MemoryStore, Page, RecordSeq, SourceKey, StoreError, StreamId, TurnId,
};
use money::Currency;
use node::*;
use node_runtime::{Config, Release, Runner};
use orders::{Admission, Applied, Booking, ExecutionLedger, FillBook, Order, PlaceOrder};
use rust_decimal::Decimal;
use serde::Serialize;

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
pub(crate) const A: SourceTag = SourceTag::new(7);
pub(crate) const B: SourceTag = SourceTag::new(8);

pub(crate) fn settings() -> Settings {
    let publisher = |name: &str, subject: &str, source_tag| Publisher {
        name: name.to_owned(),
        subject: subject.to_owned(),
        source_tag,
    };
    Settings {
        urls: vec!["nats://127.0.0.1:4222".to_owned()],
        stream: "FACTS".to_owned(),
        consumer: "node".to_owned(),
        publishers: vec![
            publisher("connector-a", "facts.a", 7),
            publisher("connector-b", "facts.b", 8),
        ],
        unknown_source_tag: 0,
        max_deliveries: 3,
        ack_wait: 500,
        user: None,
        secret_file: None,
    }
}

/// The bytes of one event about the order `order`, as the publisher named `source` writes them.
fn encoded(id: &str, source: &str, event: Event) -> Vec<u8> {
    Envelope {
        id: EventId::new(id).unwrap(),
        occurred_at_ms: 1_700_000_000_000,
        source: Source::new(source).unwrap(),
        subject: Subject::new("orders.ACC-0001").unwrap(),
        event,
    }
    .encode()
    .unwrap()
    .into_bytes()
}

/// An acknowledged order whose id is also the event's.
pub(crate) fn envelope(id: &str, source: &str) -> Vec<u8> {
    let client_order_id = ClientOrderId::new(id).unwrap();
    encoded(
        id,
        source,
        Event::OrderAcknowledged(OrderAcknowledged {
            venue: VenueId::new("example-venue").unwrap(),
            account: AccountId::new("ACC-0001").unwrap(),
            client_order_id,
        }),
    )
}

/// One fill of all of the order that [`placed`] places.
pub(crate) fn filled(order: &str, source: &str) -> Vec<u8> {
    let event = Event::OrderFilled(OrderFilled {
        venue: VenueId::new("example-venue").unwrap(),
        account: AccountId::new("ACC-0001").unwrap(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        side: OrderSide::Buy,
        currency: "USD".to_owned(),
        client_order_id: ClientOrderId::new(order).unwrap(),
        execution_id: ExecutionId::new("exec-1").unwrap(),
        quantity: "10".to_owned(),
        price: "25.00".to_owned(),
        executed_at_ns: 50,
    });
    encoded("fill-1", source, event)
}

fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        Decimal::new(1, 2),
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap()
}

fn scope() -> orders::Scope {
    orders::Scope::new("example-venue", "ACC-0001").unwrap()
}

/// A buy of ten, sent and not yet answered.
pub(crate) fn placed(order: &str) -> Order {
    Order::new(&PlaceOrder::new(
        CommandId::new("command-1").unwrap(),
        ClientOrderId::new(order).unwrap(),
        scope(),
        InstrumentId::new("EXAMPLE").unwrap(),
        OrderSide::Buy,
        spec().quantity(Decimal::new(10, 0)).unwrap(),
        None,
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        1_000,
    ))
}

/// A program's translation, of the events these tests publish.
pub(crate) fn translate(_: SourceTag, envelope: &Envelope) -> Result<Input, PoisonReason> {
    match &envelope.event {
        Event::OrderAcknowledged(acknowledged) => Ok(Input::Venue(VenueFact::Order {
            scope: scope(),
            client_order_id: acknowledged.client_order_id,
            event: orders::OrderEvent::Acknowledged,
        })),
        event @ Event::OrderFilled(_) => {
            let (client_order_id, fill) =
                orders::Fill::from_event(event).map_err(|_| PoisonReason::Undecodable)?;
            Ok(Input::Venue(VenueFact::Execution(orders::Execution {
                scope: scope(),
                instrument: InstrumentId::new("EXAMPLE").unwrap(),
                client_order_id,
                side: OrderSide::Buy,
                fill,
                currency: Currency::new("USD", 2).unwrap(),
            })))
        }
        _ => Err(PoisonReason::UnknownType),
    }
}

/// The inbox beside the in-memory journal: a receipt is held until a turn carries its key.
#[derive(Default)]
pub(crate) struct Shelf {
    /// Parked inputs and whether each is resolved.
    pub(crate) parked: Vec<(Parked, bool)>,
    held: Vec<(Source, EventId, u16, SourceKey, Vec<u8>)>,
}

pub(crate) struct Store {
    inner: MemoryStore,
    pub(crate) inbox: Shelf,
}

impl Journal for Store {
    async fn manifest(&mut self, out: &mut [u8]) -> Result<usize, StoreError> {
        self.inner.manifest(out).await
    }
    async fn append<I, O>(&mut self, append: Append<'_, I, O>) -> Result<Appended, StoreError>
    where
        I: Serialize + Sync,
        O: Serialize + Sync,
    {
        self.inner.append(append).await
    }
    async fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, StoreError> {
        self.inner.read(after, bytes, frames).await
    }
}

impl PoisonHandler for Store {
    type Error = StoreError;
    async fn park(&mut self, poison: Poison<'_>) -> Result<(), StoreError> {
        let parked = Parked {
            source: poison.delivery.source.clone(),
            delivery_id: poison.delivery.delivery_id.clone(),
            payload: poison.delivery.payload.to_vec(),
            reason: poison.reason,
        };
        if !self.inbox.parked.iter().any(|(other, _)| *other == parked) {
            self.inbox.parked.push((parked, false));
        }
        Ok(())
    }
    async fn alert(&mut self, poison: Poison<'_>) -> Result<(), StoreError> {
        for (parked, resolved) in &mut self.inbox.parked {
            if parked.delivery_id == *poison.delivery.delivery_id && parked.payload == poison.delivery.payload
            {
                *resolved = true;
            }
        }
        Ok(())
    }
}

impl InboxStore for Store {
    type Key = SourceKey;
    type Original = (TurnId, RecordSeq);

    fn hold(
        &mut self,
        source_tag: u16,
        reference: ReceiptRef,
        delivery: Delivery<'_>,
    ) -> Result<SourceKey, StoreError> {
        // The stream sequence is enough to tell this test's references apart.
        let sequence = u64::from_be_bytes(reference.0[..8].try_into().unwrap());
        let key = SourceKey::new(&sequence.to_string()).unwrap();
        self.inbox.held.push((
            delivery.source.clone(),
            delivery.delivery_id.clone(),
            source_tag,
            key,
            delivery.payload.to_vec(),
        ));
        Ok(key)
    }

    async fn lookup(
        &mut self,
        source_tag: u16,
        delivery: Delivery<'_>,
    ) -> Result<Lookup<Self::Original>, StoreError> {
        let turns = turns(self).await;
        let recorded = self
            .inbox
            .held
            .iter()
            .find_map(|(source, id, tag, key, payload)| {
                let turn = turns.iter().find(|turn| {
                    source == delivery.source
                        && id == delivery.delivery_id
                        && *tag == source_tag
                        && turn.input().source().get() == source_tag
                        && turn.input().source_key() == Some(*key)
                })?;
                Some((payload, (turn.input().turn_id(), turn.footer().end)))
            });
        Ok(match recorded {
            None => Lookup::New,
            Some((payload, original)) if payload == delivery.payload => Lookup::Duplicate(original),
            Some(_) => Lookup::Conflict,
        })
    }

    async fn resolved(&mut self, delivery: Delivery<'_>) -> Result<bool, StoreError> {
        Ok(self.inbox.parked.iter().any(|(parked, resolved)| {
            *resolved && parked.delivery_id == *delivery.delivery_id && parked.payload == delivery.payload
        }))
    }

    async fn unresolved(&mut self) -> Result<Option<Parked>, StoreError> {
        Ok(self
            .inbox
            .parked
            .iter()
            .find(|(_, resolved)| !resolved)
            .map(|(parked, _)| parked.clone()))
    }
}

/// The committed turns.
pub(crate) async fn turns(store: &mut Store) -> Vec<DurableTurn<u32>> {
    let codec = Codec::new(limits());
    let mut bytes = vec![0; 256 * 1024];
    let mut frames = [Frame::default(); 32];
    let page = store
        .inner
        .read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)
        .await
        .unwrap();
    let mut rest = bytes.as_slice();
    let mut scratch = vec![0; codec.limits().turn_bytes()];
    frames
        .iter()
        .take(page.turns)
        .map(|frame| {
            let (document, after) = rest.split_at(frame.len);
            rest = after;
            decode_turn(codec, document, &mut scratch).unwrap()
        })
        .collect()
}

pub(crate) struct Count(u32);
impl cache::State for Count {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self(0))
    }
    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}
impl ControlsState for Count {
    fn apply_fault_hold(&mut self, code: Code, _: Timestamp) -> HoldChange {
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        None
    }
}
impl Persist for Count {
    type Data = u32;
    fn empty_data(&self) -> u32 {
        0
    }
    fn save(&self, data: &mut u32) {
        *data = self.0;
    }
    fn restore(&mut self, data: &u32) -> Result<(), StateRefused> {
        self.0 = *data;
        Ok(())
    }
}

pub(crate) struct Test;
impl Chain for Test {
    type Intent = ();
    type Passed = ();
    type Cleared = ();
    type Command = ();
    fn is_cancel((): &()) -> bool {
        false
    }
    fn command_id((): &()) -> CommandId {
        CommandId::new("command-1").unwrap()
    }
}
impl Partitions for Test {
    type Data = Count;
    type Strategy = Count;
    type Risk = Count;
    type Controls = Count;
    type Execution = Count;
    type Portfolio = Count;
}
impl Durable for Test {
    type CommandData = u32;
    fn command_data((): &()) -> u32 {
        0
    }
}

/// An order as execution holds it, and what the order rules did with each fact.
pub(crate) struct Held {
    pub(crate) order: Order,
    pub(crate) applied: Vec<Applied>,
    ledger: ExecutionLedger,
}

impl Held {
    pub(crate) fn new(order: Order) -> Self {
        Self {
            order,
            applied: Vec::new(),
            ledger: ExecutionLedger::new(8, Duration::from_secs(1)).unwrap(),
        }
    }

    /// Apply a venue fact by the rules of [`orders`].
    fn apply(&mut self, fact: &VenueFact, now: Timestamp) {
        let applied = match fact {
            VenueFact::Order { event, .. } => self.order.apply(event.clone()),
            VenueFact::Execution(execution) => match self.ledger.admit(execution.clone(), now).unwrap() {
                Admission::New(new) => new.apply(&mut self.order, &mut AnyBook).unwrap(),
                Admission::Duplicate => Applied::Duplicate,
            },
            other => panic!("not a fact about an order: {other:?}"),
        };
        self.applied.push(applied);
    }
}

/// A portfolio that books every fill.
struct AnyBook;
impl FillBook for AnyBook {
    type Error = std::convert::Infallible;
    fn book(&mut self, _: Booking<'_>) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Engines that ask for nothing. Given an order, execution applies the venue's facts to it.
#[derive(Default)]
pub(crate) struct Idle(Option<Rc<RefCell<Held>>>);
#[rustfmt::skip]
impl Engines<Test> for Idle {
    fn execution(&mut self, received: &ReceivedInput, event: node::Event<'_>, _: Write<'_, Count>,
        _: ExecutionViews<'_, Test>, _: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        if let (Some(held), node::Event::Input(Input::Venue(fact))) = (&self.0, event) {
            held.borrow_mut().apply(fact, received.now);
        }
        Ok(())
    }
    fn check(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn clear(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn place(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn apply_hold(&mut self, _: &ReceivedInput, _: HoldRequest, _: Write<'_, Count>,
        _: ControlsViews<'_, Test>, _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn permit(&mut self, _: &ReceivedInput, (): &(), _: Read<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

pub(crate) struct Wall;
impl Clock for Wall {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(100)
    }
}

pub(crate) struct Released;
impl Release<u32> for Released {
    fn destination(&self, _: &OutputData<u32>) -> Option<Destination> {
        None
    }
    fn release(&mut self, _: &DurableTurn<u32>) {}
}

pub(crate) type Live = Runner<Test, Idle, Store, Wall, Released>;

const OUTPUTS: usize = 4;

fn limits() -> Limits {
    Limits::new(OUTPUTS, 1024, 4096).unwrap()
}

fn node() -> Node<Test> {
    let mut subscriptions = Subscriptions::new();
    subscriptions
        .subscribe(Tag::VenueInput, Engine::Execution)
        .unwrap();
    Node::try_new(NodeConfig {
        messages: 8,
        outputs: OUTPUTS,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 2,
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

fn runner_on(node: Node<Test>, engines: Idle, store: Store) -> Live {
    Runner::try_new(
        node,
        engines,
        store,
        Wall,
        Released,
        Config {
            stream: STREAM,
            manifest: MANIFEST,
            source: SourceTag::new(0),
            limits: limits(),
            ingress: NonZeroUsize::new(2).unwrap(),
        },
    )
    .unwrap()
}

/// A runner on an empty journal. Its first turn is `Start`.
pub(crate) fn runner() -> Live {
    with_engines(Idle::default())
}

/// [`runner`], whose execution engine applies the venue's facts to `held`.
pub(crate) fn runner_holding(held: &Rc<RefCell<Held>>) -> Live {
    with_engines(Idle(Some(Rc::clone(held))))
}

fn with_engines(engines: Idle) -> Live {
    let id = BuildId::new("example").unwrap();
    let manifest: Manifest<u32, (), (), (), ()> = Manifest::new(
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
    );
    let capacity = Capacity {
        turns: 32,
        bytes: 256 * 1024,
        obligations: 64,
    };
    let inner = MemoryStore::new(Codec::new(limits()), &manifest, capacity).unwrap();
    runner_on(
        node(),
        engines,
        Store {
            inner,
            inbox: Shelf::default(),
        },
    )
}
