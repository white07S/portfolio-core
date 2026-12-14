//! Venue facts and signed messages through the private driver, over a broker in memory, while
//! the data-only entry points refuse the full profile.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::wildcard_enum_match_arm,
    reason = "a test fails by panicking and shares its broker with the node"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use clock::Timestamp;
use connector_client::fake::FakeConnector;
use contracts::{
    ApprovalDecided, ApprovalScope, Envelope, Event, EventId, GatewayLoginChanged, HoldReason, HoldSource,
    LoginState, OperatorCommand, OperatorCommanded, OperatorScope, OrderFee, OrderFilled, OrderSide,
    SequenceNumbers, SessionLogon, Source, Subject,
};
use controls_engine::ApprovalStatus;
use facts_nats::Received;
use ids::{
    AccountId, ClientOrderId, CommandId, EvidenceId, ExecutionId, FeeId, InstrumentId, SessionId,
    StrategyTag, VenueId,
};
use inbox::PoisonHandler;
use money::{Currency, Price, Quantity};
use node::{
    CommandData, DecisionCode, DurableTurn, Fact, HoldChange, LifecycleInput, MarketData, OperatorRefusal,
    OutputData, ReconciliationResult as OrdersResult, ReconciliationRow, decode_turn,
};
use node_runtime::{Acknowledgement, Dispatched};
use orders::{ExecutionPhase, PhaseId, Status};
use portfolio::{Balance, ReportedPosition};
use portfolio_engine::ReportResult as BooksResult;
use risk_engine::{Check, RiskScope};
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::Row;
use strategy_engine::{
    Context as StrategyContext, Emitter, Event as StrategyEvent, Output, Proposal, StrategyFault,
};

use self::jetstream::{Jet, Tapped, settle};
use self::shadow::{nothing_written, returned, writable};
use super::publication::{bar, bar_at};
use super::*;
use crate::Implementation;

#[path = "controls.rs"]
mod controls;
#[path = "dispatch.rs"]
mod dispatch;
#[path = "endpoints.rs"]
mod endpoints;
#[path = "files.rs"]
mod files;
#[path = "facts_jetstream.rs"]
mod jetstream;
#[path = "liveness.rs"]
mod liveness;
#[path = "opening.rs"]
mod opening;
#[path = "operator.rs"]
mod operator;
#[path = "queries.rs"]
mod queries;
#[path = "risk.rs"]
mod risk;
#[path = "runtime.rs"]
mod runtime;
#[path = "shadow.rs"]
mod shadow;
#[path = "startup.rs"]
mod startup;

/// How long a test waits for what it asked the node or a service to do.
const LIMIT: Duration = Duration::from_secs(60);

const CONNECTOR: u16 = 20;
const MOVEMENTS: u16 = 5;
const OPERATORS: u16 = 21;
const APPROVALS: u16 = 22;
const UNKNOWN: u16 = 0;
const ADOPTIONS: u16 = 6;
// In the second session, after the first bar's close.
const NOW: i64 = 120_000_000_000_000;

/// Buys ten, one second after the first bar it sees.
pub(super) struct BuyOnce;

impl Strategy for BuyOnce {
    fn on_event<O: Output>(
        &self,
        context: &StrategyContext<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        if matches!(context.event, StrategyEvent::Observation(_)) {
            let at = context.now.unix_nanos() + 1_000_000_000;
            out.schedule_timer(0, Timestamp::from_unix_nanos(at))?;
        }
        if matches!(context.event, StrategyEvent::Timer { .. }) && std::mem::replace(&mut state[0], 1) == 0 {
            out.place(Proposal {
                client_order_id: ClientOrderId::new("order-1").unwrap(),
                account: orders::Scope::new("XNAS", "main").unwrap(),
                instrument: InstrumentId::new("ACME").unwrap(),
                side: OrderSide::Buy,
                quantity: Quantity::from_decimal(Decimal::from(10)).unwrap(),
                limit: Price::from_decimal(Decimal::from(10)).unwrap(),
                phase: PhaseId {
                    session: SessionId::new(1),
                    occurrence: 2,
                    phase: ExecutionPhase::Continuous,
                },
                deadline: Timestamp::from_unix_nanos(NOW + 3_000_000_000_000),
            })?;
        }
        Ok(())
    }
}

type Full<B = Memory> = Driver<BuyOnce, B>;

/// What carries the publishers' deliveries to the node.
trait Wire {
    type Broker: Broker<Error: std::fmt::Debug>;

    /// Put this carrier's settings into the document of the node named `name`.
    async fn join(&mut self, _document: &mut Value, _name: &str) {}

    async fn publish(&self, subject: &'static str, payload: Vec<u8>);

    /// Publish one delivery and run the node until it has acknowledged it.
    async fn deliver(&self, driver: &mut Full<Self::Broker>, subject: &'static str, payload: Vec<u8>);

    /// Publish one delivery and run the one turn that admits it, without its dispatch.
    async fn admit<S: Strategy>(
        &self,
        driver: &mut Driver<S, Self::Broker>,
        subject: &'static str,
        payload: Vec<u8>,
    );
}

#[derive(Debug, Clone)]
struct Message {
    sequence: u64,
    subject: &'static str,
    payload: Vec<u8>,
    delivered: u64,
}

/// What the broker holds, kept across the nodes that read it.
#[derive(Default)]
struct Stream {
    pending: VecDeque<Message>,
    outstanding: Option<Message>,
    published: u64,
    acknowledged: Vec<u64>,
    /// Acknowledgements still to fail. Each gives the message again.
    refused: u32,
    /// No acknowledgement comes back.
    held: bool,
    lost: u32,
    ended: bool,
}

impl Stream {
    fn push(&mut self, subject: &'static str, payload: Vec<u8>) {
        self.published += 1;
        self.pending.push_back(Message {
            sequence: self.published,
            subject,
            payload,
            delivered: 0,
        });
    }
}

/// One node's consumer: one delivery at a time, in stream order.
pub(super) struct Memory {
    stream: Arc<Mutex<Stream>>,
    /// Reads the database as each acknowledgement arrives.
    observer: Option<Observer>,
}

struct Observer {
    db: PgConnection,
    /// Committed turns and unresolved parked inputs at each acknowledgement.
    seen: Arc<Mutex<Vec<(i64, i64)>>>,
}

#[derive(Debug)]
pub(super) struct Refused;

impl Broker for Memory {
    type Handle = u64;
    type Error = Refused;

    fn poll_delivery(&mut self, _: &mut Context<'_>) -> Poll<Received<u64>> {
        let mut stream = self.stream.lock().unwrap();
        if stream.outstanding.is_some() {
            return Poll::Pending;
        }
        let Some(mut message) = stream.pending.pop_front() else {
            return Poll::Pending;
        };
        message.delivered += 1;
        let received = Received {
            subject: message.subject.to_owned(),
            payload: message.payload.clone(),
            sequence: message.sequence,
            published_ns: message.sequence,
            delivered: message.delivered,
            handle: message.sequence,
        };
        stream.outstanding = Some(message);
        Poll::Ready(received)
    }

    fn poll_lost(&mut self, _: &mut Context<'_>) -> Poll<()> {
        let mut stream = self.stream.lock().unwrap();
        if stream.lost == 0 {
            return Poll::Pending;
        }
        stream.lost -= 1;
        Poll::Ready(())
    }

    fn has_ended(&self) -> bool {
        self.stream.lock().unwrap().ended
    }

    fn acknowledge(&mut self, handle: u64) -> impl Future<Output = Result<(), Refused>> {
        let mut stream = self.stream.lock().unwrap();
        let message = stream.outstanding.take().unwrap();
        assert_eq!(message.sequence, handle);
        let result = if stream.refused > 0 {
            stream.refused -= 1;
            stream.pending.push_front(message);
            Err(Refused)
        } else {
            stream.acknowledged.push(handle);
            Ok(())
        };
        let held = stream.held;
        drop(stream);
        let observer = self.observer.as_mut();
        async move {
            if held {
                std::future::pending::<()>().await;
            }
            if let Some(observer) = observer {
                let row = sqlx::query(
                    "SELECT (SELECT count(*) FROM journal_turn), \
                     (SELECT count(*) FROM inbox_poison WHERE alerted_at IS NULL)",
                )
                .fetch_one(&mut observer.db)
                .await
                .unwrap();
                observer.seen.lock().unwrap().push((row.get(0), row.get(1)));
            }
            result
        }
    }
}

impl Wire for Arc<Mutex<Stream>> {
    type Broker = Memory;

    async fn publish(&self, subject: &'static str, payload: Vec<u8>) {
        self.lock().unwrap().push(subject, payload);
    }

    async fn deliver(&self, driver: &mut Full, subject: &'static str, payload: Vec<u8>) {
        self.publish(subject, payload).await;
        run(driver, &mut Sources::default()).await;
    }

    async fn admit<S: Strategy>(
        &self,
        driver: &mut Driver<S, Memory>,
        subject: &'static str,
        payload: Vec<u8>,
    ) {
        self.publish(subject, payload).await;
        let bridge = driver.inbound.as_mut().unwrap();
        bridge
            .turn_with(&mut driver.runner, &mut Sources::default())
            .await
            .unwrap();
    }
}

struct Node<W = Arc<Mutex<Stream>>> {
    db: Database,
    secrets: tempfile::TempDir,
    document: Value,
    stream: W,
    clock: Arc<Manual>,
}

impl Node {
    async fn new() -> Self {
        Self::on(Arc::default()).await
    }

    fn publish(&self, subject: &'static str, payload: Vec<u8>) {
        self.stream.lock().unwrap().push(subject, payload);
    }

    async fn start(&self) -> Full {
        self.start_observed(None).await
    }

    /// Restore a node on the stream, with a new consumer that gets again what is outstanding.
    async fn start_observed(&self, observer: Option<Observer>) -> Full {
        {
            let mut stream = self.stream.lock().unwrap();
            if let Some(message) = stream.outstanding.take() {
                stream.pending.push_front(message);
            }
            (stream.lost, stream.ended) = (0, false);
        }
        let memory = Memory {
            stream: self.stream.clone(),
            observer,
        };
        self.restore(memory).await
    }

    fn acknowledged(&self) -> Vec<u64> {
        self.stream.lock().unwrap().acknowledged.clone()
    }

    async fn trading(&self) -> Full {
        let driver = self.start().await;
        self.trading_on(driver).await
    }
}

impl<W: Wire> Node<W> {
    async fn on(mut stream: W) -> Self {
        let (db, secrets, data) = data_only().await;
        let mut document = full_profile(&data, secrets.path());
        stream.join(&mut document, &db.schema).await;
        Self {
            db,
            secrets,
            document,
            stream,
            clock: Arc::new(Manual(AtomicI64::new(NOW))),
        }
    }

    /// Add an adoptions file of these rows to the document, or replace the one it has.
    fn adoptions(&mut self, rows: &str) {
        let path = self.secrets.path().join("adoptions.csv");
        fs::write(&path, format!("evidence,instrument,quantity,cost,owner\n{rows}")).unwrap();
        self.document["adoptions"] = json!({
            "path": path, "source_tag": ADOPTIONS, "venue": "XNAS", "account": "main", "max_rows": 10
        });
        self.document["portfolio"]["books"][0]["accounting_sources"] = json!([
            {"source": CONNECTOR, "kinds": ["fee"]},
            {"source": ADOPTIONS, "kinds": ["adoption"]}
        ]);
    }

    /// The document's configuration. Without phases of its own it takes orders in every bar.
    fn config(&self) -> Config {
        let mut config = load(&self.document);
        if self.document["node"]["calendars"][0]["schedules"][0]["phases"].is_null() {
            config.add_continuous_phases();
        }
        config
    }

    async fn restore<B: Broker>(&self, broker: B) -> Full<B> {
        self.restore_with(broker, BuyOnce).await
    }

    /// Restore a node that runs `strategy` as its one registration.
    async fn restore_with<S: Strategy, B: Broker>(&self, broker: B, strategy: S) -> Driver<S, B> {
        let config = self.config();
        let writer = store::connect(&config).await.unwrap();
        let strategy = Implementation {
            tag: 1,
            implementation: "mean-reversion".into(),
            version: 1,
            state_schema_version: 1,
            strategy,
        };
        let clock = SharedClock(self.clock.clone());
        Driver::restore_on(writer, &config, clock, vec![strategy], Some(broker))
            .await
            .unwrap()
    }

    async fn observer(&self, seen: &Arc<Mutex<Vec<(i64, i64)>>>) -> Observer {
        let mut db = PgConnection::connect(self.db.url("writer").as_str())
            .await
            .unwrap();
        // Row security would hide the committed rows from any other writer session.
        db.execute("SET ROLE NONE").await.unwrap();
        Observer {
            db,
            seen: seen.clone(),
        }
    }

    /// A node with its strategy's order committed: reconciled, released by the operator and
    /// approved, each over the broker as the operator's and the approver's endpoints publish.
    ///
    /// The turn that commits the command is driven without its dispatch. Shadow delivery would
    /// record the order as never sent, and no venue could then fill it.
    async fn trading_on(&self, driver: Full<W::Broker>) -> Full<W::Broker> {
        let (mut driver, request) = self.awaiting_approval(driver).await;
        let decision = granted("approval-1", request, NOW + 60_000_000_000);
        self.stream.admit(&mut driver, "facts.approvals", decision).await;
        assert_eq!(order_status(&driver), Some(orders::Status::PendingNew));
        driver
    }

    /// The same node before the decision: its order waits for an approval.
    async fn awaiting_approval(&self, driver: Full<W::Broker>) -> (Full<W::Broker>, node::ApprovalFact) {
        let mut driver = self.released(driver, &[]).await;
        // The strategy's timer is due, and it orders.
        self.clock.0.store(NOW + 2_000_000_000, Ordering::SeqCst);
        run(&mut driver, &mut Sources::default()).await;
        let turns = journal(self, &mut driver).await;
        let request = turns
            .iter()
            .flat_map(|turn| turn.outputs())
            .find_map(|output| match output.payload() {
                OutputData::Fact(Fact::Approval(request)) => Some(*request),
                _ => None,
            })
            .expect("an approval request");
        (driver, request)
    }

    /// Sessions, a first bar and a reconciliation with a venue that reports the opening cash and
    /// `holdings`, then the operator's release of the start-up hold.
    async fn released(&self, driver: Full<W::Broker>, holdings: &[ReportedPosition]) -> Full<W::Broker> {
        let cash = Balance::new(Decimal::from(10_000), Currency::new("USD", 2).unwrap());
        let rows = std::iter::once(ReconciliationRow::Cash(cash))
            .chain(holdings.iter().cloned().map(ReconciliationRow::Position));
        self.released_on(driver, rows.collect()).await
    }

    /// The same with a venue that reports `rows`, whether the books agree with them or not.
    async fn released_on(
        &self,
        mut driver: Full<W::Broker>,
        rows: Vec<ReconciliationRow>,
    ) -> Full<W::Broker> {
        let scope = orders::Scope::new("XNAS", "main").unwrap();
        let account = contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new("main").unwrap(),
        };
        let observation = newest_bar(2);
        let mut sources = Sources::default();
        sources.sources.push(local(4, [session("XNAS")]));
        sources.sources.push(local(11, [session("audit-log")]));
        run(&mut driver, &mut sources).await;
        // The first bar. The strategy sets its timer and start-up may be released on the data.
        let mut sources = Sources::default();
        sources.sources.push(local(1, [observation]));
        run(&mut driver, &mut sources).await;
        // The reconciliation has to be later than the start-up hold.
        self.clock.0.store(NOW + 1_000_000, Ordering::SeqCst);
        // The connector's answer to the reconciliation the operator asks for.
        self.stream
            .deliver(
                &mut driver,
                "facts.operators",
                operator("report-1", OperatorCommand::Reconcile { scope: account }),
            )
            .await;
        let request_id = CommandId::new("report-1").unwrap();
        let cutoff = Timestamp::from_unix_nanos(NOW + 1_000_000);
        let answer = report_answer(request_id, scope, rows, cutoff, node::Completeness::ALL);
        let mut sources = Sources::default();
        sources.sources.push(answer);
        run(&mut driver, &mut sources).await;
        self.stream
            .deliver(
                &mut driver,
                "facts.operators",
                operator("release-1", release_of(HoldReason::Startup)),
            )
            .await;
        // The instrument is still held for the bar that was missed before the recovery.
        self.stream
            .deliver(
                &mut driver,
                "facts.operators",
                operator("release-2", release_missed_bar()),
            )
            .await;
        driver
    }

    /// Record how many turns the journal holds as each parked input is resolved.
    async fn observe_resolutions(&mut self) {
        let writer = self.db.writer();
        let observe = format!(
            "CREATE TABLE resolution (number serial, turns bigint NOT NULL);
             GRANT INSERT ON resolution TO {writer};
             GRANT USAGE ON SEQUENCE resolution_number_seq TO {writer};
             CREATE FUNCTION observe_resolution() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                 INSERT INTO resolution (turns) SELECT count(*) FROM journal_turn;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER observe_resolution AFTER UPDATE OF alerted_at ON inbox_poison
                 FOR EACH ROW EXECUTE FUNCTION observe_resolution();"
        );
        self.db.owner.execute(observe.as_str()).await.unwrap();
    }

    async fn resolutions(&mut self) -> Vec<i64> {
        sqlx::query_scalar("SELECT turns FROM resolution ORDER BY number")
            .fetch_all(&mut self.db.owner)
            .await
            .unwrap()
    }

    async fn count(&mut self, rows: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM {rows}"))
            .fetch_one(&mut self.db.owner)
            .await
            .unwrap()
    }
}

/// Half a second after the node starts.
const HALF_PAST: i64 = NOW + 500_000_000;

/// When the second session of the example's calendar ends.
const SECOND_CLOSE: i64 = 144_000_000_000_000;

/// Give the calendar one continuous phase from `open` to the second session's close, which cuts
/// off entry at `cut_off`.
fn one_phase(document: &mut Value, open: i64, cut_off: i64) {
    let session = json!({"start": open, "end": SECOND_CLOSE});
    document["node"]["calendars"][0]["schedules"][0]["phases"] = json!([{
        "occurrence": 2, "phase": "continuous",
        "execution": session, "entry": session, "cut_off": cut_off,
    }]);
}

/// Let the calendar's second bar close at [`HALF_PAST`], so that a strategy can be handed one more
/// bar while its node runs, and take orders from then on. The next bar starts there, and keeps the
/// date of its close: the data client's calendar takes one bar a date.
fn bar_closing_soon(document: &mut Value) {
    let bars = &mut document["node"]["calendars"][0]["schedules"][0]["bars"];
    bars[1]["end"] = json!(HALF_PAST);
    bars[2]["start"] = json!(HALF_PAST);
    one_phase(document, HALF_PAST, SECOND_CLOSE);
}

/// The newest closed bar, as the data client gives it after a recovery of this generation.
fn newest_bar(generation: u32) -> Input {
    Input::Market(MarketData::Recovery(newest_record(generation, "10.25")))
}

/// The record of the newest closed bar, which closed at `close`.
fn newest_record(generation: u32, close: &str) -> data_engine::Observation {
    bar_at(32_400_000_000_000, 57_600_000_000_000, NOW, generation, 1, close)
}

/// The connector's answer to the reconciliation `request_id`: its rows, then its end marker.
fn report_answer(
    request_id: CommandId,
    scope: orders::Scope,
    rows: Vec<ReconciliationRow>,
    cutoff: Timestamp,
    complete: node::Completeness,
) -> Box<Feed> {
    let count = u64::try_from(rows.len()).unwrap();
    let rows = rows.into_iter().map(|row| {
        Input::Venue(VenueFact::ReconciliationRow {
            request_id,
            scope,
            row,
        })
    });
    let end = Input::Venue(VenueFact::ReconciliationEnd {
        request_id,
        scope,
        rows: count,
        cutoff,
        complete,
    });
    let mut answer = Feed::new(12);
    answer.inputs = rows
        .chain([end])
        .map(|input| External::new(answer.tag, None, input).unwrap())
        .collect();
    Box::new(answer)
}

/// The decisions these turns record.
fn decisions<'a>(turns: impl IntoIterator<Item = &'a DurableTurn<CommandData>>) -> Vec<DecisionCode> {
    turns
        .into_iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(Fact::Evidence(evidence)) => Some(evidence.decision),
            _ => None,
        })
        .collect()
}

/// The commands this process gave its orders port.
fn given<S: Strategy, B: Broker>(driver: &mut Driver<S, B>) -> Vec<CommandId> {
    driver.runner.release_mut().port_mut().given.clone()
}

/// The operator's release of the kernel's hold on the node for `reason`.
fn release_of(reason: HoldReason) -> OperatorCommand {
    OperatorCommand::ReleaseHold {
        source: HoldSource::Kernel,
        scope: OperatorScope::Node,
        reason,
    }
}

fn halt_node() -> OperatorCommand {
    OperatorCommand::Halt {
        scope: OperatorScope::Node,
    }
}

/// No order waits for an approval: it is cleared in the turn of the callback that proposes it.
fn unapproved(document: &mut Value) {
    document["controls"]["approval_policy"] = json!([{"scope": {"scope": "node"}, "policy": "none"}]);
}

/// The operator's release of the halt it placed on the node.
fn release_halt() -> OperatorCommand {
    OperatorCommand::ReleaseHold {
        source: HoldSource::Controls,
        scope: OperatorScope::Node,
        reason: HoldReason::Operator,
    }
}

/// The holds these turns record as placed or released.
fn hold_changes<'a>(
    turns: impl IntoIterator<Item = &'a DurableTurn<CommandData>>,
) -> impl Iterator<Item = HoldChange> {
    turns
        .into_iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(Fact::Hold(change)) => Some(*change),
            _ => None,
        })
}

/// The operator's release of the hold for the bar that was missed before the first recovery.
fn release_missed_bar() -> OperatorCommand {
    OperatorCommand::ReleaseHold {
        source: HoldSource::Controls,
        scope: OperatorScope::Instrument(InstrumentId::new("ACME").unwrap()),
        reason: HoldReason::Finding {
            control: 4,
            number: Some(3),
        },
    }
}

/// The approver's grant of `request`, as its endpoint publishes it.
fn granted(id: &str, request: node::ApprovalFact, expires_at_ns: i64) -> Vec<u8> {
    decided(id, request, true, expires_at_ns)
}

/// The approver's grant or denial of `request`.
fn decided(id: &str, request: node::ApprovalFact, approved: bool, expires_at_ns: i64) -> Vec<u8> {
    let decision = Event::ApprovalDecided(ApprovalDecided {
        request_id: request.request_id,
        approved,
        scope: approval_scope(request.scope),
        principal: 2,
        expires_at_ns,
    });
    envelope(id, "approvals", decision)
}

/// The scope of a request, as its decision names it.
fn approval_scope(scope: node::Scope) -> ApprovalScope {
    match scope {
        node::Scope::Node => ApprovalScope::Node {},
        node::Scope::Account(account) => ApprovalScope::Account {
            venue: account.venue(),
            account: account.account(),
        },
        node::Scope::Strategy(tag) => ApprovalScope::Strategy { strategy: tag.0 },
        node::Scope::Instrument(instrument) => ApprovalScope::Instrument { instrument },
    }
}

/// The full profile's example, with the database of `data` and made-up secrets in `secrets`.
/// The endpoints listen on two loopback addresses, each on a port of its own choosing.
fn full_profile(data: &Value, secrets: &std::path::Path) -> Value {
    let secret = |name: &str, value: &str| {
        let path = secrets.join(name);
        fs::write(&path, value).unwrap();
        fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let mut document: Value = serde_json::from_str(include_str!("../examples/full.json")).unwrap();
    for key in ["writer", "current", "audit"] {
        document["node"][key] = data["node"][key].clone();
    }
    let token = secret("token", "example");
    document["data_client"]["auth"]["token_file"] = json!(token);
    document["orders_client"]["auth"]["token_file"] = json!(token);
    // Each broker account has a secret of its own.
    document["facts"]["secret_file"] = json!(secret("facts", "example-facts"));
    for (endpoint, listen, seed) in [
        ("approval", "127.0.0.1:0", endpoints::APPROVER),
        ("operator", "127.0.0.2:0", endpoints::OPERATOR),
    ] {
        document[endpoint]["listen"] = json!(listen);
        document[endpoint]["broker"]["secret_file"] = json!(secret(endpoint, &format!("example-{endpoint}")));
        let key = secret(&format!("{endpoint}.pub"), &endpoints::public_key(seed));
        document[endpoint]["principals"][0]["key_file"] = json!(key);
    }
    let object = document.as_object_mut().unwrap();
    for section in [
        "publication",
        "notify",
        "movements",
        "adoptions",
        "classifications",
        "closes",
    ] {
        object.remove(section);
    }
    document["data"]["streams"].as_array_mut().unwrap().truncate(1);
    document["portfolio"]["books"][0]["accounting_sources"] =
        json!([{"source": CONNECTOR, "kinds": ["fee"]}]);
    // One slot, so that every source has to take its turn.
    document["node"]["ingress"] = json!(1);
    document
}

fn order_status<S: Strategy, B: Broker>(driver: &Driver<S, B>) -> Option<orders::Status> {
    driver.runner.node().read(|state| {
        let execution = state.get().views().execution;
        let order = execution.get().order(&ClientOrderId::new("order-1").unwrap());
        order.map(|tracked| tracked.order().status())
    })
}

async fn run<S: Strategy, B: Broker>(driver: &mut Driver<S, B>, sources: &mut Sources) {
    for _ in 0..100 {
        if driver.step(sources).await.unwrap() == Turned::Idle {
            return;
        }
    }
    panic!("the node never ran out of work");
}

/// One turn of a delivery or a local source, with no dispatch after it.
async fn turn_only<S: Strategy, B: Broker<Error: std::fmt::Debug>>(
    driver: &mut Driver<S, B>,
    sources: &mut Sources,
) {
    driver
        .inbound
        .as_mut()
        .unwrap()
        .turn_with(&mut driver.runner, sources)
        .await
        .unwrap();
}

/// Run the node until `done` holds for what it has committed.
async fn until(
    node: &Node,
    driver: &mut Full,
    sources: &mut Sources,
    done: impl Fn(&[DurableTurn<CommandData>]) -> bool,
) -> Vec<DurableTurn<CommandData>> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            run(driver, sources).await;
            let turns = journal(node, driver).await;
            if done(&turns) {
                return turns;
            }
            driver.wait(sources).await.unwrap();
        }
    })
    .await
    .expect("the node never committed it")
}

async fn shown(driver: &Full, expected: impl Fn(&crate::Status) -> bool) {
    let status = driver.status.subscribe();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !expected(&status.borrow()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the status never showed it: {:?}", *status.borrow()));
}

/// Every committed turn.
async fn journal<W: Wire, S: Strategy>(
    node: &Node<W>,
    driver: &mut Driver<S, W::Broker>,
) -> Vec<DurableTurn<CommandData>> {
    let codec = Codec::new(node.config().drive().unwrap().0.limits);
    let (mut bytes, mut scratch) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    let mut frames = [journal::Frame::default(); 8];
    let mut after = RecordSeq::BEFORE_FIRST;
    let mut turns = Vec::new();
    loop {
        let page = driver
            .runner
            .journal_mut()
            .read(after, &mut bytes, &mut frames)
            .await
            .unwrap();
        if page.turns == 0 {
            return turns;
        }
        let mut offset = 0;
        for frame in &frames[..page.turns] {
            let turn: DurableTurn<CommandData> =
                decode_turn(codec, &bytes[offset..offset + frame.len], &mut scratch).unwrap();
            offset += frame.len;
            after = turn.footer().end;
            turns.push(turn);
        }
    }
}

/// How the only turn with such an input acknowledges its delivery.
fn recorded(turns: &[DurableTurn<CommandData>], of: impl Fn(&Input) -> bool) -> Acknowledgement {
    let mut found = turns.iter().filter(|turn| of(&turn.input().payload().0));
    let turn = found.next().expect("such a turn");
    assert!(found.next().is_none());
    Acknowledgement::Recorded {
        turn: turn.input().turn_id(),
        end: turn.footer().end,
    }
}

/// What this node acknowledged its deliveries with.
fn outcomes<S: Strategy, B: Broker>(driver: &mut Driver<S, B>) -> Vec<Acknowledgement> {
    let bridge = driver.inbound.as_mut().unwrap();
    bridge.inbound_mut().acknowledged.clone()
}

/// The commands the whole journal holds: the node's order, then any cancel.
fn commands(turns: &[DurableTurn<CommandData>]) -> Vec<orders::Command> {
    turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Command(command) => Some(command.clone().into()),
            _ => None,
        })
        .collect()
}

/// Their ids.
fn issued(turns: &[DurableTurn<CommandData>]) -> Vec<CommandId> {
    commands(turns)
        .iter()
        .map(|command| *command.command_id())
        .collect()
}

/// The source and input of every turn that a delivery or a local source gave, in order.
fn external(turns: &[DurableTurn<CommandData>]) -> Vec<(u16, &Input)> {
    turns
        .iter()
        .map(|turn| (turn.input().source().get(), &turn.input().payload().0))
        .filter(|(_, input)| !matches!(input, Input::Lifecycle(_) | Input::Timer(_)))
        .collect()
}

fn lifecycle(turns: &[DurableTurn<CommandData>]) -> impl Iterator<Item = LifecycleInput> {
    turns.iter().filter_map(|turn| match turn.input().payload().0 {
        Input::Lifecycle(input) => Some(input),
        _ => None,
    })
}

fn notices(turn: &DurableTurn<CommandData>) -> usize {
    turn.outputs()
        .iter()
        .filter(|output| matches!(output.payload(), OutputData::Notice(_)))
        .count()
}

/// Whether an input fault holds the node.
fn faulted<S: Strategy, B: Broker>(driver: &Driver<S, B>) -> bool {
    driver.runner.node().read(|state| {
        let controls = state.get().views().controls;
        controls
            .get()
            .holds()
            .any(|hold| matches!(hold.key.reason(), Reason::Fault(_)))
    })
}

/// Cash, the position in ACME and the number of fees booked.
fn book<S: Strategy, B: Broker>(driver: &Driver<S, B>) -> (Decimal, Decimal, usize) {
    let scope = orders::Scope::new("XNAS", "main").unwrap();
    driver.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&scope).unwrap();
        let held = book
            .position(&InstrumentId::new("ACME").unwrap())
            .map_or(Decimal::ZERO, |position| position.quantity());
        (book.cash()[0].amount(), held, book.fee_count())
    })
}

fn envelope(id: &str, source: &str, event: Event) -> Vec<u8> {
    Envelope {
        id: EventId::new(id).unwrap(),
        occurred_at_ms: 1,
        source: Source::new(source).unwrap(),
        subject: Subject::new("orders.main").unwrap(),
        event,
    }
    .encode()
    .unwrap()
    .into_bytes()
}

fn fill(currency: &str) -> Event {
    Event::OrderFilled(OrderFilled {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
        instrument: InstrumentId::new("ACME").unwrap(),
        side: OrderSide::Buy,
        currency: currency.into(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        execution_id: ExecutionId::new("exec-1").unwrap(),
        quantity: "10".into(),
        price: "10".into(),
        executed_at_ns: NOW,
    })
}

fn fee() -> Event {
    Event::OrderFee(OrderFee {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
        execution_id: ExecutionId::new("exec-1").unwrap(),
        fee_id: FeeId::new("fee-1").unwrap(),
        amount: "1".into(),
        currency: "USD".into(),
        charged_at_ns: NOW,
        evidence_id: EvidenceId::new("evidence-1").unwrap(),
    })
}

fn acknowledged_order(id: &str) -> Vec<u8> {
    envelope(
        id,
        "connector",
        Event::OrderAcknowledged(contracts::OrderAcknowledged {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new("main").unwrap(),
            client_order_id: ClientOrderId::new(id).unwrap(),
        }),
    )
}

fn operator(id: &str, command: OperatorCommand) -> Vec<u8> {
    operator_until(id, command, NOW / 1_000_000 + 1_000)
}

/// The same for a node whose clock has moved on.
fn operator_until(id: &str, command: OperatorCommand, expires_at_ms: i64) -> Vec<u8> {
    operator_by(1, id, command, expires_at_ms)
}

/// The same from the principal `principal`.
fn operator_by(principal: u16, id: &str, command: OperatorCommand, expires_at_ms: i64) -> Vec<u8> {
    let event = Event::OperatorCommand(OperatorCommanded {
        command_id: CommandId::new(id).unwrap(),
        principal,
        expires_at_ms,
        command,
    });
    envelope(id, "operators", event)
}

fn session(venue: &str) -> Input {
    session_status(venue, true)
}

fn session_status(venue: &str, connected: bool) -> Input {
    Input::Venue(VenueFact::SessionStatus {
        venue: VenueId::new(venue).unwrap(),
        connected,
    })
}

fn local<const N: usize>(tag: u16, inputs: [Input; N]) -> Box<Feed> {
    let mut feed = Feed::new(tag);
    feed.inputs = inputs
        .into_iter()
        .map(|input| External::new(feed.tag, None, input).unwrap())
        .collect();
    Box::new(feed)
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_fill_and_its_fee_are_booked_once_and_only_from_the_connector() {
    let mut node = Node::new().await;
    let mut driver = node.trading().await;
    let (before, receipts) = (
        journal(&node, &mut driver).await.len(),
        node.count("inbox_receipt").await,
    );
    let acknowledged = node.acknowledged().len();
    node.publish("facts.connector", envelope("fill-1", "connector", fill("USD")));
    node.publish("facts.connector.fees", envelope("fee-a", "connector", fee()));
    node.publish("facts.connector", envelope("fee-b", "connector", fee()));
    node.publish("facts.approvals", envelope("fee-c", "approvals", fee()));
    run(&mut driver, &mut Sources::default()).await;

    assert_eq!(node.acknowledged().len(), acknowledged + 4);
    assert_eq!(book(&driver), (Decimal::from(9899), Decimal::from(10), 1));
    let turns = journal(&node, &mut driver).await;
    let added = &turns[before..];
    let admitted: Vec<_> = external(added)
        .into_iter()
        .map(|(source, input)| match input {
            Input::Venue(VenueFact::Execution(_)) => (source, "fill"),
            Input::Accounting(_) => (source, "fee"),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        admitted,
        [(CONNECTOR, "fill"), (CONNECTOR, "fee"), (CONNECTOR, "fee")]
    );
    // The other publisher's fee is parked, and its fault committed.
    assert!(lifecycle(added).any(|input| matches!(
        input,
        LifecycleInput::InputFault { source, .. } if source.get() == APPROVALS
    )));
    assert!(faulted(&driver));
    assert_eq!(node.count("inbox_receipt").await, receipts + 3);
    assert_eq!(
        node.count("inbox_poison WHERE reason = 'unknown_type' AND alerted_at IS NOT NULL")
            .await,
        1
    );
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_delivery_that_was_not_acknowledged_is_not_booked_again() {
    let mut node = Node::new().await;
    let mut driver = node.trading().await;
    let receipts = node.count("inbox_receipt").await;
    let acknowledged = node.acknowledged();
    node.publish("facts.connector", envelope("fill-1", "connector", fill("USD")));
    node.stream.lock().unwrap().refused = 1;
    let turns = node.count("journal_turn").await;
    // The turn is committed and the acknowledgement fails: no retry of the turn is reported.
    assert_eq!(driver.step(&mut Sources::default()).await.unwrap(), Turned::Idle);
    assert!(driver.status.borrow().retry.is_none());
    assert_eq!(node.acknowledged(), acknowledged);
    assert_eq!(node.count("journal_turn").await, turns + 1);
    assert_eq!(node.count("inbox_receipt").await, receipts + 1);
    let fill = recorded(&journal(&node, &mut driver).await, |input| {
        matches!(input, Input::Venue(VenueFact::Execution(_)))
    });
    assert_eq!(outcomes(&mut driver).last(), Some(&fill));
    driver.runner.into_journal().close().await.unwrap();

    // The process ends here. The next one gets the delivery again.
    let mut driver = node.start().await;
    let before = journal(&node, &mut driver).await.len();
    run(&mut driver, &mut Sources::default()).await;
    assert_eq!(node.acknowledged().len(), acknowledged.len() + 1);
    // With the turn of the first process, not one of this one.
    assert_eq!(outcomes(&mut driver), [fill]);
    assert_eq!(book(&driver), (Decimal::from(9900), Decimal::from(10), 0));
    let history = journal(&node, &mut driver).await;
    assert!(external(&history[before..]).is_empty());
    assert_eq!(node.count("inbox_receipt").await, receipts + 1);

    // Without a restart the same node gets it again and acknowledges it.
    node.publish("facts.connector", envelope("fee-a", "connector", fee()));
    node.stream.lock().unwrap().refused = 1;
    run(&mut driver, &mut Sources::default()).await;
    run(&mut driver, &mut Sources::default()).await;
    assert_eq!(node.acknowledged().len(), acknowledged.len() + 2);
    let fee = recorded(&journal(&node, &mut driver).await, |input| {
        matches!(input, Input::Accounting(_))
    });
    assert_eq!(outcomes(&mut driver)[1..], [fee, fee]);
    assert_eq!(book(&driver), (Decimal::from(9899), Decimal::from(10), 1));
    assert_eq!(node.count("inbox_receipt").await, receipts + 2);
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn what_is_not_admitted_is_parked_and_faulted_before_it_is_acknowledged() {
    let logon = Event::SessionLogon(SessionLogon {
        peer: "peer".into(),
        sequence: SequenceNumbers {
            last_sent: 1,
            last_received: 1,
        },
    });
    let login = Event::GatewayLoginChanged(GatewayLoginChanged {
        state: LoginState::LoggedOut,
    });
    let mut newer: Value = serde_json::from_slice(&acknowledged_order("newer")).unwrap();
    newer["version"] = json!(99);
    let cases = [
        // A wrong subject: the connector's envelope where approvals are published.
        (
            "facts.approvals",
            acknowledged_order("wrong-subject"),
            APPROVALS,
            "undecodable",
            ("approvals", None),
        ),
        (
            "facts.nobody",
            acknowledged_order("unknown"),
            UNKNOWN,
            "undecodable",
            ("unknown-publisher", None),
        ),
        // An envelope its publisher may not send.
        (
            "facts.approvals",
            envelope("not-a-decision", "approvals", fee()),
            APPROVALS,
            "unknown_type",
            ("approvals", Some("not-a-decision")),
        ),
        (
            "facts.connector",
            envelope("logon", "connector", logon),
            CONNECTOR,
            "unknown_type",
            ("connector", Some("logon")),
        ),
        (
            "facts.connector",
            envelope("login", "connector", login),
            CONNECTOR,
            "unknown_type",
            ("connector", Some("login")),
        ),
        (
            "facts.connector",
            serde_json::to_vec(&newer).unwrap(),
            CONNECTOR,
            "unknown_version",
            ("connector", None),
        ),
        (
            "facts.connector",
            b"no envelope".to_vec(),
            CONNECTOR,
            "undecodable",
            ("connector", None),
        ),
        (
            "facts.connector",
            envelope("currency", "connector", fill("EUR")),
            CONNECTOR,
            "undecodable",
            ("connector", Some("currency")),
        ),
    ];
    let mut node = Node::new().await;
    node.observe_resolutions().await;
    let seen = Arc::default();
    let observer = node.observer(&seen).await;
    let mut driver = node.start_observed(Some(observer)).await;
    run(&mut driver, &mut Sources::default()).await;
    for (number, (subject, payload, source, reason, (publisher, id))) in (1..).zip(cases) {
        let before = journal(&node, &mut driver).await.len();
        node.publish(subject, payload);
        run(&mut driver, &mut Sources::default()).await;
        let turns = journal(&node, &mut driver).await;
        let added = &turns[before..];
        assert_eq!(added.len(), 1, "{subject} {source}");
        assert!(matches!(
            added[0].input().payload().0,
            Input::Lifecycle(LifecycleInput::InputFault { source: from, .. }) if from.get() == source
        ));
        // The hold and the notice are those of this turn.
        assert!(hold_changes(added).any(|change| matches!(change.hold.reason, node::Reason::Fault(_))));
        assert!(notices(&added[0]) > 0);
        assert!(faulted(&driver));
        // Its envelope's id, or else its place in the stream, which in this broker is also its time.
        let id = id.map_or_else(|| format!("stream:{number}:{number}"), str::to_owned);
        let parked: String =
            sqlx::query_scalar("SELECT reason FROM inbox_poison WHERE source = $1 AND delivery_id = $2")
                .bind(publisher)
                .bind(id)
                .fetch_one(&mut node.db.owner)
                .await
                .unwrap();
        assert_eq!(parked, reason, "{subject} {source}");
        // As the parking was resolved, this turn was already committed.
        let turns = i64::try_from(turns.len()).unwrap();
        assert_eq!(node.resolutions().await[number - 1..], [turns]);
        // At the acknowledgement nothing was left unresolved.
        assert_eq!(seen.lock().unwrap().last().copied(), Some((turns, 0)));
    }
    assert_eq!(node.acknowledged(), [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(node.count("inbox_poison WHERE alerted_at IS NOT NULL").await, 8);
    assert_eq!(node.count("inbox_receipt").await, 0);
    assert_eq!(book(&driver), (Decimal::from(10_000), Decimal::ZERO, 0));
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_recorded_id_with_other_bytes_stops_the_run_until_the_next_start() {
    let mut node = Node::new().await;
    node.publish("facts.connector", acknowledged_order("order-7"));
    let mut other: Value = serde_json::from_slice(&acknowledged_order("order-7")).unwrap();
    other["occurred_at_ms"] = json!(2);
    node.publish("facts.connector", serde_json::to_vec(&other).unwrap());
    let mut driver = node.start().await;
    let mut sources = Sources::default();
    let error = loop {
        match driver.step(&mut sources).await {
            Ok(turned) => assert_ne!(turned, Turned::Idle),
            Err(error) => break error,
        }
    };
    assert_eq!(error.to_string(), "the runner stopped: ReceiptConflict");
    assert_eq!(node.acknowledged(), [1]);
    assert_eq!(
        node.count("inbox_poison WHERE reason = 'conflicting_duplicate' AND alerted_at IS NULL")
            .await,
        1
    );
    let turns = node.count("journal_turn").await;
    driver.runner.into_journal().close().await.unwrap();

    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    assert_eq!(node.acknowledged(), [1, 2]);
    assert!(faulted(&driver));
    assert_eq!(node.count("inbox_poison WHERE alerted_at IS NULL").await, 0);
    // The new run's Start and the fault.
    assert_eq!(node.count("journal_turn").await, turns + 2);
    assert_eq!(node.count("inbox_receipt").await, 1);
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn parking_left_unresolved_is_recovered_at_the_next_start() {
    let mut node = Node::new().await;
    let payload = b"no envelope".to_vec();
    node.publish("facts.connector", payload.clone());
    let mut driver = node.start().await;
    // What a process leaves that ends between parking and the fault's commit.
    driver
        .runner
        .journal_mut()
        .park(inbox::Poison {
            delivery: inbox::Delivery {
                source: &Source::new("connector").unwrap(),
                delivery_id: &EventId::new("stream:1:1").unwrap(),
                payload: &payload,
            },
            reason: inbox::PoisonReason::Undecodable,
        })
        .await
        .unwrap();
    driver.runner.into_journal().close().await.unwrap();

    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    let turns = journal(&node, &mut driver).await;
    let faults = lifecycle(&turns)
        .filter(|input| matches!(input, LifecycleInput::InputFault { .. }))
        .count();
    assert_eq!(faults, 1);
    assert!(faulted(&driver));
    assert_eq!(node.acknowledged(), [1]);
    assert_eq!(node.count("inbox_poison WHERE alerted_at IS NOT NULL").await, 1);
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

fn gaps(turns: &[DurableTurn<CommandData>]) -> Vec<u16> {
    let mut gaps: Vec<_> = lifecycle(turns)
        .filter_map(|input| match input {
            LifecycleInput::IngressGap { source } => Some(source.get()),
            _ => None,
        })
        .collect();
    gaps.sort_unstable();
    gaps
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_dropped_link_is_a_gap_of_each_publisher_and_a_lost_reader_blocks_until_a_restart() {
    let node = Node::new().await;
    let mut driver = node.start().await;
    let mut sources = Sources::default();
    run(&mut driver, &mut sources).await;
    assert!(!driver.runner.sending_blocked());

    node.stream.lock().unwrap().lost = 1;
    driver.wait(&mut sources).await.unwrap();
    run(&mut driver, &mut sources).await;
    let turns = journal(&node, &mut driver).await;
    assert_eq!(gaps(&turns), [CONNECTOR, OPERATORS, APPROVALS]);
    assert!(holds(&driver, Reason::IngressGap));
    assert!(!driver.status.borrow().source_ended);
    assert!(!driver.runner.sending_blocked());

    {
        let mut stream = node.stream.lock().unwrap();
        (stream.lost, stream.ended) = (1, true);
    }
    driver.wait(&mut sources).await.unwrap();
    run(&mut driver, &mut sources).await;
    let turns = journal(&node, &mut driver).await;
    assert_eq!(
        gaps(&turns),
        [CONNECTOR, CONNECTOR, OPERATORS, OPERATORS, APPROVALS, APPROVALS]
    );
    assert!(driver.status.borrow().source_ended);
    assert!(driver.runner.sending_blocked());
    driver.runner.into_journal().close().await.unwrap();

    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    assert!(!driver.status.borrow().source_ended);
    assert!(!driver.runner.sending_blocked());
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn local_sources_and_deliveries_both_keep_their_turns() {
    let node = Node::new().await;
    for id in ["order-1", "order-2", "order-3"] {
        node.publish("facts.connector", acknowledged_order(id));
    }
    // After the third bar's close, so that three configured bars are there to report.
    let now = 230_400_000_000_001;
    node.clock.0.store(now, Ordering::SeqCst);
    let mut driver = node.start().await;
    let bars = [
        (32_400_000_000_000, 57_600_000_000_000),
        (118_800_000_000_000, 144_000_000_000_000),
        (205_200_000_000_000, 230_400_000_000_000),
    ];
    let mut sequence = 0;
    let observations = bars.map(|(open, close)| {
        sequence += 1;
        Input::Market(MarketData::Observation(bar(open, close, now, 1, sequence)))
    });
    let mut sources = Sources::default();
    sources.sources.push(local(1, observations));
    sources.sources.push(local(4, [(); 3].map(|()| session("XNAS"))));
    sources
        .sources
        .push(local(11, [(); 3].map(|()| session("audit-log"))));
    run(&mut driver, &mut sources).await;

    let turns = journal(&node, &mut driver).await;
    let order: Vec<_> = external(&turns).iter().map(|(source, _)| *source).collect();
    assert_eq!(order.len(), 12);
    for tag in [1, 4, 11, CONNECTOR] {
        assert_eq!(order.iter().filter(|&&source| source == tag).count(), 3);
    }
    // While both have inputs, neither gets two turns in a row.
    assert!(
        order[..6]
            .windows(2)
            .all(|pair| (pair[0] == CONNECTOR) != (pair[1] == CONNECTOR)),
        "{order:?}"
    );
    assert_eq!(node.acknowledged(), [1, 2, 3]);
    // Both sides reached the state: the last bar, and each acknowledgement of an order the node
    // does not know as one more occurrence of that finding.
    let bar = driver.runner.node().read(|state| {
        let data = state.get().views().data;
        data.get().streams().next().unwrap().entry.sequence
    });
    assert_eq!(bar, 3);
    let unknown_order = (Reason::Finding(node::Code::UnknownOrder as u16), 3);
    assert!(held(&driver).contains(&unknown_order), "{:?}", held(&driver));
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

/// What holds the node, for a failing assertion.
fn held<S: Strategy, B: Broker>(driver: &Driver<S, B>) -> Vec<(Reason, u64)> {
    driver.runner.node().read(|state| {
        let controls = state.get().views().controls;
        let holds = controls.get().holds();
        holds.map(|hold| (hold.key.reason(), hold.occurrences)).collect()
    })
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_failed_inbox_store_backs_off_shows_and_recovers() {
    let mut node = Node::new().await;
    node.publish("facts.connector", envelope("fill-1", "connector", fill("USD")));
    let mut driver = node.start().await;
    applied(driver.step(&mut Sources::default()).await.unwrap(), 10);
    let writer = node.db.writer();
    node.db
        .owner
        .execute(format!("REVOKE SELECT ON inbox_receipt FROM {writer}").as_str())
        .await
        .unwrap();

    let mut status = driver.status.subscribe();
    let mut idle = Sources::default();
    let (turned, ()) = tokio::join!(driver.step(&mut idle), async {
        let seen = status.wait_for(|s| s.inbox_retry.is_some()).await.unwrap();
        assert!(!seen.ready());
        assert!(seen.retry.is_none());
        drop(seen);
        assert!(node.acknowledged().is_empty());
        node.db
            .owner
            .execute(format!("GRANT SELECT ON inbox_receipt TO {writer}").as_str())
            .await
            .unwrap();
    });
    applied(turned.unwrap(), CONNECTOR);
    assert!(driver.status.borrow().inbox_retry.is_none());
    assert_eq!(node.acknowledged(), [1]);
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn the_data_only_entry_points_refuse_the_full_profile() {
    let node = Node::new().await;
    let refused = |error| {
        matches!(
            error,
            Some(crate::Error::Config(ConfigError::Invalid(
                "strategy.registrations/node.orders"
            )))
        )
    };
    assert!(refused(
        crate::start_with_poster(node.config(), vec![], Accept)
            .await
            .err()
    ));
    let mut notified = node.document.clone();
    notified["notify"] = json!({"url": "http://127.0.0.1:8080/notices", "timeout": 5000,
        "min_severity": "warning"});
    assert!(refused(crate::start(load(&notified), vec![]).await.err()));
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_stream_refuses_a_changed_adoptions_file() {
    const ROWS: &str = "opening-1,ACME,10,12.50,1\n";
    let mut node = Node::new().await;
    node.adoptions(ROWS);
    node.start().await.runner.into_journal().close().await.unwrap();
    let before = stored(&mut node.db.owner).await;

    node.adoptions("opening-1,ACME,11,12.50,1\n");
    let config = node.config();
    let writer = store::connect(&config).await.unwrap();
    let codec = Codec::new(config.drive().unwrap().0.limits);
    let opened = store::open(writer, &config, codec).await;
    assert!(matches!(opened.err(), Some(Error::ManifestMismatch)));
    let reader = PgConnection::connect(node.db.url("writer").as_str())
        .await
        .unwrap();
    assert!(matches!(
        config.open_reader(reader).await,
        Err(crate::ReaderError::ManifestMismatch)
    ));
    assert_eq!(stored(&mut node.db.owner).await, before);

    fs::remove_file(node.secrets.path().join("adoptions.csv")).unwrap();
    assert!(matches!(
        Config::from_document(&serde_json::to_vec(&node.document).unwrap()),
        Err(crate::ConfigError::Adoptions(_))
    ));

    node.adoptions(ROWS);
    let reader = PgConnection::connect(node.db.url("writer").as_str())
        .await
        .unwrap();
    node.config()
        .open_reader(reader)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    node.start().await.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

/// Buys for the first account, shortly after each bar it sees and after an order of its own is
/// filled, rejected or never sent, once it is not halted.
#[derive(Clone, Copy)]
struct BuyEachBar {
    /// Propose while halted too, where the strategy engine refuses it, until it is not halted.
    while_halted: bool,
    /// Ask for this hold of itself in the callback that proposes its first order.
    asks: Option<strategy_engine::Hold>,
}

impl Strategy for BuyEachBar {
    fn on_event<O: Output>(
        &self,
        context: &StrategyContext<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let soon = Timestamp::from_unix_nanos(context.now.unix_nanos() + 500_000_000);
        match context.event {
            StrategyEvent::Observation(_) => {
                out.schedule_timer(0, soon)?;
            }
            // A restarted node sees no new bar before the next one closes.
            StrategyEvent::Order(order)
                if matches!(
                    order.status,
                    Status::Filled | Status::Rejected | Status::NeverSent
                ) =>
            {
                out.schedule_timer(0, soon)?;
            }
            StrategyEvent::Timer { .. } => {
                if context.trading == strategy_engine::Trading::Halted {
                    out.schedule_timer(0, soon)?;
                    if !self.while_halted {
                        return Ok(());
                    }
                }
                state[0] += 1;
                out.place(Proposal {
                    client_order_id: ClientOrderId::new(format!("order-{}", state[0])).unwrap(),
                    account: of_account("main"),
                    instrument: InstrumentId::new("ACME").unwrap(),
                    side: OrderSide::Buy,
                    quantity: Quantity::from_decimal(Decimal::from(10)).unwrap(),
                    limit: Price::from_decimal(Decimal::from(10)).unwrap(),
                    phase: PhaseId {
                        session: SessionId::new(1),
                        occurrence: 2,
                        phase: ExecutionPhase::Continuous,
                    },
                    deadline: Timestamp::from_unix_nanos(context.now.unix_nanos() + 600_000_000_000),
                })?;
                if state[0] == 1
                    && let Some(hold) = self.asks
                {
                    out.request_hold(hold)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

const PROPOSING_WHILE_HALTED: BuyEachBar = BuyEachBar {
    while_halted: true,
    asks: None,
};

fn of_account(account: &str) -> orders::Scope {
    orders::Scope::new("XNAS", account).unwrap()
}

fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

fn cash(amount: i64) -> ReconciliationRow {
    ReconciliationRow::Cash(Balance::new(Decimal::from(amount), usd()))
}

fn position(quantity: i64) -> ReconciliationRow {
    ReconciliationRow::Position(ReportedPosition {
        instrument: InstrumentId::new("ACME").unwrap(),
        quantity: Decimal::from(quantity),
        currency: usd(),
    })
}

/// The run that passes, one step at a time, against a connector that would take a command.
struct Stored {
    node: Node<Jet>,
    driver: Driver<BuyEachBar, Tapped>,
    strategy: BuyEachBar,
    connector: FakeConnector,
    commands: u32,
    bars: u32,
    /// The turns before this one were an earlier process's.
    since: usize,
}

impl Stored {
    /// A started node, which holds itself until the operator releases it.
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    /// The same with `configure` applied to the document.
    async fn with(configure: impl FnOnce(&mut Value)) -> Self {
        let strategy = BuyEachBar {
            while_halted: false,
            asks: None,
        };
        Self::running(strategy, configure).await
    }

    /// The same with `strategy` as the node's one registration.
    async fn running(strategy: BuyEachBar, configure: impl FnOnce(&mut Value)) -> Self {
        let (node, connector) = Self::prepare(configure).await;
        let driver = node.start_with(strategy).await;
        Self::on(node, connector, strategy, driver).await
    }

    /// A node not yet started, and the connector it asks.
    async fn prepare(configure: impl FnOnce(&mut Value)) -> (Node<Jet>, FakeConnector) {
        let connector = writable().await;
        let mut node = Node::jetstream(30_000).await;
        node.document["orders_client"]["endpoint"] = json!(connector.endpoint());
        node.document["orders_client"]["query_endpoint"] = json!(connector.endpoint());
        configure(&mut node.document);
        (node, connector)
    }

    /// The fixture over the started node `driver`.
    async fn on(
        node: Node<Jet>,
        connector: FakeConnector,
        strategy: BuyEachBar,
        driver: Driver<BuyEachBar, Tapped>,
    ) -> Self {
        let mut stored = Self {
            node,
            driver,
            strategy,
            connector,
            commands: 0,
            bars: 1,
            since: 0,
        };
        stored.run().await;
        stored.assert_start_up_hold();
        stored
    }

    /// The process ends and another one starts from the journal.
    async fn restart(mut self) -> Self {
        let since = self.turns().await.len();
        self.driver.runner.into_journal().close().await.unwrap();
        drop(self.driver.inbound);
        let driver = self.node.start_with(self.strategy).await;
        let mut next = Self {
            driver,
            since,
            ..self
        };
        next.run().await;
        next.assert_start_up_hold();
        next
    }

    /// The operator releases the start-up hold of this node, once it is ready and reconciled.
    async fn released(mut self) -> Self {
        self.ready().await;
        self.report("main").await;
        assert_eq!(self.release().await, [DecisionCode::HoldReleased]);
        self.release_findings().await;
        self
    }

    async fn run(&mut self) {
        run(&mut self.driver, &mut Sources::default()).await;
    }

    /// Long enough for the strategy's next proposal, had it one to make.
    async fn next_proposal(&mut self) {
        self.pass_time(600_000_000);
        self.run().await;
    }

    async fn feed(&mut self, feed: Box<Feed>) {
        let mut sources = Sources::default();
        sources.sources.push(feed);
        run(&mut self.driver, &mut sources).await;
    }

    fn now(&self) -> i64 {
        self.node.clock.0.load(Ordering::SeqCst)
    }

    fn pass_time(&self, nanos: i64) {
        self.node.clock.0.fetch_add(nanos, Ordering::SeqCst);
    }

    /// The connector reports its session up.
    async fn connect(&mut self) {
        self.feed(local(4, [session("XNAS")])).await;
    }

    /// The connector reports its session down.
    async fn disconnect(&mut self) {
        self.feed(local(4, [session_status("XNAS", false)])).await;
    }

    async fn audit(&mut self, healthy: bool) {
        self.feed(local(11, [session_status("audit-log", healthy)])).await;
    }

    /// The data client recovers the newest closed bar.
    async fn bar(&mut self) {
        self.bars += 1;
        self.feed(local(1, [newest_bar(self.bars)])).await;
    }

    /// The data client recovers the bar of [`bar_closing_soon`], once it has closed, at `price`.
    async fn next_bar(&mut self, price: &str) {
        self.bars += 1;
        let open = 118_800_000_000_000;
        let record = bar_at(open, HALF_PAST, self.now(), self.bars, 1, price);
        self.feed(local(1, [Input::Market(MarketData::Recovery(record))]))
            .await;
    }

    /// A connected session, a healthy audit log and a reference.
    async fn ready(&mut self) {
        self.connect().await;
        self.audit(true).await;
        self.bar().await;
        // A report has to be later than the start-up hold.
        self.pass_time(1_000_000);
    }

    /// The operator's command, over the broker.
    async fn command(&mut self, command: OperatorCommand) -> CommandId {
        self.command_as(1, self.now() / 1_000_000 + 1_000, command).await
    }

    /// The command of `principal`, which expires at `expires_at_ms`.
    async fn command_as(
        &mut self,
        principal: u16,
        expires_at_ms: i64,
        command: OperatorCommand,
    ) -> CommandId {
        let (id, delivery) = self.delivery_of(principal, expires_at_ms, command);
        let before = outcomes(&mut self.driver).len();
        self.node.stream.publish("facts.operators", delivery).await;
        settle(&mut self.driver, before + 1).await;
        id
    }

    /// The next command of `principal` and its delivery, which expires at `expires_at_ms`.
    fn delivery_of(
        &mut self,
        principal: u16,
        expires_at_ms: i64,
        command: OperatorCommand,
    ) -> (CommandId, Vec<u8>) {
        self.commands += 1;
        let id = format!("command-{}", self.commands);
        let delivery = operator_by(principal, &id, command, expires_at_ms);
        (CommandId::new(id).unwrap(), delivery)
    }

    /// The approver's next decision on `request`, which lasts `lifetime` nanoseconds.
    fn decision_of(&mut self, request: node::ApprovalFact, approved: bool, lifetime: i64) -> Vec<u8> {
        self.commands += 1;
        let id = format!("approval-{}", self.commands);
        decided(&id, request, approved, self.now() + lifetime)
    }

    /// The operator's command, over the broker, with no dispatch after its turn.
    async fn admit_command(&mut self, command: OperatorCommand) {
        let (_, delivery) = self.delivery_of(1, self.now() / 1_000_000 + 1_000, command);
        self.admit("facts.operators", delivery).await;
    }

    /// One delivery, admitted by a turn with no dispatch after it.
    async fn admit(&mut self, subject: &'static str, payload: Vec<u8>) {
        self.node.stream.admit(&mut self.driver, subject, payload).await;
    }

    /// The operator asks for a report of `name`.
    async fn ask(&mut self, name: &str) -> CommandId {
        let scope = contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new(name).unwrap(),
        };
        self.command(OperatorCommand::Reconcile { scope }).await
    }

    /// The venue answers `request`, about `name`, with what it observes now, and ends at once.
    async fn answer(
        &mut self,
        request: CommandId,
        name: &str,
        rows: Vec<ReconciliationRow>,
        complete: node::Completeness,
    ) {
        let cutoff = Timestamp::from_unix_nanos(self.now());
        let answer = report_answer(request, of_account(name), rows, cutoff, complete);
        self.feed(answer).await;
    }

    /// A report of `name` that the operator asks for and the venue answers.
    async fn report_of(
        &mut self,
        name: &str,
        rows: Vec<ReconciliationRow>,
        complete: node::Completeness,
    ) -> CommandId {
        let request_id = self.ask(name).await;
        self.answer(request_id, name, rows, complete).await;
        request_id
    }

    /// A complete report of the opening cash, which agrees with an untouched book.
    async fn report(&mut self, name: &str) -> CommandId {
        self.report_of(name, vec![cash(10_000)], node::Completeness::ALL)
            .await
    }

    async fn turns(&mut self) -> Vec<DurableTurn<CommandData>> {
        journal(&self.node, &mut self.driver).await
    }

    /// How the books' comparison of a report and execution's of its order report ended.
    async fn results(&mut self, request: CommandId) -> (Option<BooksResult>, Option<OrdersResult>) {
        let (mut books, mut orders) = (None, None);
        for turn in self.turns().await {
            for output in turn.outputs() {
                match output.payload() {
                    OutputData::Fact(Fact::BookReport(summary)) if summary.request_id == request => {
                        books = Some(summary.result);
                    }
                    OutputData::Fact(Fact::Reconciliation { request_id, result })
                        if *request_id == request =>
                    {
                        orders = Some(*result);
                    }
                    _ => {}
                }
            }
        }
        (books, orders)
    }

    /// The journal's turns of the operator's command `id`.
    async fn turns_of(&mut self, id: CommandId) -> Vec<DurableTurn<CommandData>> {
        let mut turns = self.turns().await;
        turns.retain(
            |turn| matches!(turn.input().payload().0, Input::Operator(input) if input.command_id == id),
        );
        turns
    }

    /// What controls decided about the operator's command `id`.
    async fn decisions(&mut self, id: CommandId) -> Vec<DecisionCode> {
        decisions(&self.turns_of(id).await)
    }

    async fn release(&mut self) -> Vec<DecisionCode> {
        self.decided(release_of(HoldReason::Startup)).await
    }

    /// What the journal records about `command`, sent now.
    async fn decided(&mut self, command: OperatorCommand) -> Vec<DecisionCode> {
        let id = self.command(command).await;
        self.decisions(id).await
    }

    /// The release is refused for `why`, the hold stays and nothing is cleared.
    async fn refused(&mut self, why: DecisionCode) {
        assert_eq!(self.release().await, [why], "{:?}", held(&self.driver));
        self.next_proposal().await;
        self.assert_start_up_hold();
        self.assert_nothing_cleared().await;
    }

    /// The hold for `reason` is still there. The strategy, which proposes while it is halted,
    /// is refused for it, and nothing is cleared.
    async fn kept(&mut self, reason: Reason) {
        let before = self.turns().await.len();
        self.next_proposal().await;
        assert!(holds(&self.driver, reason), "{:?}", held(&self.driver));
        let turns = self.turns().await;
        assert!(
            !refused_while_halted(&turns[before..]).is_empty(),
            "no order was proposed: {:?}",
            held(&self.driver)
        );
        self.assert_nothing_cleared().await;
    }

    fn assert_start_up_hold(&self) {
        assert!(holds(&self.driver, Reason::Startup), "{:?}", held(&self.driver));
    }

    /// Since this process started no place command is committed, its port was given nothing and
    /// the connector counted none.
    async fn assert_nothing_cleared(&mut self) {
        let turns = self.turns().await;
        assert_eq!(issued(&turns[self.since..]), []);
        assert_eq!(given(&mut self.driver), []);
        nothing_written(&self.connector).await;
    }

    /// The release is taken and the order that follows is approved, committed and withheld.
    async fn passes(mut self) {
        assert_eq!(
            self.release().await,
            [DecisionCode::HoldReleased],
            "{:?}",
            held(&self.driver)
        );
        self.release_findings().await;
        self.places().await;
    }

    /// The order the strategy now proposes is approved, committed and withheld.
    async fn places(mut self) {
        let request = self.order().await;
        self.places_approved(request).await;
    }

    /// The order waiting on `request` is approved, and it is the one committed and withheld.
    async fn places_approved(mut self, request: node::ApprovalFact) {
        let order = request.order.expect("an order's request").client_order_id;
        self.approve(request).await;
        self.run().await;
        self.withheld(order).await;
    }

    /// Since this process started one place was committed, that of `order`, given to the port
    /// and withheld, and the turn of its withholding closed that order.
    async fn withheld(mut self, order: ClientOrderId) {
        let turns = self.turns().await;
        let placed = commands(&turns[self.since..]);
        let [orders::Command::Place(place)] = &placed[..] else {
            panic!("{placed:?}: {:?}", held(&self.driver));
        };
        assert_eq!(place.client_order_id, order);
        assert_eq!(given(&mut self.driver), [place.command_id]);
        let [withheld, _] = returned(&turns[self.since..]);
        assert_eq!(withheld, [(place.command_id, node::Code::ShadowWithheld)]);
        let closed = closed_on_check(&turns, place.command_id, node::Code::ShadowWithheld);
        assert_eq!(closed, [order]);
        // Its reservation is freed. Another order may still wait with its own.
        let reserved = self.driver.runner.node().read(|state| {
            let risk = state.get().views().risk;
            risk.get().reservation(order).is_some()
        });
        assert!(!reserved, "{order:?}");
        nothing_written(&self.connector).await;
        self.close().await;
    }

    /// An operator releases what was found on the way: the hold of the bar that was missed
    /// before the first one came, and those of a report that differed. Each is named as the
    /// journal names it.
    async fn release_findings(&mut self) {
        let mut found = Vec::new();
        for change in hold_changes(&self.turns().await) {
            let hold = change.hold;
            if !matches!(hold.reason, node::Reason::Finding { .. } | node::Reason::Fault(_))
                || hold.source == node::Engine::Kernel
            {
                continue;
            }
            // As the journal writes a hold: the names are those of an operator's command.
            let written = serde_json::to_value(OutputData::<CommandData>::HoldRequest(hold)).unwrap();
            let named = &written["hold_request"];
            let release = json!({"release_hold":
                {"source": named["source"], "scope": named["scope"], "reason": named["reason"]}});
            if change.placed && !found.contains(&release) {
                found.push(release);
            }
        }
        for release in found {
            self.command(serde_json::from_value(release).unwrap()).await;
        }
    }

    /// Run until the strategy's order waits for its approval.
    async fn order(&mut self) -> node::ApprovalFact {
        let before = self.turns().await.len();
        // After a restart the strategy first hears of its earlier order, a change at a time.
        for _ in 0..10 {
            self.next_proposal().await;
            let turns = self.turns().await;
            if let Some(request) = approval_requests(&turns[before..]).next() {
                return request;
            }
        }
        panic!("no approval request: {:?}", held(&self.driver));
    }

    async fn approve(&mut self, request: node::ApprovalFact) {
        self.decide(request, true).await;
    }

    /// The approver's decision on `request`, over the broker, and the turns it gave.
    async fn decide(&mut self, request: node::ApprovalFact, approved: bool) -> Vec<DurableTurn<CommandData>> {
        let since = self.turns().await.len();
        let decision = self.decision_of(request, approved, 60_000_000_000);
        let before = outcomes(&mut self.driver).len();
        self.node.stream.publish("facts.approvals", decision).await;
        settle(&mut self.driver, before + 1).await;
        self.turns().await.split_off(since)
    }

    /// Run until the strategy's order waits for its approval, then approve it for `lifetime`
    /// nanoseconds. The turn that commits its command is driven without its dispatch, so the
    /// port has been given nothing. Returns that command.
    async fn stage_for(&mut self, lifetime: i64) -> orders::PlaceOrder {
        let request = self.order().await;
        let decision = self.decision_of(request, true, lifetime);
        self.admit("facts.approvals", decision).await;
        let place = self.staged_place().await;
        let approved = request.order.map(|order| order.client_order_id);
        assert_eq!(Some(place.client_order_id), approved);
        place
    }

    /// The same for an order that waits for no approval, committed by the turn of its proposal.
    async fn stage_unapproved(&mut self) -> orders::PlaceOrder {
        self.pass_time(600_000_000);
        self.turn(&mut Sources::default()).await;
        assert_eq!(approval_requests(&self.turns().await).count(), 0);
        self.staged_place().await
    }

    /// The one place this process has committed: its order is pending with its reservation, and
    /// the port has been given nothing.
    async fn staged_place(&mut self) -> orders::PlaceOrder {
        let turns = self.turns().await;
        let placed = commands(&turns[self.since..]);
        let [orders::Command::Place(place)] = &placed[..] else {
            panic!("{placed:?}: {:?}", held(&self.driver));
        };
        assert_eq!(given(&mut self.driver), []);
        assert_eq!(order_status(&self.driver), Some(Status::PendingNew));
        assert_eq!(reservations(&self.driver), 1);
        place.clone()
    }

    async fn stage(&mut self) -> orders::PlaceOrder {
        self.stage_for(60_000_000_000).await
    }

    /// A released node with its order's command committed and not yet sent.
    async fn staged(configure: impl FnOnce(&mut Value)) -> (Self, orders::PlaceOrder) {
        let mut stored = Self::with(configure).await.released().await;
        let place = stored.stage().await;
        (stored, place)
    }

    /// Ask the node to send the next command it committed, with no turn before: what it does
    /// after the turn that committed it, however long that turn took.
    async fn dispatch(&mut self) -> Dispatched {
        tokio::time::timeout(LIMIT, self.driver.runner.dispatch())
            .await
            .expect("the dispatch did not end")
            .unwrap()
    }

    /// One turn, with no dispatch after it.
    async fn turn(&mut self, sources: &mut Sources) {
        tokio::time::timeout(LIMIT, turn_only(&mut self.driver, sources))
            .await
            .expect("the turn did not end");
    }

    /// The same turn for one input of a local source.
    async fn turn_of(&mut self, tag: u16, input: Input) {
        let mut sources = Sources::default();
        sources.sources.push(local(tag, [input]));
        self.turn(&mut sources).await;
    }

    /// The place is given to the port and withheld.
    async fn sends(mut self, place: &orders::PlaceOrder) {
        let dispatched = self.dispatch().await;
        assert!(matches!(dispatched, Dispatched::Sent { .. }), "{dispatched:?}");
        self.run().await;
        self.withheld(place.client_order_id).await;
    }

    async fn close(self) {
        self.driver.runner.into_journal().close().await.unwrap();
        self.node.close().await;
    }
}

/// The facts these turns record.
fn facts_of<'a>(
    turns: impl IntoIterator<Item = &'a DurableTurn<CommandData>>,
) -> impl Iterator<Item = &'a Fact> {
    turns
        .into_iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(fact) => Some(fact),
            _ => None,
        })
}

fn approval_requests(turns: &[DurableTurn<CommandData>]) -> impl Iterator<Item = node::ApprovalFact> {
    facts_of(turns).filter_map(|fact| match fact {
        Fact::Approval(request) if request.status == ApprovalStatus::Pending => Some(*request),
        _ => None,
    })
}

/// The orders that the risk check refused: whose, with which check and at which rule's scope.
fn risk_refusals(
    turns: &[DurableTurn<CommandData>],
) -> Vec<(StrategyTag, ClientOrderId, Check, Option<RiskScope>)> {
    facts_of(turns)
        .filter_map(|fact| match fact {
            Fact::RiskRefused {
                strategy,
                client_order_id,
                refusal,
            } => Some((*strategy, *client_order_id, refusal.check, refusal.scope)),
            _ => None,
        })
        .collect()
}

/// The orders that execution closed as never sent.
fn closed_as_never_sent(turns: &[DurableTurn<CommandData>]) -> Vec<ClientOrderId> {
    facts_of(turns)
        .filter_map(|fact| match fact {
            Fact::Order(change) if change.status == orders::Status::NeverSent => Some(change.client_order_id),
            _ => None,
        })
        .collect()
}

/// The orders closed as never sent by the turn that records that the guard answered `code` about
/// `command_id`.
fn closed_on_check(
    turns: &[DurableTurn<CommandData>],
    command_id: CommandId,
    code: node::Code,
) -> Vec<ClientOrderId> {
    checks_of(turns, command_id, code)
        .flat_map(|turn| closed_as_never_sent(std::slice::from_ref(turn)))
        .collect()
}

/// The turns that record that the guard answered `code` about `command_id`.
fn checks_of(
    turns: &[DurableTurn<CommandData>],
    command_id: CommandId,
    code: node::Code,
) -> impl Iterator<Item = &DurableTurn<CommandData>> {
    turns.iter().filter(move |turn| {
        matches!(
            turn.input().payload().0,
            Input::Lifecycle(LifecycleInput::DeliveryCheck {
                command_id: checked,
                code: answered,
                ..
            }) if (checked, answered) == (command_id, code)
        )
    })
}

/// The codes of the refusals these turns record.
fn rejections<'a>(turns: impl IntoIterator<Item = &'a DurableTurn<CommandData>>) -> Vec<node::Code> {
    facts_of(turns)
        .filter_map(|fact| match fact {
            Fact::Rejected(error) => Some(error.code),
            _ => None,
        })
        .collect()
}

/// The orders that controls refused before execution recorded them, each with the decision and the
/// scope that the refusing turn records.
fn unplaced(turns: &[DurableTurn<CommandData>]) -> Vec<(ClientOrderId, DecisionCode, node::Scope)> {
    turns
        .iter()
        .filter_map(|turn| {
            let id = facts_of([turn]).find_map(|fact| match fact {
                Fact::Unplaced { client_order_id } => Some(*client_order_id),
                _ => None,
            })?;
            let evidence = facts_of([turn]).find_map(|fact| match fact {
                Fact::Evidence(evidence) => Some(evidence),
                _ => None,
            })?;
            Some((id, evidence.decision, evidence.scope))
        })
        .collect()
}

/// What became of each approval request, in order.
fn approval_statuses(turns: &[DurableTurn<CommandData>]) -> Vec<ApprovalStatus> {
    facts_of(turns)
        .filter_map(|fact| match fact {
            Fact::Approval(request) => Some(request.status),
            _ => None,
        })
        .collect()
}

fn order_id(number: u8) -> ClientOrderId {
    ClientOrderId::new(format!("order-{number}")).unwrap()
}

/// How many reservations risk holds.
fn reservations<S: Strategy, B: Broker>(driver: &Driver<S, B>) -> usize {
    driver
        .runner
        .node()
        .read(|state| state.get().views().risk.get().reservations().len())
}

fn refusals(turns: &[DurableTurn<CommandData>]) -> Vec<OperatorRefusal> {
    facts_of(turns)
        .filter_map(|fact| match fact {
            Fact::OperatorRefused { refusal, .. } => Some(*refusal),
            _ => None,
        })
        .collect()
}

/// The orders that the journal says a strategy proposed while it was halted and was refused.
fn refused_while_halted(turns: &[DurableTurn<CommandData>]) -> Vec<ClientOrderId> {
    turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Notice(notice) if notice.code == node::Code::TradingHalted => {
                notice.correlation.client_order_id
            }
            _ => None,
        })
        .collect()
}
