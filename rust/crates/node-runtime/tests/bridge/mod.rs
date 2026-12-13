//! The inbox admission bridge: redelivery, conflict, poison and recovery.

use super::lifecycle::{restored, store_of};
use super::*;

use std::num::NonZeroU32;

use contracts::{EventId, Source};
use inbox::{Delivery, InboxStore, Lookup, Parked, Poison, PoisonHandler, PoisonReason, ReceiptRef};

/// The inbox half of the fake store. The in-memory journal compares a receipt's input.
#[derive(Default)]
pub(crate) struct Shelf {
    /// Parked inputs and whether each is resolved.
    parked: Vec<(Parked, bool)>,
    /// The identities and bytes held for an append, with their keys.
    held: Vec<(EventId, SourceKey, Vec<u8>)>,
    fail_park: bool,
    fail_resolve: bool,
}

impl Shelf {
    fn find(&mut self, poison: Poison<'_>) -> Option<&mut (Parked, bool)> {
        self.parked.iter_mut().find(|(parked, _)| {
            parked.delivery_id == *poison.delivery.delivery_id
                && parked.payload == poison.delivery.payload
                && parked.reason == poison.reason
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Down;

impl PoisonHandler for Store {
    type Error = Down;
    async fn park(&mut self, poison: Poison<'_>) -> Result<(), Down> {
        if std::mem::take(&mut self.inbox.fail_park) {
            return Err(Down);
        }
        if self.inbox.find(poison).is_none() {
            let parked = Parked {
                source: poison.delivery.source.clone(),
                delivery_id: poison.delivery.delivery_id.clone(),
                payload: poison.delivery.payload.to_vec(),
                reason: poison.reason,
            };
            self.inbox.parked.push((parked, false));
        }
        Ok(())
    }
    async fn alert(&mut self, poison: Poison<'_>) -> Result<(), Down> {
        if std::mem::take(&mut self.inbox.fail_resolve) {
            return Err(Down);
        }
        self.inbox.find(poison).ok_or(Down)?.1 = true;
        Ok(())
    }
}

impl InboxStore for Store {
    type Key = SourceKey;
    type Original = (journal::TurnId, RecordSeq);
    fn hold(
        &mut self,
        source_tag: u16,
        reference: ReceiptRef,
        delivery: Delivery<'_>,
    ) -> Result<SourceKey, Down> {
        assert_eq!(source_tag, FEED.get());
        let digit = [b'0' + reference.0[0]];
        let key = SourceKey::new(std::str::from_utf8(&digit).map_err(|_| Down)?).map_err(|_| Down)?;
        self.inbox
            .held
            .push((delivery.delivery_id.clone(), key, delivery.payload.to_vec()));
        Ok(key)
    }
    async fn lookup(
        &mut self,
        source_tag: u16,
        delivery: Delivery<'_>,
    ) -> Result<Lookup<Self::Original>, Down> {
        let turns = history_turns(self);
        let recorded = self.inbox.held.iter().find_map(|(id, key, payload)| {
            let turn = turns.iter().find(|turn| {
                id == delivery.delivery_id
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
    async fn resolved(&mut self, delivery: Delivery<'_>) -> Result<bool, Down> {
        Ok(self.inbox.parked.iter().any(|(parked, resolved)| {
            *resolved && parked.delivery_id == *delivery.delivery_id && parked.payload == delivery.payload
        }))
    }
    async fn unresolved(&mut self) -> Result<Option<Parked>, Down> {
        Ok(self
            .inbox
            .parked
            .iter()
            .find(|(_, resolved)| !resolved)
            .map(|(parked, _)| parked.clone()))
    }
}

struct Message {
    source: Source,
    id: EventId,
    payload: &'static str,
    reference: u8,
    failed: u32,
}

/// The payload is the operator command's id; "?" cannot be read.
fn message(reference: u8, payload: &'static str) -> Message {
    Message {
        source: Source::new("example-feed").unwrap(),
        id: EventId::new(format!("event-{reference}")).unwrap(),
        payload,
        reference,
        failed: 0,
    }
}

#[derive(Default)]
struct Transport {
    messages: VecDeque<Message>,
    gaps: VecDeque<SourceTag>,
    acknowledged: Vec<(u8, Acknowledgement)>,
    fail_acknowledge: bool,
    ended: bool,
}

impl Inbound for Transport {
    type Message = Message;
    type Error = Down;
    fn poll_message(&mut self, _: &mut Context<'_>) -> Poll<Message> {
        self.messages.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        self.gaps.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
    fn source_ended(&self) -> bool {
        self.ended
    }
    fn delivery<'a>(&self, message: &'a Message) -> Delivery<'a> {
        Delivery {
            source: &message.source,
            delivery_id: &message.id,
            payload: message.payload.as_bytes(),
        }
    }
    fn reference(&self, message: &Message) -> ReceiptRef {
        ReceiptRef([message.reference; 16])
    }
    fn failed_deliveries(&self, message: &Message) -> u32 {
        message.failed
    }
    fn source(&self, _: &Source) -> SourceTag {
        FEED
    }
    fn decode(&mut self, delivery: Delivery<'_>) -> Result<Input, PoisonReason> {
        match std::str::from_utf8(delivery.payload) {
            Ok("?") | Err(_) => Err(PoisonReason::Undecodable),
            Ok("new-version") => Err(PoisonReason::UnknownVersion),
            Ok("new-type") => Err(PoisonReason::UnknownType),
            Ok("start") => Ok(Input::Lifecycle(LifecycleInput::Start)),
            Ok(id) => Ok(operator(id)),
        }
    }
    async fn acknowledge(&mut self, message: Message, outcome: Acknowledgement) -> Result<(), Down> {
        if std::mem::take(&mut self.fail_acknowledge) {
            return Err(Down);
        }
        self.acknowledged.push((message.reference, outcome));
        Ok(())
    }
}

fn bridge(messages: impl IntoIterator<Item = Message>) -> Bridge<Transport> {
    let transport = Transport {
        messages: messages.into_iter().collect(),
        acknowledged: Vec::with_capacity(8),
        ..Transport::default()
    };
    Bridge::new(transport, NonZeroU32::new(3).unwrap())
}

fn step(bridge: &mut Bridge<Transport>, runner: &mut Subject) -> Result<Turned, BridgeError<Down, Down>> {
    run(bridge.turn(runner))
}

fn recorded(turn: u64, end: u64) -> Acknowledgement {
    Acknowledgement::Recorded {
        turn: journal::TurnId::new(RecordSeq::new(turn).unwrap()).unwrap(),
        end: RecordSeq::new(end).unwrap(),
    }
}

fn fault(code: Code) -> Input {
    Input::Lifecycle(LifecycleInput::InputFault { source: FEED, code })
}

fn last_input(runner: &mut Subject<impl Release<u32>>) -> Input {
    history(runner).pop().unwrap().payload().0.clone()
}

#[test]
fn a_delivery_is_acknowledged_after_its_turn_and_a_redelivery_with_the_original() {
    let mut runner = runner();
    let mut bridge = bridge([message(1, "a"), message(1, "a")]);
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(matches!(
        step(&mut bridge, &mut runner),
        Err(BridgeError::Run(RunError::NotCommitted(_)))
    ));
    assert!(bridge.inbound_mut().acknowledged.is_empty());
    step(&mut bridge, &mut runner).unwrap();
    assert_eq!(step(&mut bridge, &mut runner).unwrap(), Turned::Idle);
    assert_eq!(
        bridge.inbound_mut().acknowledged,
        [(1, recorded(4, 5)), (1, recorded(4, 5))]
    );
    assert_eq!(installed(&runner), (2, 5));
}

#[test]
fn a_failed_acknowledgement_leaves_the_commit_for_the_redelivery() {
    let mut runner = runner();
    let mut bridge = bridge([message(1, "a")]);
    bridge.inbound_mut().fail_acknowledge = true;
    assert!(matches!(
        step(&mut bridge, &mut runner),
        Err(BridgeError::Acknowledge(Down))
    ));
    bridge.inbound_mut().messages.push_back(message(1, "a"));
    assert_eq!(step(&mut bridge, &mut runner).unwrap(), Turned::Idle);
    assert_eq!(bridge.inbound_mut().acknowledged, [(1, recorded(4, 5))]);
}

#[test]
fn nothing_is_taken_before_the_start_is_committed() {
    let (mut runner, _) = unstarted();
    let mut bridge = bridge([message(1, "a")]);
    step(&mut bridge, &mut runner).unwrap();
    assert_eq!(bridge.inbound_mut().messages.len(), 1);
    run(bridge.wait(&mut runner));
    step(&mut bridge, &mut runner).unwrap();
    assert_eq!(bridge.inbound_mut().acknowledged.len(), 1);
}

#[test]
fn a_poison_input_is_parked_committed_as_a_fault_and_acknowledged() {
    let mut exhausted = message(3, "c");
    exhausted.failed = 3;
    let unreadable = [message(1, "?"), message(4, "new-version"), message(5, "new-type")];
    for poison in unreadable.into_iter().chain([message(2, "start"), exhausted]) {
        let mut runner = runner();
        let mut bridge = bridge([poison]);
        step(&mut bridge, &mut runner).unwrap();
        assert_eq!(last_input(&mut runner), fault(Code::InvalidInput));
        let turn = history_turns(runner.journal_mut()).pop().unwrap();
        assert!(turn.outputs().iter().any(|record| matches!(
            record.payload(),
            OutputData::HoldRequest(request) if request.reason == Reason::Fault(Code::InvalidInput)
                && request.restriction == Restriction::Halt
        )));
        assert!(runner.journal_mut().inbox.parked[0].1);
        assert_eq!(bridge.inbound_mut().acknowledged[0].1, Acknowledgement::Parked);
        assert_eq!(step(&mut bridge, &mut runner).unwrap(), Turned::Idle);
    }
}

#[test]
fn a_poison_input_is_not_acknowledged_until_parked_committed_and_resolved() {
    let mut runner = runner();
    let mut bridge = bridge([message(1, "?")]);
    runner.journal_mut().inbox.fail_park = true;
    assert!(matches!(
        step(&mut bridge, &mut runner),
        Err(BridgeError::Store(Down))
    ));
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(step(&mut bridge, &mut runner).is_err());
    runner.journal_mut().inbox.fail_resolve = true;
    assert!(matches!(
        step(&mut bridge, &mut runner),
        Err(BridgeError::Store(Down))
    ));
    assert!(bridge.inbound_mut().acknowledged.is_empty());
    step(&mut bridge, &mut runner).unwrap();
    assert_eq!(bridge.inbound_mut().acknowledged, [(1, Acknowledgement::Parked)]);
    // One fault, though resolving it failed once.
    assert_eq!(history(&mut runner).len(), 2);
}

/// A new process on the store that `runner` leaves behind.
fn restarted(runner: Subject) -> Subject {
    let mut store = store_of(runner);
    let node = restored(&mut store, RestoreFrom::Genesis).unwrap();
    Runner::try_new(
        node,
        Counting,
        store,
        Wound(Rc::new(Cell::new(100))),
        Released(Vec::new()),
        config(OUTPUTS),
    )
    .unwrap()
}

#[test]
fn a_conflict_stops_the_runner_and_a_restored_one_commits_its_fault() {
    let mut runner = runner();
    let mut first = bridge([message(1, "a"), message(1, "b")]);
    step(&mut first, &mut runner).unwrap();
    assert!(matches!(
        step(&mut first, &mut runner),
        Err(BridgeError::Run(RunError::Stopped {
            reason: Stop::ReceiptConflict,
            ..
        }))
    ));
    assert_eq!(first.inbound_mut().acknowledged.len(), 1);
    let (parked, resolved) = &runner.journal_mut().inbox.parked[0];
    assert_eq!(
        (parked.reason, *resolved),
        (PoisonReason::ConflictingDuplicate, false)
    );

    // A new process: the store survives, the transport delivers the conflict again.
    let mut runner = restarted(runner);
    let mut second = bridge([message(1, "b")]);
    for _ in 0..3 {
        step(&mut second, &mut runner).unwrap();
    }
    assert_eq!(last_input(&mut runner), fault(Code::DuplicateConflict));
    assert!(runner.journal_mut().inbox.parked[0].1);
    assert_eq!(second.inbound_mut().acknowledged, [(1, Acknowledgement::Parked)]);
}

/// Below the retry limit of three, and at it.
const ATTEMPTS: [u32; 2] = [0, 3];

fn attempted(reference: u8, payload: &'static str, failed: u32) -> Message {
    Message {
        failed,
        ..message(reference, payload)
    }
}

#[test]
fn a_recorded_identity_with_the_same_bytes_is_acknowledged_with_the_original() {
    for failed in ATTEMPTS {
        let mut runner = runner();
        let mut bridge = bridge([message(1, "a"), attempted(1, "a", failed)]);
        step(&mut bridge, &mut runner).unwrap();
        assert_eq!(step(&mut bridge, &mut runner).unwrap(), Turned::Idle);
        assert_eq!(
            bridge.inbound_mut().acknowledged,
            [(1, recorded(4, 5)), (1, recorded(4, 5))]
        );
        assert!(runner.journal_mut().inbox.parked.is_empty());
    }
}

#[test]
fn a_recorded_identity_with_other_bytes_stops_the_runner_whether_or_not_they_decode() {
    for (payload, failed) in ["b", "?"].into_iter().flat_map(|p| ATTEMPTS.map(|f| (p, f))) {
        let mut runner = runner();
        let mut bridge = bridge([message(1, "a"), attempted(1, payload, failed)]);
        step(&mut bridge, &mut runner).unwrap();
        assert!(matches!(
            step(&mut bridge, &mut runner),
            Err(BridgeError::Run(RunError::Stopped {
                reason: Stop::ReceiptConflict,
                ..
            }))
        ));
        let (parked, resolved) = &runner.journal_mut().inbox.parked[0];
        assert_eq!(
            (parked.reason, parked.payload.as_slice(), *resolved),
            (PoisonReason::ConflictingDuplicate, payload.as_bytes(), false)
        );
        assert_eq!(bridge.inbound_mut().acknowledged, [(1, recorded(4, 5))]);
        assert_eq!(history(&mut runner).len(), 2);
    }
}

#[test]
fn a_resolved_conflict_delivered_again_is_acknowledged_as_parked() {
    for (payload, failed) in ["b", "?"].into_iter().flat_map(|p| ATTEMPTS.map(|f| (p, f))) {
        let mut runner = runner();
        let mut first = bridge([message(1, "a"), message(1, payload)]);
        step(&mut first, &mut runner).unwrap();
        assert!(step(&mut first, &mut runner).is_err());

        // A restored node commits the fault before the transport delivers the conflict again.
        let mut runner = restarted(runner);
        let mut second = bridge([]);
        for _ in 0..3 {
            step(&mut second, &mut runner).unwrap();
        }
        assert!(runner.journal_mut().inbox.parked[0].1);
        let turns = history(&mut runner).len();

        second
            .inbound_mut()
            .messages
            .push_back(attempted(1, payload, failed));
        assert_eq!(step(&mut second, &mut runner).unwrap(), Turned::Idle);
        assert_eq!(second.inbound_mut().acknowledged, [(1, Acknowledgement::Parked)]);
        assert_eq!(runner.journal_mut().inbox.parked.len(), 1);
        assert_eq!(runner.stopped(), None);
        assert_eq!(history(&mut runner).len(), turns);
    }
}

#[test]
fn undecodable_bytes_with_no_receipt_are_poison() {
    for (failed, reason) in ATTEMPTS
        .into_iter()
        .zip([PoisonReason::Undecodable, PoisonReason::MaxDeliveries])
    {
        let mut runner = runner();
        let mut bridge = bridge([attempted(1, "?", failed)]);
        step(&mut bridge, &mut runner).unwrap();
        assert_eq!(runner.journal_mut().inbox.parked[0].0.reason, reason);
        assert_eq!(last_input(&mut runner), fault(Code::InvalidInput));
        assert_eq!(bridge.inbound_mut().acknowledged, [(1, Acknowledgement::Parked)]);
    }
}

#[test]
fn a_transport_that_has_ended_blocks_sending_for_the_life_of_the_runner() {
    let mut runner = runner();
    let mut bridge = bridge([]);
    step(&mut bridge, &mut runner).unwrap();
    assert!(!runner.sending_blocked());

    bridge.inbound_mut().ended = true;
    step(&mut bridge, &mut runner).unwrap();
    assert!(runner.sending_blocked());
    // Another transport in the same runner does not lift it.
    bridge.inbound_mut().ended = false;
    step(&mut bridge, &mut runner).unwrap();
    assert!(runner.sending_blocked());
}

const LOCAL: SourceTag = SourceTag::new(8);

fn wait_once(
    bridge: &mut Bridge<Transport>,
    runner: &mut Subject<impl Release<u32>>,
    local: &mut Feed,
) -> Poll<()> {
    pin!(bridge.wait_with(runner, local)).poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn ready_sources_rotate_across_turns_with_one_ingress_slot() {
    let (mut runner, _) = unstarted_with(
        Released(Vec::new()),
        Config {
            ingress: NonZeroUsize::MIN,
            ..config(OUTPUTS)
        },
    );
    let mut bridge = bridge([message(1, "first"), message(2, "second"), message(3, "third")]);
    let mut local = Feed::default();
    run(bridge.turn_with(&mut runner, &mut local)).unwrap(); // Start
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert_eq!(last_input(&mut runner), operator("first"));

    // Both sides are now ready. The local adapter supplies two sources in rotation.
    for (source, id) in [(LOCAL, "a"), (OWN, "b"), (LOCAL, "c"), (OWN, "d")] {
        local
            .inputs
            .push_back(External::new(source, None, operator(id)).unwrap());
    }
    for (id, acknowledgements) in [
        ("a", 1),
        ("second", 2),
        ("b", 2),
        ("third", 3),
        ("c", 3),
        ("d", 3),
    ] {
        assert!(wait_once(&mut bridge, &mut runner, &mut local).is_ready());
        run(bridge.turn_with(&mut runner, &mut local)).unwrap();
        assert_eq!(last_input(&mut runner), operator(id));
        assert_eq!(bridge.inbound_mut().acknowledged.len(), acknowledgements);
    }
}

#[test]
fn a_full_queue_still_reports_gaps_and_permanent_loss_on_either_side() {
    for source in [LOCAL, FEED] {
        let mut runner = runner();
        let mut bridge = bridge([]);
        let mut local = feed(&["a", "b", "c"]);
        // Two inputs fill ingress during the append of the first.
        run(bridge.turn_with(&mut runner, &mut local)).unwrap();
        assert!(local.inputs.is_empty());
        bridge.inbound_mut().messages.push_back(message(1, "broker"));
        if source == LOCAL {
            local.gaps.push_back(source);
            local.ended = true;
        } else {
            bridge.inbound_mut().gaps.push_back(source);
            bridge.inbound_mut().ended = true;
        }
        run(bridge.turn_with(&mut runner, &mut local)).unwrap();
        assert_eq!(
            last_input(&mut runner),
            Input::Lifecycle(LifecycleInput::IngressGap { source })
        );
        local.ended = false;
        bridge.inbound_mut().ended = false;
        for id in ["b", "c", "broker"] {
            assert!(bridge.inbound_mut().acknowledged.is_empty());
            run(bridge.turn_with(&mut runner, &mut local)).unwrap();
            assert_eq!(last_input(&mut runner), operator(id));
            assert!(runner.sending_blocked());
        }
        assert_eq!(bridge.inbound_mut().acknowledged.len(), 1);
    }
}

#[test]
fn cancelling_a_wait_loses_neither_local_inputs_nor_deliveries() {
    let mut runner = runner();
    let mut bridge = bridge([]);
    let mut local = Feed::default();
    assert_eq!(
        run(bridge.turn_with(&mut runner, &mut local)).unwrap(),
        Turned::Idle
    );
    assert!(wait_once(&mut bridge, &mut runner, &mut local).is_pending());
    // The local key is the same as the receipt's, but under another source.
    let key = SourceKey::new("1").unwrap();
    local
        .inputs
        .push_back(External::new(LOCAL, Some(key), operator("local")).unwrap());
    assert!(wait_once(&mut bridge, &mut runner, &mut local).is_ready());
    assert!(local.inputs.is_empty());
    bridge.inbound_mut().messages.push_back(message(1, "broker"));
    assert!(wait_once(&mut bridge, &mut runner, &mut local).is_ready());
    assert!(bridge.inbound_mut().messages.is_empty());
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert_eq!(last_input(&mut runner), operator("local"));
    assert!(bridge.inbound_mut().acknowledged.is_empty());
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert_eq!(last_input(&mut runner), operator("broker"));
    assert_eq!(bridge.inbound_mut().acknowledged, [(1, recorded(6, 7))]);
}

struct Report(Option<Input>);

impl Release<u32> for Report {
    fn destination(&self, _: &OutputData<u32>) -> Option<Destination> {
        None
    }
    fn release(&mut self, _: &DurableTurn<u32>) {}
    fn poll_report(&mut self, _: &mut Context<'_>) -> Poll<()> {
        self.0.as_ref().map_or(Poll::Pending, |_| Poll::Ready(()))
    }
    fn take_report(&mut self) -> Option<Input> {
        self.0.take()
    }
}

#[test]
fn a_send_result_wakes_the_wait_and_its_timer_leaves_the_receipt_outstanding() {
    let (mut runner, clock) = unstarted_with(Report(None), config(OUTPUTS));
    let mut bridge = bridge([]);
    let mut local = Feed::default();
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert!(wait_once(&mut bridge, &mut runner, &mut local).is_pending());
    let result = Input::Venue(VenueFact::CommandDelivery {
        command_id: CommandId::new("command-1").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        outcome: orders::CommandOutcome::Success,
    });
    runner.release_mut().0 = Some(result.clone());
    assert!(wait_once(&mut bridge, &mut runner, &mut local).is_ready());
    bridge.inbound_mut().messages.push_back(message(1, "broker"));
    local.inputs.push_back(arrival("local", operator("local")));
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert_eq!(last_input(&mut runner), result);
    assert!(bridge.inbound_mut().acknowledged.is_empty());
    clock.0.set(110);
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert!(matches!(last_input(&mut runner), Input::Timer(_)));
    assert!(bridge.inbound_mut().acknowledged.is_empty());
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert_eq!(last_input(&mut runner), operator("broker"));
    assert_eq!(bridge.inbound_mut().acknowledged.len(), 1);
}

#[test]
fn a_retried_not_applied_delivery_is_recorded_once_with_its_original_bytes() {
    let mut runner = runner();
    let mut bridge = bridge([message(1, "refuse"), message(1, "refuse")]);
    let mut local = feed(&["local"]);
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(matches!(
        run(bridge.turn_with(&mut runner, &mut local)),
        Err(BridgeError::Run(RunError::NotCommitted(_)))
    ));
    assert!(bridge.inbound_mut().acknowledged.is_empty());
    assert_eq!(history(&mut runner).len(), 1);
    assert_eq!(bridge.inbound_mut().messages.len(), 1);
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    let turn = history_turns(runner.journal_mut()).pop().unwrap();
    let key = SourceKey::new("1").unwrap();
    assert_eq!(turn.input().source_key(), Some(key));
    assert_eq!(turn.input().payload().0, operator("refuse"));
    assert_eq!(turn.footer().disposition, Disposition::NotApplied);
    assert!(!turn.outputs().is_empty());
    let original = recorded(turn.input().seq().get(), turn.footer().end.get());
    assert_eq!(bridge.inbound_mut().acknowledged, [(1, original)]);
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    assert_eq!(last_input(&mut runner), operator("local"));
    assert_eq!(bridge.inbound_mut().acknowledged, [(1, original), (1, original)]);
    assert_eq!(history(&mut runner).len(), 3);
    assert_eq!(
        runner.journal_mut().inbox.held,
        [(message(1, "refuse").id, key, b"refuse".to_vec())]
    );
}

#[test]
fn a_receipt_conflict_on_the_held_delivery_parks_it() {
    let mut runner = runner();
    // The journal knows this source and key, but the inbox has no transport receipt.
    committed(turn(&mut runner, &mut feed(&["1"])));
    let delivery = message(1, "broker");
    let expected = Parked {
        source: delivery.source.clone(),
        delivery_id: delivery.id.clone(),
        payload: delivery.payload.as_bytes().to_vec(),
        reason: PoisonReason::ConflictingDuplicate,
    };
    let mut bridge = bridge([delivery]);
    assert!(matches!(
        step(&mut bridge, &mut runner),
        Err(BridgeError::Run(RunError::Stopped {
            reason: Stop::ReceiptConflict,
            cause: Some(StoreError::ReceiptConflict { index: 0 }),
        }))
    ));
    assert_eq!(runner.stopped(), Some(Stop::ReceiptConflict));
    assert_eq!(runner.journal_mut().inbox.parked, [(expected, false)]);
    assert!(bridge.inbound_mut().acknowledged.is_empty());
}

#[test]
fn a_local_receipt_conflict_does_not_park_the_held_delivery() {
    let mut runner = runner();
    let mut bridge = bridge([]);
    let mut local = queued([arrival("a", operator("a")), arrival("a", operator("other"))]);
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    bridge.inbound_mut().messages.push_back(message(1, "broker"));
    assert!(matches!(
        run(bridge.turn_with(&mut runner, &mut local)),
        Err(BridgeError::Run(RunError::Stopped {
            reason: Stop::ReceiptConflict,
            ..
        }))
    ));
    assert!(runner.journal_mut().inbox.parked.is_empty());
    assert!(bridge.inbound_mut().acknowledged.is_empty());
}

#[test]
fn either_gap_wakes_an_idle_wait_without_an_input() {
    let mut runner = runner();
    let mut bridge = bridge([]);
    let mut local = Feed::default();
    run(bridge.turn_with(&mut runner, &mut local)).unwrap();
    for source in [LOCAL, FEED] {
        assert!(wait_once(&mut bridge, &mut runner, &mut local).is_pending());
        if source == LOCAL {
            local.gaps.push_back(source);
        } else {
            bridge.inbound_mut().gaps.push_back(source);
        }
        assert!(wait_once(&mut bridge, &mut runner, &mut local).is_ready());
        assert!(runner.sending_blocked());
        run(bridge.turn_with(&mut runner, &mut local)).unwrap();
        assert_eq!(
            last_input(&mut runner),
            Input::Lifecycle(LifecycleInput::IngressGap { source })
        );
        assert!(!runner.sending_blocked());
    }
}

#[test]
fn a_pending_append_finished_by_shutdown_is_acknowledged_on_redelivery() {
    let mut runner = runner();
    let mut first = bridge([message(1, "broker")]);
    let mut local = feed(&["local"]);
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(matches!(
        run(first.turn_with(&mut runner, &mut local)),
        Err(BridgeError::Run(RunError::NotCommitted(_)))
    ));
    run(runner.shutdown(std::future::pending(), async |_| {})).unwrap();
    assert!(first.inbound_mut().acknowledged.is_empty());
    let mut runner = restarted(runner);
    let mut second = bridge([message(1, "broker")]);
    run(second.turn_with(&mut runner, &mut local)).unwrap(); // Start
    assert_eq!(
        run(second.turn_with(&mut runner, &mut local)).unwrap(),
        Turned::Idle
    );
    assert_eq!(second.inbound_mut().acknowledged, [(1, recorded(4, 5))]);
    assert_eq!(history(&mut runner).len(), 4); // Start, delivery, Stop, Start
}
