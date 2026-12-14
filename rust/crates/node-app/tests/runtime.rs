//! A released stored node and the runtime around the guard: the row Runtime of the design's "Proof
//! before a place leaves". Each case commits an order's command, changes one condition and shows
//! that no dispatch starts. That a command left unsettled comes back as unknown after a restart is
//! `a_place_owed_when_the_process_ends_returns_as_unknown` of `shadow.rs`.

use node_runtime::{BridgeError, RunError, ShutdownError};

use super::*;

impl Stored {
    /// Run `statement` as the owner of the database.
    async fn as_owner(&mut self, statement: String) {
        let executed = self.node.db.owner.execute(statement.as_str());
        tokio::time::timeout(LIMIT, executed)
            .await
            .expect("the statement did not end")
            .unwrap();
    }

    /// No dispatch starts: the port gets nothing, the journal records no disposition and the
    /// order stays open with its reservation.
    async fn starts_no_dispatch(&mut self, place: &orders::PlaceOrder) {
        assert_eq!(self.dispatch().await, Dispatched::Blocked);
        assert_eq!(given(&mut self.driver), []);
        let turns = self.turns().await;
        assert_eq!(issued(&turns[self.since..]), [place.command_id]);
        assert_eq!(returned(&turns), [vec![], vec![]]);
        assert_eq!(order_status(&self.driver), Some(Status::PendingNew));
        assert_eq!(reservations(&self.driver), 1);
        nothing_written(&self.connector).await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_dispatch_starts_while_the_clock_reads_behind() {
    let (mut stored, place) = Stored::staged(|_| {}).await;
    // The clock has not moved since the last committed turn.
    let last = stored.now();
    stored.pass_time(-1);
    stored.starts_no_dispatch(&place).await;
    stored.node.clock.0.store(last, Ordering::SeqCst);
    stored.sends(&place).await;
}

/// The store refuses the append of the turn that follows, so the runner keeps that turn's input
/// and tries it again. The input, the session reported up once more, changes nothing the guard
/// reads.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_dispatch_starts_while_an_append_is_unresolved() {
    let (mut stored, place) = Stored::staged(|_| {}).await;
    let writer = format!("{}_writer", stored.node.db.schema);
    stored
        .as_owner(format!("REVOKE INSERT ON journal_turn FROM {writer}"))
        .await;
    let mut sources = Sources::default();
    sources.sources.push(local(4, [session("XNAS")]));
    let bridge = stored.driver.inbound.as_mut().unwrap();
    let turned = tokio::time::timeout(LIMIT, bridge.turn_with(&mut stored.driver.runner, &mut sources))
        .await
        .expect("the turn did not end");
    assert!(
        matches!(turned, Err(BridgeError::Run(RunError::NotCommitted(_)))),
        "{turned:?}"
    );
    stored.starts_no_dispatch(&place).await;

    stored
        .as_owner(format!("GRANT INSERT ON journal_turn TO {writer}"))
        .await;
    stored.turn(&mut Sources::default()).await;
    stored.sends(&place).await;
}

/// Shutdown is first requested with no time left, which leaves `Stop` uncommitted, and then
/// completed.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_dispatch_starts_after_shutdown_was_requested() {
    let (mut stored, place) = Stored::staged(|_| {}).await;
    let requested = stored
        .driver
        .runner
        .shutdown(std::future::ready(()), async |_| {})
        .await;
    assert!(matches!(requested, Err(ShutdownError::Deadline)), "{requested:?}");
    assert!(!lifecycle(&stored.turns().await).any(|input| input == LifecycleInput::Stop));
    stored.starts_no_dispatch(&place).await;

    let deadline = tokio::time::sleep(LIMIT);
    let completed = stored.driver.runner.shutdown(deadline, async |_| {}).await;
    assert!(completed.is_ok(), "{completed:?}");
    assert_eq!(
        lifecycle(&stored.turns().await).last(),
        Some(LifecycleInput::Stop)
    );
    stored.starts_no_dispatch(&place).await;
    stored.close().await;

    let (stored, place) = Stored::staged(|_| {}).await;
    stored.sends(&place).await;
}
