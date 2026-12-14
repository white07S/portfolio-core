//! A released stored node and the dispatch guard: the row Dispatch of the design's "Proof before a
//! place leaves", and the paragraph after it on the cancel. Each case commits an order's command,
//! changes one condition before the node is asked to send it, and reads from the journal what the
//! guard answered.

use contracts::{ClientOrderId, OperatorCommand, OperatorScope};
use ids::{EvidenceId, MovementId};
use node::{AccountingInput, Code};
use portfolio::{CashMovement, MovementKind};

use super::*;

const SECOND: i64 = 1_000_000_000;

impl Stored {
    /// The guard holds the command `id` back for `code`, the node records that in a later turn,
    /// and neither the port nor the connector gets the command.
    async fn refuses(&mut self, id: CommandId, code: Code) {
        let dispatched = self.dispatch().await;
        assert!(
            matches!(dispatched, Dispatched::Held { code: why, command_id, .. }
                if (why, command_id) == (code, id)),
            "{dispatched:?}: {:?}",
            held(&self.driver)
        );
        self.run().await;
        let [checked, _] = returned(&self.turns().await);
        assert_eq!(checked.last(), Some(&(id, code)));
        assert!(!given(&mut self.driver).contains(&id));
        nothing_written(&self.connector).await;
    }

    /// The place is refused for `code`, and the turn that records it closes its order as never
    /// sent and frees its reservation.
    async fn refuses_place(mut self, place: &orders::PlaceOrder, code: Code) {
        self.refuses(place.command_id, code).await;
        assert_eq!(given(&mut self.driver), []);
        assert_eq!(
            closed_on_check(&self.turns().await, place.command_id),
            [place.client_order_id]
        );
        assert_eq!(order_status(&self.driver), Some(Status::NeverSent));
        assert_eq!(reservations(&self.driver), 0);
        self.close().await;
    }
}

/// The orders closed as never sent by the turn that records what the guard answered about
/// `command_id`.
fn closed_on_check(turns: &[DurableTurn<CommandData>], command_id: CommandId) -> Vec<ClientOrderId> {
    let checks = turns.iter().filter(|turn| {
        matches!(
            turn.input().payload().0,
            Input::Lifecycle(LifecycleInput::DeliveryCheck { command_id: checked, .. })
                if checked == command_id
        )
    });
    checks
        .flat_map(|turn| closed_as_never_sent(std::slice::from_ref(turn)))
        .collect()
}

/// A released node with its order's command committed and not yet sent.
async fn staged(configure: impl FnOnce(&mut Value)) -> (Stored, orders::PlaceOrder) {
    let mut stored = Stored::with(configure).await.released().await;
    let place = stored.stage().await;
    (stored, place)
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_place_whose_approval_lapsed_before_its_dispatch_is_refused() {
    for lifetime in [SECOND, 60 * SECOND] {
        let mut stored = Stored::new().await.released().await;
        let place = stored.stage_for(lifetime).await;
        stored.pass_time(SECOND);
        if lifetime > SECOND {
            stored.sends(&place).await;
            continue;
        }
        let now = stored.now();
        let turns = stored.turns().await;
        assert!(facts_of(&turns).any(|fact| matches!(
            fact,
            Fact::Approval(approval) if approval.status == ApprovalStatus::Approved
                && approval.expires_at.unix_nanos() == now
        )));
        stored.refuses_place(&place, Code::StaleClearance).await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_place_whose_deadline_passed_before_its_dispatch_is_refused() {
    for early in [0, 1] {
        let (stored, place) = staged(|_| {}).await;
        let at = place.deadline_ms * 1_000_000 - early;
        stored.node.clock.0.store(at, Ordering::SeqCst);
        if early == 0 {
            stored.refuses_place(&place, Code::CommandExpired).await;
        } else {
            stored.sends(&place).await;
        }
    }
}

/// The second bar is due at [`HALF_PAST`] and does not come, so the first one's price is stale
/// once the bar's grace of two seconds has passed. The order buys from a flat position.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_increasing_place_whose_reference_went_stale_before_its_dispatch_is_refused() {
    for early in [0, 1] {
        let (stored, place) = staged(bar_closing_soon).await;
        let at = HALF_PAST + 2 * SECOND - early;
        assert!(stored.now() < at && at < place.deadline_ms * 1_000_000);
        stored.node.clock.0.store(at, Ordering::SeqCst);
        if early == 0 {
            stored.refuses_place(&place, Code::StaleData).await;
        } else {
            stored.sends(&place).await;
        }
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_place_under_a_restriction_that_was_lifted_again_is_refused() {
    for restricted in [true, false] {
        let (mut stored, place) = staged(|_| {}).await;
        if !restricted {
            stored.sends(&place).await;
            continue;
        }
        let scope = OperatorScope::Node;
        stored.admit_command(OperatorCommand::Halt { scope }).await;
        let release = OperatorCommand::ReleaseHold {
            source: HoldSource::Controls,
            scope: OperatorScope::Node,
            reason: HoldReason::Operator,
        };
        stored.admit_command(release).await;
        let turns = stored.turns().await;
        let changes: Vec<_> = hold_changes(&turns)
            .filter(|change| change.hold.reason == node::Reason::Operator)
            .map(|change| change.placed)
            .collect();
        assert_eq!(changes, [true, false]);
        assert!(!holds(&stored.driver, Reason::Operator));
        stored.refuses_place(&place, Code::StaleClearance).await;
    }
}

/// The venue answers for the order before the node has sent it.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_place_whose_order_changed_before_its_dispatch_is_refused() {
    for changed in [true, false] {
        let (mut stored, place) = staged(|_| {}).await;
        if !changed {
            stored.sends(&place).await;
            continue;
        }
        let id = place.client_order_id;
        stored
            .admit("facts.connector", acknowledged_order(id.as_str()))
            .await;
        assert_eq!(order_status(&stored.driver), Some(Status::Working));
        stored.refuses(place.command_id, Code::StaleClearance).await;
        assert_eq!(given(&mut stored.driver), []);
        // The venue has the order, so it stays open with its reservation. A refusal of a command
        // the venue has answered for contradicts it: execution reports that and halts the account.
        let turns = stored.turns().await;
        let rejected: Vec<_> = facts_of(&turns)
            .filter_map(|fact| match fact {
                Fact::Rejected(error) => Some(error.code),
                _ => None,
            })
            .collect();
        assert_eq!(rejected, [Code::StaleClearance, Code::OrderContradiction]);
        let contradiction = Reason::Finding(Code::OrderContradiction as u16);
        assert!(holds(&stored.driver, contradiction), "{:?}", held(&stored.driver));
        assert_eq!(closed_as_never_sent(&turns), []);
        assert_eq!(order_status(&stored.driver), Some(Status::Working));
        assert_eq!(reservations(&stored.driver), 1);
        stored.close().await;
    }
}

/// A deposit changes the book the order was cleared against, and nothing about the order.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_place_whose_book_changed_before_its_dispatch_is_refused() {
    // The deposit is the movements source's, which no reader runs: the test hands its row in.
    let takes_deposits = |document: &mut Value| {
        document["movements"] = json!({"path": "movements.csv", "source_tag": MOVEMENTS,
            "venue": "XNAS", "account": "main", "poll_interval": 60_000, "max_rows": 10});
        let bound = &mut document["portfolio"]["books"][0]["accounting_sources"];
        let bound = bound.as_array_mut().unwrap();
        bound.push(json!({"source": MOVEMENTS, "kinds": ["deposit"]}));
    };
    for changed in [true, false] {
        let (mut stored, place) = staged(takes_deposits).await;
        if !changed {
            stored.sends(&place).await;
            continue;
        }
        let deposit = CashMovement::new(
            of_account("main"),
            MovementId::new("deposit-1").unwrap(),
            MovementKind::Deposit,
            Balance::new(Decimal::from(100), usd()),
            Timestamp::from_unix_nanos(NOW),
            EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap();
        let deposit = Input::Accounting(AccountingInput::Movement(deposit));
        stored.turn_of(MOVEMENTS, deposit).await;
        assert_eq!(cash_held(&stored), Decimal::from(10_100));
        stored.refuses_place(&place, Code::StaleClearance).await;
    }
}

fn cash_held(stored: &Stored) -> Decimal {
    stored.driver.runner.node().read(|state| {
        let views = state.get().views();
        views.portfolio.get().book(&of_account("main")).unwrap().cash()[0].amount()
    })
}

/// The instrument has a second definition, which its data source selects. Selecting the one in
/// use again changes nothing.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_place_whose_instrument_was_revised_before_its_dispatch_is_refused() {
    let second_revision = |document: &mut Value| {
        let instruments = document["node"]["instruments"].as_array_mut().unwrap();
        let mut second = instruments[0].clone();
        second["revision"] = json!(2);
        instruments.push(second);
    };
    for revision in [2, 1] {
        let (mut stored, place) = staged(second_revision).await;
        let selected = MarketData::InstrumentRevision {
            instrument: place.instrument,
            revision,
        };
        stored.turn_of(1, Input::Market(selected)).await;
        let in_use = stored.driver.runner.node().read(|state| {
            let data = state.get().views().data;
            data.get().revision(&place.instrument)
        });
        assert_eq!(in_use, Some(revision));
        if revision == 1 {
            stored.sends(&place).await;
        } else {
            stored.refuses_place(&place, Code::StaleClearance).await;
        }
    }
}

/// A node whose order was cancelled while its place still waited to be sent. The place has since
/// been sent and withheld, which closed the order; the cancel is committed and not yet sent.
async fn cancelling() -> (Stored, orders::PlaceOrder, orders::CancelOrder) {
    let (mut stored, place) = staged(|_| {}).await;
    let cancel = OperatorCommand::Cancel {
        client_order_id: place.client_order_id,
    };
    stored.admit_command(cancel).await;
    let cancel = match commands(&stored.turns().await).pop() {
        Some(orders::Command::Cancel(cancel)) => cancel,
        other => panic!("{other:?}"),
    };
    assert_eq!(cancel.client_order_id, place.client_order_id);
    let dispatched = stored.dispatch().await;
    assert!(matches!(dispatched, Dispatched::Sent { .. }), "{dispatched:?}");
    stored.turn(&mut Sources::default()).await;
    assert_eq!(given(&mut stored.driver), [place.command_id]);
    assert_eq!(order_status(&stored.driver), Some(Status::NeverSent));
    assert_eq!(reservations(&stored.driver), 0);
    (stored, place, cancel)
}

impl Stored {
    /// The guard lets the cancel through. A shadow run sends none, and records that it never
    /// reached a venue.
    async fn lets_through(mut self, place: &orders::PlaceOrder, cancel: &orders::CancelOrder) {
        let dispatched = self.dispatch().await;
        assert!(matches!(dispatched, Dispatched::Sent { .. }), "{dispatched:?}");
        self.run().await;
        assert_eq!(given(&mut self.driver), [place.command_id, cancel.command_id]);
        let [checked, failed] = returned(&self.turns().await);
        assert_eq!(checked, [(place.command_id, Code::ShadowWithheld)]);
        assert_eq!(failed, [(cancel.command_id, Code::VenueUnreachable)]);
        assert_eq!(order_status(&self.driver), Some(Status::NeverSent));
        assert_eq!(reservations(&self.driver), 0);
        nothing_written(&self.connector).await;
        self.close().await;
    }

    /// The guard refuses the cancel for `code`.
    async fn refuses_cancel(mut self, place: &orders::PlaceOrder, cancel: &orders::CancelOrder, code: Code) {
        self.refuses(cancel.command_id, code).await;
        assert_eq!(given(&mut self.driver), [place.command_id]);
        assert_eq!(order_status(&self.driver), Some(Status::NeverSent));
        assert_eq!(reservations(&self.driver), 0);
        self.close().await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_cancel_passes_the_guard_while_a_halt_holds_the_node() {
    for halted in [true, false] {
        let (mut stored, place, cancel) = cancelling().await;
        if halted {
            let scope = OperatorScope::Node;
            stored.admit_command(OperatorCommand::Halt { scope }).await;
        }
        assert_eq!(holds(&stored.driver, Reason::Operator), halted);
        stored.lets_through(&place, &cancel).await;
    }
}

/// Where a reported loss of deliveries stands when the cancel is to be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gap {
    None,
    /// The runner holds it for its turn, and the node's stop latch is set.
    Waiting,
    /// Its turns have run and the node holds itself for it.
    Recorded,
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_cancel_passes_the_guard_while_a_gap_holds_the_node() {
    for gap in [Gap::Waiting, Gap::Recorded, Gap::None] {
        let (mut stored, place, cancel) = cancelling().await;
        match gap {
            Gap::None => {}
            Gap::Waiting => {
                stored.node.lose_deliveries();
                let bridge = stored.driver.inbound.as_mut().unwrap();
                let mut sources = Sources::default();
                let woken = bridge.wait_with(&mut stored.driver.runner, &mut sources);
                tokio::time::timeout(LIMIT, woken)
                    .await
                    .expect("the gap never came");
            }
            Gap::Recorded => {
                stored.node.lose_deliveries();
                // One turn for each publisher.
                for _ in 0..3 {
                    stored.turn(&mut Sources::default()).await;
                }
            }
        }
        let recorded = gap == Gap::Recorded;
        assert_eq!(holds(&stored.driver, Reason::IngressGap), recorded, "{gap:?}");
        assert_eq!(stored.driver.runner.sending_blocked(), gap == Gap::Waiting);
        stored.lets_through(&place, &cancel).await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_cancel_whose_deadline_passed_before_its_dispatch_is_refused() {
    for early in [0, 1] {
        let (stored, place, cancel) = cancelling().await;
        let at = cancel.deadline_ms * 1_000_000 - early;
        stored.node.clock.0.store(at, Ordering::SeqCst);
        if early == 0 {
            stored.refuses_cancel(&place, &cancel, Code::CommandExpired).await;
        } else {
            stored.lets_through(&place, &cancel).await;
        }
    }
}

/// The venue answers for the cancel before the node has sent it, so execution no longer holds it
/// as staged.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_cancel_the_venue_already_answered_is_refused() {
    for answered in [true, false] {
        let (mut stored, place, cancel) = cancelling().await;
        if !answered {
            stored.lets_through(&place, &cancel).await;
            continue;
        }
        let confirmed = VenueFact::Order {
            scope: of_account("main"),
            client_order_id: cancel.client_order_id,
            event: orders::OrderEvent::CommandConfirmed {
                command_id: cancel.command_id,
            },
        };
        stored.turn_of(CONNECTOR, Input::Venue(confirmed)).await;
        stored.refuses_cancel(&place, &cancel, Code::StaleClearance).await;
    }
}
