//! The admissions of [`super`], over JetStream and PostgreSQL, through the broker the node
//! connects from its `facts` settings. Set `JOURNAL_TEST_DATABASE_URL` and `FACTS_TEST_NATS_URL`.

use std::sync::atomic::{AtomicBool, AtomicU32};
use std::time::Duration;

use async_nats::jetstream::consumer::PullConsumer;
use async_nats::jetstream::{self, Context as JetStream, stream};
use facts_nats::NatsBroker;
use tokio::runtime::Runtime;
use tokio::time::{Instant, timeout, timeout_at};

use super::*;

#[path = "support/link.rs"]
pub(super) mod link;
use link::Link;

const LIMIT: Duration = Duration::from_secs(60);

/// A stream of this test's own, and what passes through the node's brokers.
pub(super) struct Jet {
    pub(super) server: String,
    js: JetStream,
    /// The stream's name and the root of its subjects.
    name: String,
    ack_wait: u64,
    /// Acknowledgements still to fail without reaching the server.
    pub(super) refused: Arc<AtomicU32>,
    attempts: Arc<AtomicU32>,
    /// Keep every delivery from the node.
    held: Arc<AtomicBool>,
    /// Deliveries the node has received.
    received: Arc<AtomicU32>,
    /// Losses of deliveries still to report to the node.
    lost: Arc<AtomicU32>,
}

/// The node's broker, with a hand on its deliveries and acknowledgements.
pub(super) struct Tapped {
    nats: NatsBroker,
    refused: Arc<AtomicU32>,
    attempts: Arc<AtomicU32>,
    held: Arc<AtomicBool>,
    received: Arc<AtomicU32>,
    lost: Arc<AtomicU32>,
}

impl Broker for Tapped {
    type Handle = <NatsBroker as Broker>::Handle;
    type Error = <NatsBroker as Broker>::Error;

    fn poll_delivery(&mut self, context: &mut Context<'_>) -> Poll<Received<Self::Handle>> {
        if self.held.load(Ordering::SeqCst) {
            return Poll::Pending;
        }
        let delivery = self.nats.poll_delivery(context);
        if delivery.is_ready() {
            self.received.fetch_add(1, Ordering::SeqCst);
        }
        delivery
    }

    fn poll_lost(&mut self, context: &mut Context<'_>) -> Poll<()> {
        let injected = self
            .lost
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1));
        if injected.is_ok() {
            return Poll::Ready(());
        }
        self.nats.poll_lost(context)
    }

    fn has_ended(&self) -> bool {
        self.nats.has_ended()
    }

    async fn acknowledge(&mut self, handle: Self::Handle) -> Result<(), Self::Error> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let refused = self
            .refused
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1));
        if refused.is_ok() {
            return Err("the acknowledgement was not sent".into());
        }
        self.nats.acknowledge(handle).await
    }
}

impl Jet {
    async fn new(ack_wait: u64) -> Self {
        let server = std::env::var("FACTS_TEST_NATS_URL").expect("FACTS_TEST_NATS_URL");
        let js = jetstream::new(async_nats::connect(&server).await.unwrap());
        Self {
            server,
            js,
            name: String::new(),
            ack_wait,
            refused: Arc::default(),
            attempts: Arc::default(),
            held: Arc::default(),
            received: Arc::default(),
            lost: Arc::default(),
        }
    }

    fn subject(&self, subject: &str) -> String {
        subject.replacen("facts", &self.name, 1)
    }
}

impl Wire for Jet {
    type Broker = Tapped;

    /// A stream named after the database schema, and the document's subjects moved into it.
    async fn join(&mut self, document: &mut Value, name: &str) {
        self.name = format!("node-app-{name}");
        let _ = self.js.delete_stream(&self.name).await;
        self.js
            .create_stream(stream::Config {
                name: self.name.clone(),
                subjects: vec![format!("{}.>", self.name)],
                ..Default::default()
            })
            .await
            .unwrap();
        document["facts"]["urls"] = json!([self.server]);
        document["facts"]["stream"] = json!(self.name);
        document["facts"]["ack_wait"] = json!(self.ack_wait);
        for publisher in document["facts"]["publishers"].as_array_mut().unwrap() {
            publisher["subject"] = json!(self.subject(publisher["subject"].as_str().unwrap()));
        }
        for endpoint in ["approval", "operator"] {
            document[endpoint]["broker"]["urls"] = json!([self.server]);
            document[endpoint]["subject"] =
                json!(self.subject(document[endpoint]["subject"].as_str().unwrap()));
        }
    }

    async fn publish(&self, subject: &'static str, payload: Vec<u8>) {
        let stored = self.js.publish(self.subject(subject), payload.into()).await;
        stored.unwrap().await.unwrap();
    }

    async fn deliver(&self, driver: &mut Full<Tapped>, subject: &'static str, payload: Vec<u8>) {
        let before = outcomes(driver).len();
        self.publish(subject, payload).await;
        settle(driver, before + 1).await;
    }

    /// Turns run until the delivery's acknowledgement is tried. Nothing here dispatches, so
    /// it does not matter what wakes the node before the delivery has arrived.
    async fn admit<S: Strategy>(
        &self,
        driver: &mut Driver<S, Tapped>,
        subject: &'static str,
        payload: Vec<u8>,
    ) {
        let before = outcomes(driver).len();
        self.publish(subject, payload).await;
        let mut sources = Sources::default();
        timeout(LIMIT, async {
            while outcomes(driver).len() == before {
                let bridge = driver.inbound.as_mut().unwrap();
                bridge.wait_with(&mut driver.runner, &mut sources).await;
                match bridge.turn_with(&mut driver.runner, &mut sources).await {
                    Ok(_) | Err(BridgeError::Acknowledge(_)) => {}
                    Err(error) => panic!("{error:?}"),
                }
            }
        })
        .await
        .expect("the delivery was not admitted");
    }
}

impl Node<Jet> {
    pub(super) async fn jetstream(ack_wait: u64) -> Self {
        Self::on(Jet::new(ack_wait).await).await
    }

    pub(super) fn tapped(&self, nats: NatsBroker) -> Tapped {
        Tapped {
            nats,
            refused: self.stream.refused.clone(),
            attempts: self.stream.attempts.clone(),
            held: self.stream.held.clone(),
            received: self.stream.received.clone(),
            lost: self.stream.lost.clone(),
        }
    }

    /// A broker whose reader runs on a runtime of its own: shutting that down ends the reader for
    /// good.
    pub(super) async fn connect_apart(&self) -> (Runtime, Tapped) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let settings = self.config().inbound().unwrap().clone();
        let connecting = runtime.spawn(async move { crate::facts::connect(&settings).await });
        let nats = timeout(LIMIT, connecting)
            .await
            .expect("the broker did not connect")
            .unwrap()
            .unwrap();
        (runtime, self.tapped(nats))
    }

    /// Have the node's broker report that it lost deliveries, once.
    pub(super) fn lose_deliveries(&self) {
        self.stream.lost.fetch_add(1, Ordering::SeqCst);
    }

    /// Restore a node on a broker connected as the node connects it.
    pub(super) async fn start(&self) -> Full<Tapped> {
        self.start_with(BuyOnce).await
    }

    /// The same with `strategy` as the node's one registration.
    pub(super) async fn start_with<S: Strategy>(&self, strategy: S) -> Driver<S, Tapped> {
        let config = self.config();
        let nats = crate::facts::connect(config.inbound().unwrap()).await.unwrap();
        self.restore_with(self.tapped(nats), strategy).await
    }

    pub(super) async fn trading(&self) -> Full<Tapped> {
        let driver = self.start().await;
        self.trading_on(driver).await
    }

    /// Publishes, and returns once the node's inbound holds the delivery. No turn runs on the
    /// way, so the turns that follow admit it however long the broker took.
    pub(super) async fn hand_over<S: Strategy>(
        &self,
        driver: &mut Driver<S, Tapped>,
        sources: &mut Sources,
        subject: &'static str,
        payload: Vec<u8>,
    ) {
        let before = self.stream.received.load(Ordering::SeqCst);
        self.stream.publish(subject, payload).await;
        timeout(LIMIT, async {
            while self.stream.received.load(Ordering::SeqCst) == before {
                let bridge = driver.inbound.as_mut().unwrap();
                bridge.wait_with(&mut driver.runner, sources).await;
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the delivery did not arrive");
    }

    /// Deliveries the server still waits for an acknowledgement of, and the last it has one of.
    pub(super) async fn consumer(&self) -> (usize, u64) {
        let stream = self.stream.js.get_stream(&self.stream.name).await.unwrap();
        let name = self.config().inbound().unwrap().consumer.clone();
        let mut consumer: PullConsumer = stream.get_consumer(&name).await.unwrap();
        let info = consumer.info().await.unwrap();
        (info.num_ack_pending, info.ack_floor.stream_sequence)
    }

    /// Why the one input of these bytes was parked, and whether that is resolved.
    async fn parked(&mut self, source: &str, payload: &[u8]) -> (String, bool) {
        sqlx::query_as(
            "SELECT reason, alerted_at IS NOT NULL FROM inbox_poison WHERE source = $1 AND payload = $2",
        )
        .bind(source)
        .bind(payload)
        .fetch_one(&mut self.db.owner)
        .await
        .unwrap()
    }

    pub(super) async fn close(self) {
        self.stream.js.delete_stream(&self.stream.name).await.unwrap();
        self.db.close().await;
    }
}

/// Run the node until it has tried to acknowledge `count` deliveries in all.
pub(super) async fn settle<S: Strategy, B: Broker>(driver: &mut Driver<S, B>, count: usize) {
    let mut sources = Sources::default();
    timeout(LIMIT, async {
        while outcomes(driver).len() < count {
            driver.wait(&mut sources).await.unwrap();
            run(driver, &mut sources).await;
        }
    })
    .await
    .expect("the delivery was not acknowledged");
}

/// The sources whose input faults these turns committed.
fn faults(turns: &[DurableTurn<CommandData>]) -> Vec<u16> {
    lifecycle(turns)
        .filter_map(|input| match input {
            LifecycleInput::InputFault { source, .. } => Some(source.get()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_fill_and_its_fee_are_booked_once_through_the_broker() {
    let mut node = Node::jetstream(30_000).await;
    let mut driver = node.trading().await;
    let before = journal(&node, &mut driver).await.len();
    let receipts = node.count("inbox_receipt").await;
    let acknowledged = outcomes(&mut driver).len();
    let fill = envelope("fill-1", "connector", fill("USD"));
    // In its own turn, before any dispatch: shadow delivery would record the order as never
    // sent, and the fill would not be booked.
    node.stream.admit(&mut driver, "facts.connector", fill).await;
    for id in ["fee-a", "fee-b"] {
        let fee = envelope(id, "connector", fee());
        node.stream
            .deliver(&mut driver, "facts.connector.fees", fee)
            .await;
    }

    assert_eq!(outcomes(&mut driver).len(), acknowledged + 3);
    assert_eq!(book(&driver), (Decimal::from(9899), Decimal::from(10), 1));
    assert!(!faulted(&driver));
    let turns = journal(&node, &mut driver).await;
    let admitted: Vec<_> = external(&turns[before..])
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
    assert_eq!(node.count("inbox_receipt").await, receipts + 3);
    // The server has every acknowledgement: three of the trading setup and these three.
    assert_eq!(node.consumer().await, (0, 7));
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_restart_before_the_acknowledgement_gives_the_original_turn() {
    let mut node = Node::jetstream(3_000).await;
    let mut driver = node.trading().await;
    let receipts = node.count("inbox_receipt").await;
    let acknowledged = outcomes(&mut driver).len();
    let (_, floor) = node.consumer().await;
    node.stream.refused.store(1, Ordering::SeqCst);
    let delivery = envelope("fill-1", "connector", fill("USD"));
    // As above, before any dispatch. Its acknowledgement is the one that fails.
    node.stream.admit(&mut driver, "facts.connector", delivery).await;
    let original = recorded(&journal(&node, &mut driver).await, |input| {
        matches!(input, Input::Venue(VenueFact::Execution(_)))
    });
    assert_eq!(outcomes(&mut driver)[acknowledged..], [original]);
    assert_eq!(node.count("inbox_receipt").await, receipts + 1);
    assert_eq!(node.consumer().await, (1, floor));
    driver.runner.into_journal().close().await.unwrap();
    drop(driver.inbound);

    let mut driver = node.start().await;
    let before = journal(&node, &mut driver).await.len();
    settle(&mut driver, 1).await;
    assert_eq!(outcomes(&mut driver), [original]);
    assert_eq!(book(&driver), (Decimal::from(9900), Decimal::from(10), 0));
    let turns = journal(&node, &mut driver).await;
    assert!(external(&turns[before..]).is_empty());
    assert_eq!(node.count("inbox_receipt").await, receipts + 1);
    assert_eq!(node.consumer().await, (0, floor + 1));
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn the_broker_s_wrong_poisoned_and_conflicting_deliveries_are_parked() {
    let mut node = Node::jetstream(3_000).await;
    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    let cases = [
        // The connector's envelope where approvals are published.
        (
            "facts.approvals",
            acknowledged_order("wrong-subject"),
            "approvals",
            APPROVALS,
        ),
        ("facts.connector", b"no envelope".to_vec(), "connector", CONNECTOR),
    ];
    for (subject, payload, publisher, tag) in cases {
        let before = journal(&node, &mut driver).await.len();
        node.stream.deliver(&mut driver, subject, payload.clone()).await;
        let turns = journal(&node, &mut driver).await;
        assert_eq!(turns.len(), before + 1);
        assert_eq!(faults(&turns[before..]), [tag]);
        assert!(faulted(&driver));
        assert_eq!(
            node.parked(publisher, &payload).await,
            ("undecodable".into(), true)
        );
        assert_eq!(outcomes(&mut driver).last(), Some(&Acknowledgement::Parked));
    }
    assert_eq!(node.count("inbox_receipt").await, 0);
    assert_eq!(node.consumer().await, (0, 2));

    let order = acknowledged_order("order-7");
    node.stream
        .deliver(&mut driver, "facts.connector", order.clone())
        .await;
    let mut other: Value = serde_json::from_slice(&order).unwrap();
    other["occurred_at_ms"] = json!(2);
    let other = serde_json::to_vec(&other).unwrap();
    node.stream.publish("facts.connector", other.clone()).await;
    let error = timeout(LIMIT, async {
        let mut sources = Sources::default();
        loop {
            driver.wait(&mut sources).await.unwrap();
            if let Err(error) = driver.step(&mut sources).await {
                break error;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(error.to_string(), "the runner stopped: ReceiptConflict");
    assert_eq!(
        node.parked("connector", &other).await,
        ("conflicting_duplicate".into(), false)
    );
    assert_eq!(node.consumer().await, (1, 3));
    let turns = node.count("journal_turn").await;
    driver.runner.into_journal().close().await.unwrap();
    drop(driver.inbound);

    let mut driver = node.start().await;
    settle(&mut driver, 1).await;
    assert_eq!(outcomes(&mut driver), [Acknowledgement::Parked]);
    assert!(faulted(&driver));
    assert_eq!(
        node.parked("connector", &other).await,
        ("conflicting_duplicate".into(), true)
    );
    // The new run's Start and the fault.
    assert_eq!(node.count("journal_turn").await, turns + 2);
    assert_eq!(node.count("inbox_receipt").await, 1);
    assert_eq!(node.consumer().await, (0, 4));
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn parking_left_unresolved_is_recovered_before_the_redelivery() {
    let mut node = Node::jetstream(2_000).await;
    let payload = envelope("not-a-decision", "approvals", fee());
    let mut driver = node.start().await;
    let mut sources = Sources::default();
    run(&mut driver, &mut sources).await;
    node.stream.publish("facts.approvals", payload.clone()).await;
    timeout(LIMIT, async {
        while node.stream.received.load(Ordering::SeqCst) == 0 {
            driver.wait(&mut sources).await.unwrap();
        }
    })
    .await
    .expect("the delivery did not reach the node");
    // What a process leaves that ends between parking and the fault's commit.
    driver
        .runner
        .journal_mut()
        .park(inbox::Poison {
            delivery: inbox::Delivery {
                source: &Source::new("approvals").unwrap(),
                delivery_id: &EventId::new("not-a-decision").unwrap(),
                payload: &payload,
            },
            reason: inbox::PoisonReason::UnknownType,
        })
        .await
        .unwrap();
    driver.runner.into_journal().close().await.unwrap();
    drop(driver.inbound);

    assert_eq!(node.consumer().await, (1, 0));

    // With the redelivery kept from the node, the fault is the recovery's own.
    node.stream.held.store(true, Ordering::SeqCst);
    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    assert!(outcomes(&mut driver).is_empty());
    assert_eq!(faults(&journal(&node, &mut driver).await), [APPROVALS]);
    assert!(faulted(&driver));
    assert_eq!(
        node.parked("approvals", &payload).await,
        ("unknown_type".into(), true)
    );

    node.stream.held.store(false, Ordering::SeqCst);
    settle(&mut driver, 1).await;
    assert_eq!(outcomes(&mut driver), [Acknowledgement::Parked]);
    assert_eq!(faults(&journal(&node, &mut driver).await), [APPROVALS]);
    assert_eq!(node.consumer().await, (0, 1));
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_dropped_connection_is_a_gap_of_each_publisher_and_a_lost_reader_blocks_until_a_restart() {
    let mut node = Node::jetstream(3_000).await;
    let address = url::Url::parse(&node.stream.server).unwrap();
    let address = format!("{}:{}", address.host_str().unwrap(), address.port().unwrap());
    let link = Link::to(address).await;
    node.document["facts"]["urls"] = json!([format!("nats://127.0.0.1:{}", link.port)]);

    let (runtime, nats) = node.connect_apart().await;
    let mut driver = node.restore(nats).await;
    let mut sources = Sources::default();
    run(&mut driver, &mut sources).await;
    assert!(!driver.runner.sending_blocked());

    let publishers = [CONNECTOR, OPERATORS, APPROVALS];
    let gaps_of = |turns: &[DurableTurn<CommandData>]| {
        let all = gaps(turns);
        publishers.map(|publisher| all.iter().filter(|&&gap| gap == publisher).count())
    };
    link.cut();
    timeout(LIMIT, async {
        while gaps_of(&journal(&node, &mut driver).await).contains(&0) {
            driver.wait(&mut sources).await.unwrap();
            run(&mut driver, &mut sources).await;
        }
    })
    .await
    .expect("a gap of each publisher");
    assert!(holds(&driver, Reason::IngressGap));
    assert!(!driver.status.borrow().source_ended);
    assert!(!driver.runner.sending_blocked());

    // The interruption passes: the same reader delivers again.
    link.restore();
    node.stream
        .deliver(&mut driver, "facts.connector", acknowledged_order("order-1"))
        .await;
    assert!(!driver.status.borrow().source_ended);
    let before = gaps_of(&journal(&node, &mut driver).await);

    runtime.shutdown_background();
    timeout(LIMIT, async {
        loop {
            let now = gaps_of(&journal(&node, &mut driver).await);
            if now.iter().zip(before).all(|(&now, before)| now > before) {
                break;
            }
            driver.wait(&mut sources).await.unwrap();
            run(&mut driver, &mut sources).await;
        }
    })
    .await
    .expect("a gap of each publisher");
    assert!(driver.status.borrow().source_ended);
    assert!(driver.runner.sending_blocked());
    driver.runner.into_journal().close().await.unwrap();
    drop(driver.inbound);

    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    assert!(!driver.status.borrow().source_ended);
    assert!(!driver.runner.sending_blocked());
    node.stream
        .deliver(&mut driver, "facts.connector", acknowledged_order("order-2"))
        .await;
    assert_eq!(node.count("inbox_receipt").await, 2);
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn failing_acknowledgements_are_spaced_by_the_redelivery_delay() {
    const ACK_WAIT: u64 = 500;
    let mut node = Node::jetstream(ACK_WAIT).await;
    // Every acknowledgement fails for the whole run. More of them than `max_deliveries` park
    // nothing: the receipt answers each redelivery first.
    node.stream.refused.store(u32::MAX, Ordering::SeqCst);
    let mut driver = node.start().await;
    let mut sources = Sources::default();
    run(&mut driver, &mut sources).await;
    let turns = node.count("journal_turn").await;

    let start = Instant::now();
    let end = start + Duration::from_secs(4);
    node.stream
        .publish("facts.connector", acknowledged_order("order-1"))
        .await;
    while Instant::now() < end {
        if let Ok(waited) = timeout_at(end, driver.wait(&mut sources)).await {
            waited.unwrap();
            run(&mut driver, &mut sources).await;
        }
    }
    let attempts = node.stream.attempts.load(Ordering::SeqCst);
    let most = start.elapsed().as_millis() / u128::from(ACK_WAIT) + 1;
    assert!(
        attempts >= 3 && u128::from(attempts) <= most,
        "{attempts} attempts, at most {most}"
    );
    assert_eq!(node.count("journal_turn").await, turns + 1);
    assert_eq!(node.count("inbox_receipt").await, 1);
    assert_eq!(node.count("inbox_poison").await, 0);
    assert_eq!(node.consumer().await, (1, 0));
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_broker_that_cannot_be_connected_is_named_without_its_secret() {
    let node = Node::jetstream(3_000).await;
    let settings = node.config().inbound().unwrap().clone();
    let refused = async |settings: &facts_nats::Settings| {
        let error = crate::facts::connect(settings).await.err().unwrap();
        error.to_string()
    };

    let address = url::Url::parse(&node.stream.server).unwrap();
    let address = format!("{}:{}", address.host_str().unwrap(), address.port().unwrap());
    let link = Link::to(address).await;
    link.cut();
    let mut unreachable = settings.clone();
    unreachable.urls = vec![format!("nats://127.0.0.1:{}", link.port)];
    assert_eq!(refused(&unreachable).await, "cannot connect to facts.urls");

    let mut missing = settings.clone();
    missing.stream.push_str("-missing");
    assert_eq!(refused(&missing).await, "cannot connect to facts.stream");

    let secret = settings.secret_file.as_deref().unwrap();
    fs::set_permissions(secret, PermissionsExt::from_mode(0o644)).unwrap();
    assert_eq!(
        refused(&settings).await,
        "missing, empty or unprotected secret for facts.secret_file"
    );
    node.close().await;
}
