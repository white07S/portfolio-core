//! A stored node held at start-up: the rows Reconciliation and Activation of the design's "Proof
//! before a place leaves". Each case changes one condition of the run that passes, reads from the
//! journal why nothing was cleared, and then puts the condition right.

use controls_engine::DecisionCode;
use node::ReconciliationResult as OrdersResult;
use portfolio_engine::ReportResult as BooksResult;

use super::jetstream::Tapped;
use super::shadow::second_book;
use super::*;

/// An open order that the node never placed, for execution's comparison. The books compare no
/// orders.
fn strange_order() -> ReconciliationRow {
    ReconciliationRow::Order {
        client_order_id: ClientOrderId::new("strange-1").unwrap(),
        venue_order_id: ids::VenueOrderId::new("strange-1").unwrap(),
        quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
        filled: money::Size::ZERO,
        phase: PhaseId {
            session: SessionId::new(1),
            occurrence: 2,
            phase: ExecutionPhase::Continuous,
        },
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_before_any_report() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_while_one_of_two_books_has_no_report() {
    let mut stored = Stored::with(second_book).await;
    stored.ready().await;
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("second").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_whose_cutoff_is_too_old() {
    let mut stored = Stored::new().await;
    stored.connect().await;
    stored.audit(true).await;
    stored.pass_time(1_000_000);
    // The venue observed the account when it was asked, and the end came after the longest age.
    let request = stored.ask("main").await;
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    stored.pass_time(300_000_000_000);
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
        (Some(BooksResult::Stale), Some(OrdersResult::Agreed))
    );
    stored.bar().await;
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_that_is_not_complete() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let complete = node::Completeness {
        positions: false,
        ..node::Completeness::ALL
    };
    let request = stored.report_of("main", vec![cash(10_000)], complete).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Incomplete), Some(OrdersResult::Agreed))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_that_lacks_a_row_its_end_names() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let request = stored.ask("main").await;
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    let rows = vec![cash(10_000), strange_order()];
    let mut answer = report_answer(request, of_account("main"), rows, cutoff, node::Completeness::ALL);
    // The end names two rows, and the order's row never comes.
    answer.inputs.remove(1);
    stored.feed(answer).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Incomplete), Some(OrdersResult::Incomplete))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_whose_position_differs() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let rows = vec![cash(10_000), position(3)];
    let request = stored.report_of("main", rows, node::Completeness::ALL).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Differs), Some(OrdersResult::Agreed))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_an_order_report_with_an_order_the_node_never_placed() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let rows = vec![cash(10_000), strange_order()];
    let request = stored.report_of("main", rows, node::Completeness::ALL).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Differs))
    );
    stored.refused(DecisionCode::ReleaseOrderReportNotAgreed).await;

    stored.report("main").await;
    stored.passes().await;
}

/// The order's fill, in these parts, as the connector publishes it.
async fn fill_in_parts(stored: &mut Stored, parts: &[i64]) -> Vec<ReconciliationRow> {
    let mut rows = Vec::new();
    for (number, part) in parts.iter().enumerate() {
        let id = format!("exec-{number}");
        let Event::OrderFilled(mut filled) = fill("USD") else {
            unreachable!()
        };
        filled.execution_id = ExecutionId::new(&id).unwrap();
        filled.quantity = part.to_string();
        let delivery = envelope(&id, "connector", Event::OrderFilled(filled));
        stored
            .node
            .stream
            .admit(&mut stored.driver, "facts.connector", delivery)
            .await;
        rows.push(ReconciliationRow::Execution(orders::Execution {
            scope: of_account("main"),
            instrument: InstrumentId::new("ACME").unwrap(),
            client_order_id: ClientOrderId::new("order-1").unwrap(),
            side: OrderSide::Buy,
            fill: orders::Fill {
                execution_id: ExecutionId::new(&id).unwrap(),
                quantity: Quantity::from_decimal(Decimal::from(*part)).unwrap(),
                price: Price::from_decimal(Decimal::from(10)).unwrap(),
                executed_at: Timestamp::from_unix_nanos(NOW),
            },
            currency: usd(),
        }));
    }
    rows
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_while_the_comparison_of_the_order_report_is_pending() {
    // One row or order to a turn.
    let stored = Stored::with(|document| document["execution"]["capacity"]["report_step"] = json!(1)).await;
    // An order filled before the restart gives the next report something to compare.
    let mut stored = stored.released().await;
    let request = stored.order().await;
    // The turn that commits the command is driven without its dispatch: shadow delivery would
    // close the order as never sent, and no venue could then fill it.
    let decision = granted("approval-fill", request, stored.now() + 60_000_000_000);
    stored
        .node
        .stream
        .admit(&mut stored.driver, "facts.approvals", decision)
        .await;
    let mut rows = fill_in_parts(&mut stored, &[4, 3, 3]).await;

    let mut stored = stored.restart().await;
    stored.ready().await;
    rows.extend([cash(9_900), position(10)]);
    let request = stored.ask("main").await;
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    let mut sources = Sources::default();
    sources.sources.push(report_answer(
        request,
        of_account("main"),
        rows,
        cutoff,
        node::Completeness::ALL,
    ));
    let limit = Duration::from_secs(60);
    tokio::time::timeout(limit, async {
        while !comparing(&stored.driver) {
            stored.driver.step(&mut sources).await.unwrap();
        }
    })
    .await
    .expect("the comparison never began");
    // The node holds the release before its next turn, and takes turns with the comparison.
    let release = operator_until(
        "release-pending",
        release_of(HoldReason::Startup),
        stored.now() / 1_000_000 + 1_000,
    );
    let before = outcomes(&mut stored.driver).len();
    stored
        .node
        .hand_over(&mut stored.driver, &mut sources, "facts.operators", release)
        .await;
    tokio::time::timeout(limit, async {
        while outcomes(&mut stored.driver).len() == before {
            stored.driver.step(&mut sources).await.unwrap();
        }
    })
    .await
    .expect("the release was never admitted");
    assert!(
        comparing(&stored.driver),
        "the comparison ended before the release"
    );
    assert_eq!(stored.results(request).await, (Some(BooksResult::Agreed), None));
    let id = CommandId::new("release-pending").unwrap();
    assert_eq!(
        stored.decisions(id).await,
        [DecisionCode::ReleaseOrderReportNotAgreed]
    );
    stored.assert_start_up_hold();
    stored.assert_nothing_cleared().await;

    // The rest of the same comparison.
    stored.run().await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Agreed))
    );
    stored.passes().await;
}

fn comparing(driver: &Driver<BuyEachBar, Tapped>) -> bool {
    driver.runner.node().read(|state| {
        let execution = state.get().views().execution;
        let report = execution.get().report();
        report.is_some_and(|report| report.comparison.is_some())
    })
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_with_an_order_of_unknown_outcome() {
    let mut stored = Stored::new().await.released().await;
    let request = stored.order().await;
    let decision = granted("approval-lost", request, stored.now() + 60_000_000_000);
    stored
        .node
        .stream
        .admit(&mut stored.driver, "facts.approvals", decision)
        .await;

    // The process ends before the place is dispatched, so its outcome is unknown.
    let mut stored = stored.restart().await;
    stored.ready().await;
    let request = stored.report("main").await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Differs))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    let rejected = Event::OrderRejected(contracts::OrderRejected {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        code: contracts::RejectCode::UnknownOrder,
    });
    let before = outcomes(&mut stored.driver).len();
    let delivery = envelope("rejected-1", "connector", rejected);
    stored.node.stream.publish("facts.connector", delivery).await;
    settle(&mut stored.driver, before + 1).await;
    // The outcome is settled, and the orders still differed in the last report.
    stored.refused(DecisionCode::ReleaseOrderReportNotAgreed).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn the_halves_of_two_reports_release_nothing() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    // The books agree with the first report, and the orders do not.
    let rows = vec![cash(10_000), strange_order()];
    let first = stored.report_of("main", rows, node::Completeness::ALL).await;
    assert_eq!(
        stored.results(first).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Differs))
    );
    // The orders agree with the second one, which says too little for the books.
    let complete = node::Completeness {
        positions: false,
        ..node::Completeness::ALL
    };
    let second = stored.report_of("main", vec![cash(10_000)], complete).await;
    assert_eq!(
        stored.results(second).await,
        (Some(BooksResult::Incomplete), Some(OrdersResult::Agreed))
    );
    stored.refused(DecisionCode::ReleaseOrderReportNotAgreed).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn after_a_failed_turn_only_a_report_asked_for_after_it_counts() {
    // Room for the missed bar's hold and one halt of the operator.
    let mut stored = Stored::with(|document| document["controls"]["capacity"]["holds"] = json!(2)).await;
    stored.ready().await;
    let earlier = stored.ask("main").await;
    let account = OperatorScope::Account(contracts::AccountScope {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
    });
    stored.command(OperatorCommand::Halt { scope: account }).await;
    // No room for a second halt: its turn fails.
    let scope = OperatorScope::Strategy(1);
    let halt = stored.command(OperatorCommand::Halt { scope }).await;
    let failed = &stored.turns_of(halt).await[0];
    assert_eq!(failed.footer().disposition, journal::Disposition::NotApplied);
    let fault = Reason::Fault(node::Code::CapacityReached as u16);
    assert!(holds(&stored.driver, fault), "{:?}", held(&stored.driver));

    // Its cutoff is after the failure, and it was asked for before.
    stored.pass_time(1_000_000);
    let rows = vec![cash(10_000)];
    stored
        .answer(earlier, "main", rows, node::Completeness::ALL)
        .await;
    assert_eq!(
        stored.results(earlier).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Agreed))
    );
    let release_fault = release_of(HoldReason::Fault("capacity_reached".into()));
    let release = stored.command(release_fault.clone()).await;
    assert_eq!(
        stored.decisions(release).await,
        [DecisionCode::ReleaseFaultInputsUnresolved]
    );
    assert!(holds(&stored.driver, fault));
    stored.assert_start_up_hold();
    stored.assert_nothing_cleared().await;

    stored.report("main").await;
    let release = stored.command(release_fault).await;
    assert_eq!(stored.decisions(release).await, [DecisionCode::HoldReleased]);
    stored
        .command(OperatorCommand::ReleaseHold {
            source: HoldSource::Controls,
            scope: account,
            reason: HoldReason::Operator,
        })
        .await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_connected_reading_since_the_start() {
    let mut stored = Stored::new().await;
    stored.audit(true).await;
    stored.bar().await;
    stored.pass_time(1_000_000);
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupSessionUnusable).await;

    stored.connect().await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_healthy_reading_of_the_audit_log() {
    let mut stored = Stored::new().await;
    stored.connect().await;
    stored.bar().await;
    stored.pass_time(1_000_000);
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupAuditLog).await;
    assert!(holds(&stored.driver, Reason::AuditLog));

    stored.audit(true).await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_reference_that_is_usable_or_closed() {
    let mut stored = Stored::new().await;
    stored.connect().await;
    stored.audit(true).await;
    stored.pass_time(1_000_000);
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupDataUnusable).await;

    stored.bar().await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_required_activation_grant() {
    let mut stored = Stored::with(|document| {
        let policy = document["controls"]["approval_policy"].as_array_mut().unwrap();
        policy.push(
            json!({"scope": {"scope": "account", "venue": "XNAS", "account": "main"},
            "policy": "each_activation"}),
        );
    })
    .await;
    stored.ready().await;
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupNotApproved).await;

    let turns = stored.turns().await;
    let asked = approval_requests(&turns).last().expect("an activation request");
    stored.approve(asked).await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_audit_reading_that_turns_unhealthy_after_the_release_holds_the_node() {
    let mut stored = Stored::new().await.released().await;
    let request = stored.order().await;
    let before = stored.turns().await.len();

    stored.audit(false).await;
    assert!(
        holds(&stored.driver, Reason::AuditLog),
        "{:?}",
        held(&stored.driver)
    );
    stored.approve(request).await;
    stored.run().await;
    let turns = stored.turns().await;
    let placed = hold_changes(&turns[before..])
        .any(|change| change.placed && change.hold.reason == node::Reason::AuditLog);
    assert!(placed, "the journal records no placing of the audit hold");
    // The reading places the hold, which withdraws the request; the approval then finds it gone.
    assert_eq!(
        decisions(&turns[before..]),
        [
            DecisionCode::FindingRaised,
            DecisionCode::ApprovalStale,
            DecisionCode::ApprovalStale,
        ]
    );
    assert!(holds(&stored.driver, Reason::AuditLog));
    stored.assert_nothing_cleared().await;
    stored.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn left_out_status_starts_fresh_and_tracks_each_books_last_report() {
    use crate::LeftOutReport::{Missing, NotReportedYet, Repeated};
    let mut stored = Stored::with(|doc| {
        second_book(doc);
        doc["orders_client"]["left_out"] = json!([
            {"book": shadow::account("main"), "conid": 2002, "quantity": "-12.5", "currency": "USD"},
            {"book": shadow::account("main"), "conid": 2003, "quantity": "3", "currency": "USD"},
            {"book": shadow::account("second"), "conid": 2002, "quantity": "5", "currency": "EUR"}
        ]);
    })
    .await;
    let lines = |stored: &Stored| stored.driver.status.borrow().left_out.clone();
    let initial = lines(&stored);
    assert_eq!(initial.len(), 3);
    assert!(
        initial
            .iter()
            .all(|line| line.reported == NotReportedYet && !line.agrees())
    );
    assert_eq!(
        initial[0].to_string(),
        "XNAS/main contract 2002 configured -12.5 USD, nothing reported yet"
    );
    let row = |index: usize| ReconciliationRow::LeftOut(initial[index].configured);
    let complete = node::Completeness::ALL;
    stored
        .report_of("main", vec![row(0), row(1), cash(10_000)], complete)
        .await;
    let agreed = lines(&stored);
    assert!(agreed[0].agrees() && agreed[1].agrees());
    assert_eq!(
        agreed[0].to_string(),
        "XNAS/main contract 2002 configured -12.5 USD, reported -12.5 USD, agrees"
    );
    assert_eq!(agreed[2].reported, NotReportedYet);
    stored = stored.restart().await;
    assert!(
        lines(&stored)
            .iter()
            .all(|line| line.reported == NotReportedYet && !line.agrees())
    );
    stored
        .report_of("second", vec![row(2), cash(10_000)], complete)
        .await;
    let mut changed = initial[0].configured;
    changed.quantity = Decimal::from(-11);
    stored
        .report_of(
            "main",
            vec![ReconciliationRow::LeftOut(changed), cash(10_000)],
            complete,
        )
        .await;
    let last = lines(&stored);
    assert_eq!(
        last[0].to_string(),
        "XNAS/main contract 2002 configured -12.5 USD, reported -11 USD, differs"
    );
    assert_eq!(last[1].reported, Missing);
    assert!(!last[1].agrees());
    assert!(last[2].agrees());
    stored
        .report_of("main", vec![row(1), row(1), cash(10_000)], complete)
        .await;
    let last = lines(&stored);
    assert_eq!(last[0].reported, Missing);
    assert_eq!(last[1].reported, Repeated(initial[1].configured));
    assert!(!last[1].agrees());
    stored.close().await;
}
