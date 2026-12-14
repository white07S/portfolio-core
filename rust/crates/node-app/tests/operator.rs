//! A stored node and the operator's release: the row Operator of the design's "Proof before a
//! place leaves". Each case changes one condition of the run that passes and reads from the journal
//! why the hold stays.

use contracts::{AccountScope, HoldReason, HoldSource, OperatorCommand, OperatorScope};
use node::{DecisionCode, Fact, OperatorRefusal, OutputData, RequiredRole};
use portfolio_engine::ReportResult as BooksResult;

use super::*;

/// May halt and cancel at the node, and release nothing.
const HALTER: u16 = 4;

/// A node ready for its start-up release, whose strategy proposes under the hold too.
async fn reconciled(configure: impl FnOnce(&mut Value)) -> Stored {
    let mut stored = Stored::running(BuyEachBar { while_halted: true }, configure).await;
    stored.ready().await;
    stored.report("main").await;
    stored
}

/// The facts the journal records for the operator's command `id`.
async fn recorded_for(stored: &mut Stored, id: CommandId) -> Vec<Fact> {
    let turns = stored.turns().await;
    let of_command = turns
        .iter()
        .filter(|turn| matches!(turn.input().payload().0, Input::Operator(input) if input.command_id == id));
    of_command
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(fact) => Some(*fact),
            _ => None,
        })
        .collect()
}

/// The command `id` was refused for `refusal`, controls decided `decisions` about it, and the
/// start-up hold stays.
async fn assert_operator_refused(
    stored: &mut Stored,
    id: CommandId,
    refusal: OperatorRefusal,
    decisions: &[DecisionCode],
) {
    let turns = stored.turns().await;
    assert_eq!(refusals(&turns), [refusal]);
    assert_eq!(stored.decisions(id).await, decisions);
    stored.kept(Reason::Startup).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_expired_release_is_refused() {
    let mut stored = reconciled(|_| {}).await;
    let expired = stored.now() / 1_000_000;
    let id = stored.command_as(1, expired, release_startup()).await;
    assert_operator_refused(&mut stored, id, OperatorRefusal::Expired, &[]).await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_release_by_a_principal_without_the_release_role_is_refused() {
    let mut stored = reconciled(|document| {
        let principals = document["controls"]["principals"].as_array_mut().unwrap();
        principals.push(json!({"tag": HALTER, "roles": ["halt_cancel"], "scopes": [{"scope": "node"}]}));
    })
    .await;
    let expires = stored.now() / 1_000_000 + 1_000;
    let id = stored.command_as(HALTER, expires, release_startup()).await;
    let missing = OperatorRefusal::MissingRole(RequiredRole::ReleaseHold);
    // Controls judges the release too, and refuses it for the same principal.
    let judged = [DecisionCode::ReleaseNotAuthorised];
    assert_operator_refused(&mut stored, id, missing, &judged).await;
    stored.passes().await;
}

/// A release that names no hold: the start-up hold's source, scope or reason is another one here.
/// The journal rejects the command at the scope it named. That record does not tell a wrong source
/// from a wrong reason, so the same release aimed rightly is then taken.
async fn refused_as_aimed_elsewhere(
    source: HoldSource,
    scope: OperatorScope,
    named: node::Scope,
    reason: HoldReason,
) {
    let mut stored = reconciled(|_| {}).await;
    let release = OperatorCommand::ReleaseHold {
        source,
        scope,
        reason,
    };
    let id = stored.command(release).await;
    let facts = recorded_for(&mut stored, id).await;
    let [Fact::Rejected(rejected)] = facts[..] else {
        panic!("{facts:?}");
    };
    assert_eq!(
        (rejected.code, rejected.scope, rejected.correlation.command_id),
        (node::Code::InvalidInput, named, Some(id))
    );
    stored.kept(Reason::Startup).await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_release_aimed_at_another_source_is_refused() {
    let (scope, named) = (OperatorScope::Node, node::Scope::Node);
    refused_as_aimed_elsewhere(HoldSource::Controls, scope, named, HoldReason::Startup).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_release_aimed_at_another_scope_is_refused() {
    let scope = OperatorScope::Account(AccountScope {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
    });
    let named = node::Scope::Account(of_account("main"));
    refused_as_aimed_elsewhere(HoldSource::Kernel, scope, named, HoldReason::Startup).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_release_aimed_at_another_reason_is_refused() {
    let (scope, named) = (OperatorScope::Node, node::Scope::Node);
    refused_as_aimed_elsewhere(HoldSource::Kernel, scope, named, HoldReason::Operator).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn the_release_of_one_of_two_holds_leaves_the_other() {
    let mut stored = reconciled(|_| {}).await;
    let scope = OperatorScope::Node;
    stored.command(OperatorCommand::Halt { scope }).await;
    assert_eq!(stored.release().await, [DecisionCode::HoldReleased]);
    stored.release_findings().await;
    assert!(!holds(&stored.driver, Reason::Startup));
    stored.kept(Reason::Operator).await;

    let second = OperatorCommand::ReleaseHold {
        source: HoldSource::Controls,
        scope: OperatorScope::Node,
        reason: HoldReason::Operator,
    };
    assert_eq!(stored.decided(second).await, [DecisionCode::HoldReleased]);
    stored.places().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn readiness_and_an_agreeing_report_release_nothing_without_the_operator() {
    let mut stored = Stored::running(BuyEachBar { while_halted: true }, |_| {}).await;
    stored.ready().await;
    let request = stored.report("main").await;
    assert!(stored.driver.status.borrow().ready());
    assert_eq!(stored.results(request).await.0, Some(BooksResult::Agreed));
    stored.kept(Reason::Startup).await;
    let turns = stored.turns().await;
    // The one hold that is released without a command is the audit log's, which its own healthy
    // reading clears.
    let released: Vec<_> = turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(Fact::Hold(change)) if !change.placed => Some(change.hold.reason),
            _ => None,
        })
        .collect();
    assert_eq!(released, [node::Reason::AuditLog]);
    // The start-up hold and the missed bar's are both still there.
    assert_eq!(held(&stored.driver).len(), 2, "{:?}", held(&stored.driver));
    stored.passes().await;
}
