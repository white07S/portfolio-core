//! The bridge's `Inbound` contract against [`FactsInbound`] over an in-process broker.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "a test fails by panicking"
)]

mod common;

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::task::{Context, Poll};

use common::{
    A, B, Held, Live, envelope, filled, placed, runner, runner_holding, settings, translate, turns,
};
use contracts::{
    ApprovalDecided, ApprovalScope, CommandId, Envelope, Event, EventId, OperatorCommand, OperatorCommanded,
    OperatorScope, Source, Subject,
};
use facts_nats::{Broker, FactsInbound, Publisher, Received, UNKNOWN_PUBLISHER};
use inbox::PoisonReason;
use node::{Code, Input, LifecycleInput, PrincipalTag, SourceTag, VenueFact};
use node_runtime::{Bridge, BridgeError, Inbound, RunError, Stop, Turned};
use orders::{Applied, Status};

#[derive(Default)]
struct Stored {
    subject: &'static str,
    payload: Vec<u8>,
    delivered: u64,
    acknowledged: bool,
}

/// A stream with one consumer that has one delivery outstanding at a time.
#[derive(Default)]
struct TestBroker {
    stream: Vec<Stored>,
    outstanding: bool,
    refuse_acknowledgement: bool,
    lost: bool,
    ended: bool,
}

impl TestBroker {
    fn publish(&mut self, subject: &'static str, payload: Vec<u8>) {
        self.stream.push(Stored {
            subject,
            payload,
            ..Stored::default()
        });
    }

    /// The acknowledgement wait passes.
    fn expire(&mut self) {
        self.outstanding = false;
    }

    fn pending(&self) -> usize {
        self.stream.iter().filter(|stored| !stored.acknowledged).count()
    }
}

impl Broker for TestBroker {
    type Handle = usize;
    type Error = &'static str;

    fn poll_delivery(&mut self, _: &mut Context<'_>) -> Poll<Received<usize>> {
        let next = self.stream.iter().position(|stored| !stored.acknowledged);
        let (false, Some(index)) = (self.outstanding, next) else {
            return Poll::Pending;
        };
        self.outstanding = true;
        let stored = &mut self.stream[index];
        stored.delivered += 1;
        let sequence = index as u64 + 1;
        Poll::Ready(Received {
            subject: stored.subject.to_owned(),
            payload: stored.payload.clone(),
            sequence,
            published_ns: 1_700_000_000_000_000_000 + sequence,
            delivered: stored.delivered,
            handle: index,
        })
    }

    fn poll_lost(&mut self, _: &mut Context<'_>) -> Poll<()> {
        if std::mem::take(&mut self.lost) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn has_ended(&self) -> bool {
        self.ended
    }

    async fn acknowledge(&mut self, index: usize) -> Result<(), &'static str> {
        if std::mem::take(&mut self.refuse_acknowledgement) {
            return Err("refused");
        }
        self.stream[index].acknowledged = true;
        self.outstanding = false;
        Ok(())
    }
}

type Translate = fn(SourceTag, &Envelope) -> Result<Input, PoisonReason>;
type Facts = FactsInbound<TestBroker, Translate>;

fn bridge(broker: TestBroker) -> Bridge<Facts> {
    let settings = settings();
    let inbound = FactsInbound::new(&settings, broker, translate as Translate).unwrap();
    Bridge::new(inbound, settings.max_deliveries().unwrap())
}

fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

/// A runner whose `Start` is committed.
async fn live() -> Live {
    let mut runner = runner();
    let mut idle = bridge(TestBroker::default());
    idle.turn(&mut runner).await.unwrap();
    runner
}

fn broker(bridge: &mut Bridge<Facts>) -> &mut TestBroker {
    bridge.inbound_mut().broker_mut()
}

/// Take turns until nothing is left to do.
async fn drain(bridge: &mut Bridge<Facts>, runner: &mut Live) {
    while bridge.turn(runner).await.unwrap() != Turned::Idle {}
    // A parked delivery is acknowledged on a turn that does nothing else.
    bridge.turn(runner).await.unwrap();
}

/// The inputs committed after `Start`, as their sources and inputs.
async fn inputs(runner: &mut Live) -> Vec<(SourceTag, Input)> {
    turns(runner.journal_mut())
        .await
        .iter()
        .skip(1)
        .map(|turn| (turn.input().source(), turn.input().payload().0.clone()))
        .collect()
}

fn acknowledged(input: &Input) -> &str {
    match input {
        Input::Venue(VenueFact::Order { client_order_id, .. }) => client_order_id.as_str(),
        other => panic!("not a fact: {other:?}"),
    }
}

fn fault(source: SourceTag, code: Code) -> Input {
    Input::Lifecycle(LifecycleInput::InputFault { source, code })
}

#[test]
fn facts_are_taken_in_stream_order_under_their_publishers_tags() {
    run(async {
        let mut runner = live().await;
        let mut stream = TestBroker::default();
        stream.publish("facts.b", envelope("ord-2", "connector-b"));
        stream.publish("facts.a.fills", envelope("ord-1", "connector-a"));
        let mut bridge = bridge(stream);
        drain(&mut bridge, &mut runner).await;
        let taken = inputs(&mut runner).await;
        let taken: Vec<_> = taken
            .iter()
            .map(|(source, input)| (*source, acknowledged(input)))
            .collect();
        assert_eq!(taken, [(B, "ord-2"), (A, "ord-1")]);
        assert_eq!(broker(&mut bridge).pending(), 0);
    });
}

#[test]
fn a_reordered_pair_is_settled_by_the_order_rules() {
    run(async {
        let held = Rc::new(RefCell::new(Held::new(placed("ord-1"))));
        let mut runner = runner_holding(&held);
        bridge(TestBroker::default()).turn(&mut runner).await.unwrap();
        // The fill is published before the acknowledgement of its order.
        let mut stream = TestBroker::default();
        stream.publish("facts.a", filled("ord-1", "connector-a"));
        stream.publish("facts.a", envelope("ord-1", "connector-a"));
        let mut bridge = bridge(stream);
        drain(&mut bridge, &mut runner).await;
        assert_eq!(inputs(&mut runner).await.len(), 2);
        assert_eq!(broker(&mut bridge).pending(), 0);

        let held = held.borrow();
        assert_eq!(held.applied, [Applied::Changed, Applied::Duplicate]);
        assert_eq!(held.order.status(), Status::Filled);
        assert_eq!(held.order.contradictions(), 0);
    });
}

#[test]
fn a_redelivery_after_a_commit_and_no_acknowledgement_runs_no_second_turn() {
    run(async {
        let mut runner = live().await;
        let mut stream = TestBroker::default();
        stream.publish("facts.a", envelope("ord-1", "connector-a"));
        stream.refuse_acknowledgement = true;
        let mut first = bridge(stream);
        assert!(matches!(
            first.turn(&mut runner).await,
            Err(BridgeError::Acknowledge("refused"))
        ));
        // The process ends there. The next one gets the delivery again.
        let mut stream = std::mem::take(broker(&mut first));
        stream.expire();
        let mut second = bridge(stream);
        drain(&mut second, &mut runner).await;
        assert_eq!(inputs(&mut runner).await.len(), 1);
        assert_eq!(broker(&mut second).pending(), 0);
    });
}

#[test]
fn an_event_published_twice_is_one_delivery() {
    run(async {
        let mut runner = live().await;
        let mut stream = TestBroker::default();
        stream.publish("facts.a", envelope("ord-1", "connector-a"));
        stream.publish("facts.a", envelope("ord-1", "connector-a"));
        let mut bridge = bridge(stream);
        drain(&mut bridge, &mut runner).await;
        assert_eq!(inputs(&mut runner).await.len(), 1);
        assert_eq!(broker(&mut bridge).pending(), 0);
        assert!(runner.journal_mut().inbox.parked.is_empty());
    });
}

#[test]
fn another_event_under_a_used_id_stops_the_runner_unacknowledged() {
    run(async {
        let mut runner = live().await;
        let mut other = envelope("ord-1", "connector-a");
        other.push(b' ');
        let mut stream = TestBroker::default();
        stream.publish("facts.a", envelope("ord-1", "connector-a"));
        stream.publish("facts.a", other);
        let mut bridge = bridge(stream);
        bridge.turn(&mut runner).await.unwrap();
        assert!(matches!(
            bridge.turn(&mut runner).await,
            Err(BridgeError::Run(RunError::Stopped {
                reason: Stop::ReceiptConflict,
                ..
            }))
        ));
        assert_eq!(broker(&mut bridge).pending(), 1);
    });
}

/// Run one delivery on its own and say why it was parked, and under which source.
async fn parked(
    subject: &'static str,
    payload: Vec<u8>,
    delivered_before: u64,
) -> (PoisonReason, String, SourceTag) {
    let mut runner = live().await;
    let mut stream = TestBroker::default();
    stream.publish(subject, payload);
    stream.stream[0].delivered = delivered_before;
    let mut bridge = bridge(stream);
    drain(&mut bridge, &mut runner).await;
    assert_eq!(broker(&mut bridge).pending(), 0, "{subject}");
    let taken = inputs(&mut runner).await;
    let [(_, input)] = taken.as_slice() else {
        panic!("one fault, not {taken:?}");
    };
    let store = runner.journal_mut();
    let (parked, resolved) = &store.inbox.parked[0];
    assert!(*resolved);
    let tag = bridge.inbound_mut().source(&parked.source);
    assert_eq!(*input, fault(tag, Code::InvalidInput));
    (parked.reason, parked.source.as_str().to_owned(), tag)
}

#[test]
fn what_cannot_be_applied_is_parked_committed_as_a_fault_and_acknowledged() {
    run(async {
        let unknown = (
            PoisonReason::Undecodable,
            UNKNOWN_PUBLISHER.to_owned(),
            SourceTag::new(0),
        );
        // A subject nobody has, and one that only starts like a publisher's.
        for subject in ["facts.c", "facts.ab"] {
            assert_eq!(
                parked(subject, envelope("ord-1", "connector-a"), 0).await,
                unknown
            );
        }
        // The envelope names another publisher than the one that may publish there.
        assert_eq!(
            parked("facts.a", envelope("ord-1", "connector-b"), 0).await,
            (PoisonReason::Undecodable, "connector-a".to_owned(), A)
        );
        assert_eq!(
            parked("facts.a", b"{".to_vec(), 0).await,
            (PoisonReason::Undecodable, "connector-a".to_owned(), A)
        );
        // Three failed attempts are the limit of these settings.
        assert_eq!(
            parked("facts.a", envelope("ord-1", "connector-a"), 3).await,
            (PoisonReason::MaxDeliveries, "connector-a".to_owned(), A)
        );
    });
}

#[test]
fn a_lost_link_is_a_gap_of_every_publisher() {
    let mut bridge = bridge(TestBroker::default());
    let mut context = Context::from_waker(std::task::Waker::noop());
    let inbound = bridge.inbound_mut();
    assert_eq!(inbound.poll_gap(&mut context), Poll::Pending);
    inbound.broker_mut().lost = true;
    assert_eq!(inbound.poll_gap(&mut context), Poll::Ready(A));
    assert_eq!(inbound.poll_gap(&mut context), Poll::Ready(B));
    assert_eq!(inbound.poll_gap(&mut context), Poll::Pending);
    assert!(!inbound.source_ended());
    inbound.broker_mut().ended = true;
    assert!(inbound.source_ended());
}

const APPROVALS: SourceTag = SourceTag::new(9);
const OPERATORS: SourceTag = SourceTag::new(10);

fn with_approvals(from: SourceTag, envelope: &Envelope) -> Result<Input, PoisonReason> {
    if from == APPROVALS {
        return approval_http::approval_input(APPROVALS, from, envelope);
    }
    if from == OPERATORS {
        return operator_http::operator_input(OPERATORS, from, envelope);
    }
    translate(from, envelope)
}

/// An approval envelope goes the way of every fact, and one published twice is admitted once.
#[test]
fn an_approval_published_twice_is_admitted_once() {
    let decided = Envelope {
        id: EventId::new("approval-0001").unwrap(),
        occurred_at_ms: 1_700_000_000_000,
        source: Source::new("approvals").unwrap(),
        subject: Subject::new("facts.approvals").unwrap(),
        event: Event::ApprovalDecided(ApprovalDecided {
            request_id: CommandId::new("approval-1").unwrap(),
            approved: true,
            scope: ApprovalScope::Node {},
            principal: 1,
            expires_at_ns: 1_700_000_300_000_000_000,
        }),
    }
    .encode()
    .unwrap()
    .into_bytes();
    run(async {
        let mut runner = live().await;
        let mut settings = settings();
        settings.publishers.push(Publisher {
            name: "approvals".to_owned(),
            subject: "facts.approvals".to_owned(),
            source_tag: 9,
        });
        let mut broker_with = TestBroker::default();
        broker_with.publish("facts.approvals", decided.clone());
        broker_with.publish("facts.approvals", decided);
        // The same bytes from a connector are not an approval.
        broker_with.publish("facts.a", envelope("ord-1", "connector-a"));
        let inbound = FactsInbound::new(&settings, broker_with, with_approvals as Translate).unwrap();
        let mut bridge = Bridge::new(inbound, settings.max_deliveries().unwrap());
        drain(&mut bridge, &mut runner).await;
        assert_eq!(broker(&mut bridge).pending(), 0);
        let admitted: Vec<_> = inputs(&mut runner)
            .await
            .into_iter()
            .filter_map(|(source, input)| match input {
                Input::Approval(approval) => Some((source, approval.principal)),
                _ => None,
            })
            .collect();
        assert_eq!(admitted, [(APPROVALS, PrincipalTag(1))]);
    });
}

/// A command envelope goes the way of every fact, and one published twice is admitted once.
#[test]
fn an_operator_command_published_twice_is_admitted_once() {
    let commanded = Envelope {
        id: EventId::new("operator-0001").unwrap(),
        occurred_at_ms: 1_700_000_000_000,
        source: Source::new("operators").unwrap(),
        subject: Subject::new("facts.operators").unwrap(),
        event: Event::OperatorCommand(OperatorCommanded {
            command_id: CommandId::new("op-1").unwrap(),
            principal: 2,
            expires_at_ms: 1_700_000_060_000,
            command: OperatorCommand::Halt {
                scope: OperatorScope::Node,
            },
        }),
    }
    .encode()
    .unwrap()
    .into_bytes();
    run(async {
        let mut runner = live().await;
        let mut settings = settings();
        settings.publishers.push(Publisher {
            name: "operators".to_owned(),
            subject: "facts.operators".to_owned(),
            source_tag: 10,
        });
        let mut broker_with = TestBroker::default();
        broker_with.publish("facts.operators", commanded.clone());
        broker_with.publish("facts.operators", commanded);
        // The same bytes from a connector are not a command.
        broker_with.publish("facts.a", envelope("ord-1", "connector-a"));
        let inbound = FactsInbound::new(&settings, broker_with, with_approvals as Translate).unwrap();
        let mut bridge = Bridge::new(inbound, settings.max_deliveries().unwrap());
        drain(&mut bridge, &mut runner).await;
        assert_eq!(broker(&mut bridge).pending(), 0);
        let admitted: Vec<_> = inputs(&mut runner)
            .await
            .into_iter()
            .filter_map(|(source, input)| match input {
                Input::Operator(command) => Some((source, command.principal)),
                _ => None,
            })
            .collect();
        assert_eq!(admitted, [(OPERATORS, PrincipalTag(2))]);
    });
}
