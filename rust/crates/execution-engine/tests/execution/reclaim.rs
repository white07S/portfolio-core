//! Reclaiming closed orders when the partition is full: which orders may leave, and what arrives
//! for one that has.

use controls_engine::SweptOrders;
use execution_engine::{KillMark, ReportOrder, ReportRow, SendState};
use orders::CommandOutcome;
use risk_engine::RiskScope;

use super::*;

/// When the first orders are placed, and when they close: both long enough before [`NOW`] for
/// the one second of retention to have passed.
const PLACED: Timestamp = Timestamp::from_unix_nanos(-6_000_000_000);
const CLOSED: Timestamp = Timestamp::from_unix_nanos(-5_000_000_000);
/// When a later order arrives, before its command's deadline.
const NOW: Timestamp = Timestamp::from_unix_nanos(-1_000_000);

/// Places a purchase from a fresh chain, so that risk takes an id again.
fn place_at(
    state: &mut ExecutionState,
    id: &str,
    now: Timestamp,
    out: &mut Seen,
) -> Result<ClientOrderId, Error<Infallible>> {
    let cleared = Chain::new().cleared(id, 600);
    state.place(cleared, now, out)?;
    Ok(id_of(id))
}

/// Orders `ids`, placed and acknowledged long ago.
fn working(state: &mut ExecutionState, ids: &[&str], out: &mut Seen) {
    for id in ids {
        let order = place_at(state, id, PLACED, out).unwrap();
        state
            .venue_event(account(), order, &OrderEvent::Acknowledged, PLACED, out)
            .unwrap();
    }
}

fn close(state: &mut ExecutionState, id: &str, at: Timestamp, out: &mut Seen) {
    state
        .venue_event(account(), id_of(id), &OrderEvent::Cancelled, at, out)
        .unwrap();
}

fn held(state: &ExecutionState) -> Vec<&str> {
    state
        .orders()
        .map(|tracked| tracked.order().client_order_id().as_str())
        .collect()
}

/// The execution `id`, executed when its order closed.
fn old_execution(id: &str, order: &str, units: i64) -> Execution {
    let mut execution = execution(id, id_of(order), units);
    execution.fill.executed_at = CLOSED;
    execution
}

/// A full table of two whose closed order `a`, filled in full, has left for `c`.
fn reclaimed(books: &mut Books) -> (ExecutionState, Execution, Seen) {
    let (mut state, mut out) = (state(2), Seen::default());
    working(&mut state, &["a", "b"], &mut out);
    let booked = old_execution("exec-1", "a", 10);
    state.fill(&booked, CLOSED, books, &mut out).unwrap();
    place_at(&mut state, "c", NOW, &mut out).unwrap();
    assert_eq!(held(&state), ["b", "c"]);
    (state, booked, Seen::default())
}

#[test]
fn a_closed_order_leaves_only_when_room_is_needed_and_its_retention_has_passed() {
    let (mut state, mut out) = (state(3), Seen::default());
    working(&mut state, &["a", "b"], &mut out);
    // One second of retention, to the nanosecond.
    close(
        &mut state,
        "a",
        Timestamp::from_unix_nanos(NOW.unix_nanos() - 1_000_000_000),
        &mut out,
    );
    place_at(&mut state, "c", NOW, &mut out).unwrap();
    assert_eq!(held(&state), ["a", "b", "c"], "there is room");
    assert_eq!(place_at(&mut state, "d", NOW, &mut out), Err(Error::OrdersFull));
    let later = Timestamp::from_unix_nanos(NOW.unix_nanos() + 1);
    place_at(&mut state, "d", later, &mut out).unwrap();
    assert_eq!(held(&state), ["b", "c", "d"]);
}

#[test]
fn a_longer_retention_keeps_a_closed_order_longer_and_a_shorter_one_is_refused() {
    let mut settings = settings(1, 8);
    settings.closed_order_retention = Some(999_999_999);
    assert_eq!(
        ExecutionState::try_new(&settings).unwrap_err(),
        SettingsError::ClosedOrderRetention
    );
    settings.closed_order_retention = Some(10_000_000_000);
    let mut state = ExecutionState::try_new(&settings).unwrap();
    let mut out = Seen::default();
    working(&mut state, &["a"], &mut out);
    close(&mut state, "a", CLOSED, &mut out);
    assert_eq!(place_at(&mut state, "b", NOW, &mut out), Err(Error::OrdersFull));
}

#[test]
fn an_open_order_and_one_with_an_unresolved_command_are_kept() {
    let (mut state, mut out) = (state(2), Seen::default());
    working(&mut state, &["a", "b"], &mut out);
    state.cancel(id_of("a"), None, PLACED, &mut out).unwrap();
    let cancel = out.commands.last().unwrap().command_id();
    state
        .delivery(cancel, id_of("a"), &CommandOutcome::Unknown, PLACED, &mut out)
        .unwrap();
    // Closed, with a cancel of unknown outcome.
    state
        .fill(&old_execution("exec-1", "a", 10), CLOSED, &mut books(2), &mut out)
        .unwrap();
    assert_eq!(place_at(&mut state, "c", NOW, &mut out), Err(Error::OrdersFull));
    // The answer settles it, and its retention counts from the answer.
    let confirmed = OrderEvent::CommandConfirmed { command_id: cancel };
    state
        .venue_event(account(), id_of("a"), &confirmed, CLOSED, &mut out)
        .unwrap();
    place_at(&mut state, "c", NOW, &mut out).unwrap();
    assert_eq!(held(&state), ["b", "c"]);
}

#[test]
fn a_late_report_and_a_late_fill_change_nothing_and_are_never_booked_twice() {
    let mut books = books(2);
    let (mut state, booked, mut out) = reclaimed(&mut books);
    let cash = books.0.cash().to_vec();
    let before: Vec<SavedOrder> = state.orders().map(SavedOrder::from).collect();
    let id = id_of("a");
    let place = command_id("node-a-1");

    // A repeat of the booked fill, and one that was never booked.
    state.fill(&booked, NOW, &mut books, &mut out).unwrap();
    let never = execution("exec-2", id, 1);
    state.fill(&never, NOW, &mut books, &mut out).unwrap();
    // Venue reports and results of sending, and a command held back or given back.
    state
        .venue_event(account(), id, &OrderEvent::Cancelled, NOW, &mut out)
        .unwrap();
    state
        .delivery(place, id, &CommandOutcome::Success, NOW, &mut out)
        .unwrap();
    state.undelivered(place, id, NOW, &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::UnknownOrder; 5]);
    assert_eq!(out.holds, [(account(), Reason::UnknownOrder); 3]);
    // The dispatcher reports what it holds back itself.
    state.command_refused(place, NOW, &mut out).unwrap();
    state.not_found(account(), place, id, NOW, NOW, &mut out).unwrap();
    state.absent(account(), place, id, NOW, NOW, &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::UnknownOrder]);
    assert!(out.commands.is_empty() && out.orders.is_empty() && out.queries.is_empty());
    assert_eq!(books.0.cash(), cash);
    assert!(state.orders().map(SavedOrder::from).eq(before));
    assert!(state.ledger().is_empty());

    // Even under a client order id that was wrongly used again, the repeat is too old.
    close(&mut state, "b", CLOSED, &mut out);
    place_at(&mut state, "a", NOW, &mut out).unwrap();
    out.refusals.clear();
    state.fill(&booked, NOW, &mut books, &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::ExecutionTooOld]);
    assert_eq!(books.0.cash(), cash);
}

#[test]
fn a_fee_is_confirmed_while_its_order_is_held_and_not_after() {
    let (mut state, mut out) = (state(2), Seen::default());
    working(&mut state, &["a", "b"], &mut out);
    let booked = old_execution("exec-1", "a", 10);
    state.fill(&booked, CLOSED, &mut books(2), &mut out).unwrap();
    assert!(state.association(&booked).is_some());
    // Past the horizon and the retention, but nothing has needed the room.
    state
        .reconcile(command_id("report-1"), account(), NOW, &mut out)
        .unwrap();
    assert!(state.association(&booked).is_some());
    assert!(
        state
            .ledger()
            .get(&account(), &booked.fill.execution_id)
            .is_some()
    );

    place_at(&mut state, "c", NOW, &mut out).unwrap();
    assert_eq!(state.association(&booked), None);
    // Nor can the books confirm it from the ledger.
    assert_eq!(state.ledger().get(&account(), &booked.fill.execution_id), None);
}

#[test]
fn a_report_row_restarts_the_retention_of_the_order_it_names() {
    for names_an_execution in [false, true] {
        let (mut state, mut out) = (state(1), Seen::default());
        working(&mut state, &["a"], &mut out);
        close(&mut state, "a", CLOSED, &mut out);
        let order = state.order(&id_of("a")).unwrap().order();
        let row = if names_an_execution {
            ReportRow::Execution(old_execution("exec-1", "a", 10))
        } else {
            ReportRow::Order(ReportOrder {
                client_order_id: id_of("a"),
                quantity: order.quantity(),
                filled: order.filled(),
                phase: order.phase(),
            })
        };
        let request = command_id("report-1");
        state.reconcile(request, account(), CLOSED, &mut out).unwrap();
        state.report_row(request, account(), Some(row), NOW);
        assert_eq!(place_at(&mut state, "b", NOW, &mut out), Err(Error::OrdersFull));
        // One second after the row, and a nanosecond.
        let later = Timestamp::from_unix_nanos(NOW.unix_nanos() + 1_000_000_001);
        let cleared = Chain::new().cleared("b", 600);
        let placed = state.place(cleared, later, &mut out);
        assert_ne!(placed, Err(Error::OrdersFull));
    }
}

#[test]
fn a_fill_executed_later_than_it_was_taken_counts_from_its_execution() {
    let (mut state, mut out) = (state(1), Seen::default());
    working(&mut state, &["a"], &mut out);
    // The venue's clock runs ahead of the node's.
    let mut ahead = old_execution("exec-1", "a", 10);
    ahead.fill.executed_at = NOW;
    state.fill(&ahead, CLOSED, &mut books(2), &mut out).unwrap();
    assert_eq!(place_at(&mut state, "b", NOW, &mut out), Err(Error::OrdersFull));
}

#[test]
fn a_kill_sweep_completes_across_reclaimed_orders() {
    let mut settings = settings(3, 8);
    settings.capacity.sweep_step = 1;
    let mut state = ExecutionState::try_new(&settings).unwrap();
    let mut out = Seen::default();
    working(&mut state, &["a", "b", "c"], &mut out);
    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(PLACED, &mut out).unwrap();
    // The sweep has passed `a`, which it stands after; `b` closes with its cancel still due.
    close(&mut state, "a", CLOSED, &mut out);
    close(&mut state, "b", CLOSED, &mut out);
    let progress = state.sweep_progress();
    assert_eq!((progress.due, state.sweep_cursor()), (2, Some(id_of("a"))));

    place_at(&mut state, "d", NOW, &mut out).unwrap();
    assert_eq!(held(&state), ["b", "c", "d"], "a due order stays");
    assert_eq!(state.sweep_progress().due, 2);
    assert_eq!(state.sweep_cursor(), Some(id_of("a")));

    state.sweep(NOW, &mut out).unwrap();
    assert_eq!(state.order(&id_of("b")).unwrap().kill_mark(), KillMark::Requested);
    out.commands.clear();
    state.sweep(NOW, &mut out).unwrap();
    let [cancel] = out.commands.as_slice() else {
        panic!("one cancel")
    };
    assert_eq!(cancel.client_order_id(), id_of("c"));
    assert_eq!(state.sweep_progress().due, 0);
    assert_eq!(
        state.order(&id_of("c")).unwrap().cancel().unwrap().send,
        SendState::Staged
    );

    close(&mut state, "c", CLOSED, &mut out);
    state.sweep(NOW, &mut out).unwrap();
    assert_eq!(held(&state), ["b", "c", "d"]);
    assert!(!state.resolved(RiskScope::Node), "`d` is open");
}

#[test]
fn a_restore_after_reclaiming_is_the_run_that_reclaimed_and_reclaiming_allocates_nothing() {
    let (mut state, mut out) = (state(2), Seen::default());
    let mut copy = ExecutionState::try_new(&settings(2, 8)).unwrap();
    let mut books = books(2);
    working(&mut state, &["a", "b"], &mut out);
    state
        .fill(&old_execution("exec-1", "a", 10), CLOSED, &mut books, &mut out)
        .unwrap();
    let next = Chain::new().cleared("c", 600);
    let counted = allocation_counter::measure(|| {
        state.place(next, NOW, &mut out).unwrap();
        copy.copy_from(&state);
    });
    assert_eq!(counted.count_total, 0);

    let saved: Vec<SavedOrder> = state.orders().map(SavedOrder::from).collect();
    let executions: Vec<Execution> = state.ledger().entries().cloned().collect();
    let mut restored = ExecutionState::try_new(&settings(2, 8)).unwrap();
    restored
        .restore(state.issued(), saved, state.ledger().observed_at(), executions)
        .unwrap();
    for other in [&copy, &restored] {
        assert!(other.orders().eq(state.orders()));
        assert_eq!(other.ledger(), state.ledger());
        assert_eq!(other.issued(), state.issued());
    }
}
