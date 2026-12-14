//! A released stored node that loses its venue session or some of its broker's deliveries: the row
//! Liveness and gaps of the design's "Proof before a place leaves". Each case changes one condition
//! of the run that passes and reads from the journal why the hold stays.

use std::time::Duration;

use clock::Timestamp;
use contracts::{HoldReason, HoldSource, OperatorCommand, OperatorScope};
use ids::PrincipalTag;
use node::{DecisionCode, ReconciliationResult as OrdersResult};
use portfolio_engine::ReportResult as BooksResult;

use super::*;

/// A node that was released, whose strategy proposes under a later hold too and has not yet
/// ordered.
async fn released() -> Stored {
    released_from(Stored::running(BuyEachBar { while_halted: true }, |_| {}).await).await
}

/// The same from the fixture of a started node.
async fn released_from(mut stored: Stored) -> Stored {
    stored.ready().await;
    stored.report("main").await;
    assert_eq!(stored.release().await, [DecisionCode::HoldReleased]);
    stored.release_findings().await;
    stored
}

fn release_of(reason: HoldReason) -> OperatorCommand {
    OperatorCommand::ReleaseHold {
        source: HoldSource::Kernel,
        scope: OperatorScope::Node,
        reason,
    }
}

/// The venue answers `request` now with the opening cash, and both comparisons agree.
async fn answer(stored: &mut Stored, request: CommandId) {
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    let answer = report_answer(
        request,
        of_account("main"),
        vec![cash(10_000)],
        cutoff,
        node::Completeness::ALL,
    );
    stored.feed(answer).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Agreed))
    );
}

/// The report `request` agrees and was asked for too early: the authorized release is refused and
/// the hold stays. A report asked for now, and a release, lift it.
async fn lifted_only_by_a_later_report(
    mut stored: Stored,
    request: CommandId,
    reason: Reason,
    named: HoldReason,
) {
    answer(&mut stored, request).await;
    assert_eq!(
        stored.decided(release_of(named.clone())).await,
        [DecisionCode::ReleaseInterruptionNotReconciled]
    );
    stored.kept(reason).await;

    stored.report("main").await;
    assert_eq!(
        stored.decided(release_of(named)).await,
        [DecisionCode::HoldReleased]
    );
    stored.places().await;
}

/// The operator's command as a local input, which needs no broker.
async fn command_locally(stored: &mut Stored, command: node::OperatorCommand) -> CommandId {
    stored.commands += 1;
    let command_id = CommandId::new(format!("local-{}", stored.commands)).unwrap();
    let input = node::OperatorInput {
        command_id,
        principal: PrincipalTag(1),
        expires_at: Timestamp::from_unix_nanos(stored.now() + 1_000_000_000),
        command,
    };
    stored.feed(local(OPERATORS, [Input::Operator(input)])).await;
    command_id
}

/// A released node whose venue session was lost.
async fn session_lost() -> Stored {
    let mut stored = released().await;
    stored.disconnect().await;
    stored.kept(Reason::SessionLost).await;
    stored
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_report_asked_for_before_the_reconnect_keeps_the_session_hold() {
    let mut stored = session_lost().await;
    let request = stored.ask("main").await;
    stored.pass_time(1_000_000);
    stored.connect().await;
    stored.pass_time(1_000_000);
    lifted_only_by_a_later_report(stored, request, Reason::SessionLost, HoldReason::SessionLost).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_report_asked_for_at_the_reading_of_the_reconnect_keeps_the_session_hold() {
    let mut stored = session_lost().await;
    stored.connect().await;
    // The clock has not moved since the reconnect.
    let request = stored.ask("main").await;
    stored.pass_time(1_000_000);
    lifted_only_by_a_later_report(stored, request, Reason::SessionLost, HoldReason::SessionLost).await;
}

/// The broker reports that deliveries were lost, and the node commits it for each publisher.
async fn gap(stored: &mut Stored) {
    let before = gaps(&stored.turns().await).len();
    stored.node.lose_deliveries();
    stored.run().await;
    let after = gaps(&stored.turns().await);
    assert_eq!(after.len(), before + 3, "{after:?}");
}

/// A released node with a gap in its broker's stream.
async fn gapped() -> Stored {
    let mut stored = released().await;
    gap(&mut stored).await;
    stored.kept(Reason::IngressGap).await;
    stored
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_report_asked_for_before_the_gap_keeps_the_gap_hold() {
    let mut stored = released().await;
    let request = stored.ask("main").await;
    stored.pass_time(1_000_000);
    gap(&mut stored).await;
    stored.kept(Reason::IngressGap).await;
    lifted_only_by_a_later_report(stored, request, Reason::IngressGap, HoldReason::IngressGap).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_report_asked_for_at_the_reading_of_the_gap_keeps_the_gap_hold() {
    let mut stored = released().await;
    gap(&mut stored).await;
    // The clock has not moved since the gap.
    let request = stored.ask("main").await;
    stored.pass_time(1_000_000);
    lifted_only_by_a_later_report(stored, request, Reason::IngressGap, HoldReason::IngressGap).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_report_asked_for_between_two_gaps_keeps_the_gap_hold() {
    let mut stored = gapped().await;
    let request = stored.ask("main").await;
    stored.pass_time(1_000_000);
    gap(&mut stored).await;
    lifted_only_by_a_later_report(stored, request, Reason::IngressGap, HoldReason::IngressGap).await;
}

/// The process's stop latch is set once the reader has ended, and nothing but a new process clears
/// it. No command reaches the node over its broker then, so the test hands the operator's and the
/// approver's in as local inputs, to show that even a release that is taken leaves the latch.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_clears_the_stop_latch_once_the_broker_s_reader_ended() {
    let strategy = BuyEachBar { while_halted: true };
    let (node, connector) = Stored::prepare(|_| {}).await;
    let (runtime, broker) = node.connect_apart().await;
    let driver = node.restore_with(broker, strategy).await;
    let mut stored = released_from(Stored::on(node, connector, strategy, driver).await).await;
    assert!(!stored.driver.runner.sending_blocked());

    let before = gaps(&stored.turns().await).len();
    runtime.shutdown_background();
    let mut sources = Sources::default();
    tokio::time::timeout(Duration::from_secs(60), async {
        while gaps(&stored.turns().await).len() < before + 3 {
            stored.driver.wait(&mut sources).await.unwrap();
            stored.run().await;
        }
    })
    .await
    .expect("a gap of each publisher");
    assert!(stored.driver.status.borrow().source_ended);
    assert!(stored.driver.runner.sending_blocked());
    stored.kept(Reason::IngressGap).await;

    // Every condition of the gap hold's release is met, and it is released.
    let reconcile = node::OperatorCommand::Reconcile {
        scope: of_account("main"),
    };
    let request = command_locally(&mut stored, reconcile).await;
    answer(&mut stored, request).await;
    let release_gap = node::OperatorCommand::ReleaseHold {
        source: node::Engine::Kernel,
        scope: node::Scope::Node,
        reason: node::Reason::IngressGap,
    };
    let id = command_locally(&mut stored, release_gap).await;
    assert_eq!(stored.decisions(id).await, [DecisionCode::HoldReleased]);
    assert!(!holds(&stored.driver, Reason::IngressGap));
    assert!(stored.driver.runner.sending_blocked());

    // The order is committed, and the dispatch guard stops it before the port.
    let asked = stored.order().await;
    let decision = node::Approval {
        request_id: asked.request_id,
        approved: true,
        scope: asked.scope,
        principal: PrincipalTag(2),
        expires_at: Timestamp::from_unix_nanos(stored.now() + 60_000_000_000),
    };
    stored.feed(local(APPROVALS, [Input::Approval(decision)])).await;
    let turns = stored.turns().await;
    let placed = issued(&turns[stored.since..]);
    assert_eq!(placed.len(), 1, "{:?}", held(&stored.driver));
    let [stopped, _] = returned(&turns[stored.since..]);
    assert_eq!(stopped, [(placed[0], node::Code::IngressGap)]);
    assert_eq!(given(&mut stored.driver), []);
    nothing_written(&stored.connector).await;

    // A new process, with its own reader, sends again.
    let mut stored = stored.restart().await;
    assert!(!stored.driver.runner.sending_blocked());
    stored.ready().await;
    stored.report("main").await;
    stored.passes().await;
}
