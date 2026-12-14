//! A released stored node and controls' checks of one order: the row Controls of the design's
//! "Proof before a place leaves". Each case changes one condition of the run that passes and reads
//! from the journal why nothing was cleared.

use strategy_engine::Hold;

use super::*;

/// A released node whose order waits for its approval, which the request gives half a second to
/// come: longer, and the node's other limits on age would end too.
async fn waiting() -> (Stored, node::ApprovalFact) {
    let stored = Stored::with(|document| document["controls"]["approval_ttl"] = json!(500_000_000)).await;
    let mut stored = stored.released().await;
    let request = stored.order().await;
    (stored, request)
}

/// The waiting order was closed for `end`, nothing was cleared and its reservation is free.
async fn assert_closed_unsent(stored: &mut Stored, end: ApprovalStatus) {
    let turns = stored.turns().await;
    assert_eq!(approval_statuses(&turns), [ApprovalStatus::Pending, end]);
    assert_eq!(closed_as_never_sent(&turns), [order_id(1)]);
    assert_eq!(reservations(&stored.driver), 0);
    stored.assert_nothing_cleared().await;
}

/// Nobody decides, and the clock reaches the request's expiry.
async fn expire(stored: &mut Stored, request: node::ApprovalFact) {
    let before = stored.turns().await.len();
    stored
        .node
        .clock
        .0
        .store(request.expires_at.unix_nanos(), Ordering::SeqCst);
    stored.run().await;
    let turns = stored.turns().await;
    assert_eq!(decisions(&turns[before..]), [DecisionCode::ApprovalExpired]);
    assert_closed_unsent(stored, ApprovalStatus::Expired).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_denied_order_is_not_placed() {
    let (mut stored, request) = waiting().await;
    let turns = stored.decide(request, false).await;
    assert_eq!(decisions(&turns), [DecisionCode::ApprovalDenied]);
    assert_closed_unsent(&mut stored, ApprovalStatus::Denied).await;
    // The strategy proposes the same order again, and this one is approved.
    stored.places().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_order_whose_approval_never_comes_expires_unplaced() {
    let (mut stored, request) = waiting().await;
    expire(&mut stored, request).await;
    stored.places().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_approval_that_comes_after_the_expiry_places_nothing() {
    let (mut stored, request) = waiting().await;
    expire(&mut stored, request).await;
    let turns = stored.decide(request, true).await;
    assert_eq!(decisions(&turns), [DecisionCode::ApprovalExpired]);
    stored.assert_nothing_cleared().await;
    stored.places().await;
}

/// A released node whose phase cuts off entry at `cut_off`.
async fn cut_off_at(cut_off: i64) -> Stored {
    let stored = Stored::with(|document| one_phase(document, 118_800_000_000_000, cut_off)).await;
    stored.released().await
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_order_proposed_after_the_entry_cut_off_is_refused() {
    let mut stored = cut_off_at(NOW + 500_000_000).await;
    stored.next_proposal().await;
    let turns = stored.turns().await;
    let instrument = node::Scope::Instrument(InstrumentId::new("ACME").unwrap());
    assert_eq!(
        unplaced(&turns),
        [(order_id(1), DecisionCode::AuctionCutoff, instrument)]
    );
    assert_eq!(reservations(&stored.driver), 0);
    stored.assert_nothing_cleared().await;
    stored.close().await;

    cut_off_at(144_000_000_000_000).await.places().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_order_whose_price_was_lost_is_refused() {
    let mut stored = Stored::with(bar_closing_soon).await.released().await;
    // Another record under the number of the newest bar, with another close.
    let conflicting = newest_record(stored.bars, "10.5");
    let conflicting = Input::Market(MarketData::Observation(conflicting));
    stored.feed(local(1, [conflicting])).await;
    stored.next_proposal().await;
    let turns = stored.turns().await;
    assert_eq!(
        risk_refusals(&turns),
        [(StrategyTag(1), order_id(1), Check::ReferenceUnavailable, None)]
    );
    assert_eq!(reservations(&stored.driver), 0);
    stored.assert_nothing_cleared().await;

    // A recovery brings the price back, and the instrument stays held for what was lost.
    stored.next_bar("10.25").await;
    let before = stored.turns().await.len();
    stored.next_proposal().await;
    let turns = stored.turns().await;
    let instrument = node::Scope::Instrument(InstrumentId::new("ACME").unwrap());
    assert_eq!(
        unplaced(&turns[before..]),
        [(order_id(2), DecisionCode::Held, instrument)]
    );
    stored.assert_nothing_cleared().await;
    stored.close().await;

    // The same node's newest bar keeps its price.
    Stored::with(bar_closing_soon)
        .await
        .released()
        .await
        .places()
        .await;
}

/// A halt that the strategy asks for in the callback that orders applies after the order was
/// cleared and staged, and before the turn releases its command.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_halt_after_the_clearance_leaves_no_command() {
    let strategy = BuyEachBar {
        while_halted: true,
        asks: Some(Hold::Halt),
    };
    // With no approval to wait for, the order is cleared in the callback's own turn.
    let unapproved = |document: &mut Value| {
        document["controls"]["approval_policy"] = json!([{"scope": {"scope": "node"}, "policy": "none"}]);
    };
    let mut stored = Stored::running(strategy, unapproved).await.released().await;
    let before = stored.turns().await.len();
    stored.next_proposal().await;
    let turns = stored.turns().await;
    let deciding: Vec<_> = turns[before..]
        .iter()
        .map(|turn| decisions(std::slice::from_ref(turn)))
        .filter(|codes| !codes.is_empty())
        .collect();
    assert_eq!(deciding, [[DecisionCode::Permitted, DecisionCode::Held]]);
    assert_eq!(closed_as_never_sent(&turns), [order_id(1)]);
    assert_eq!(reservations(&stored.driver), 0);
    stored.assert_nothing_cleared().await;
    // The strategy is told of its order one change at a time, and after the last one proposes
    // under the hold.
    stored.next_proposal().await;
    stored.next_proposal().await;
    stored.kept(Reason::Strategy).await;

    let release = OperatorCommand::ReleaseHold {
        source: HoldSource::Strategy,
        scope: OperatorScope::Strategy(1),
        reason: HoldReason::Strategy,
    };
    assert_eq!(stored.decided(release).await, [DecisionCode::HoldReleased]);
    stored.next_proposal().await;
    stored.withheld(order_id(3)).await;
}
