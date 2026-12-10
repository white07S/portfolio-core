//! A kill's sweep: bounded, resumable, and never taking a requested cancel for a closed order.

use controls_engine::SweptOrders;
use execution_engine::{KillMark, SendState};
use orders::CommandOutcome;
use risk_engine::RiskScope;

use super::*;

const SENT: Timestamp = Timestamp::from_unix_nanos(-500_000);

fn one_a_turn(orders: usize) -> ExecutionState {
    let mut settings = settings(orders, 8);
    settings.capacity.sweep_step = 1;
    ExecutionState::try_new(&settings).unwrap()
}

fn progress(due: u32, unresolved: u32) -> SweepProgress {
    SweepProgress { due, unresolved }
}

/// Orders `ids`, placed and acknowledged, with the output emptied.
fn working(state: &mut ExecutionState, chain: &mut Chain, ids: &[&str], out: &mut Seen) {
    for id in ids {
        let order = placed(state, chain, id, out);
        state
            .venue_event(account(), order, &OrderEvent::Acknowledged, ms(1), out)
            .unwrap();
    }
    *out = Seen::default();
}

fn mark(state: &ExecutionState, id: &str) -> KillMark {
    state.order(&id_of(id)).unwrap().kill_mark()
}

#[test]
fn a_kill_stages_nothing_and_the_sweep_cancels_a_bounded_number_a_turn() {
    let (mut state, mut chain, mut out) = (one_a_turn(4), Chain::new(), Seen::default());
    working(&mut state, &mut chain, &["a", "b"], &mut out);

    state.kill(RiskScope::Node, &mut out).unwrap();
    assert!(out.commands.is_empty());
    assert_eq!(out.sweeps, [2]);
    assert_eq!(state.sweep_progress(), progress(2, 2));

    state.sweep(ms(1), &mut out).unwrap();
    assert_eq!(out.commands.len(), 1);
    assert_eq!(out.commands[0].client_order_id(), id_of("a"));
    assert_eq!(out.sweeps.last(), Some(&1));
    assert_eq!(
        (mark(&state, "a"), mark(&state, "b")),
        (KillMark::Requested, KillMark::Due)
    );

    state.sweep(ms(2), &mut out).unwrap();
    assert_eq!(out.commands[1].client_order_id(), id_of("b"));
    // Every cancel is requested, and that closes nothing.
    assert_eq!(out.sweeps.last(), Some(&0));
    assert_eq!(state.sweep_progress(), progress(0, 2));
    assert!(!state.resolved(RiskScope::Node));
    state.sweep(ms(3), &mut out).unwrap();
    assert_eq!(out.commands.len(), 2);

    // A second kill keeps the outstanding cancels and their ids.
    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(ms(3), &mut out).unwrap();
    state.sweep(ms(3), &mut out).unwrap();
    assert_eq!((out.commands.len(), state.issued()), (2, 4));

    for id in ["a", "b"] {
        state
            .venue_event(account(), id_of(id), &OrderEvent::Cancelled, ms(1), &mut out)
            .unwrap();
    }
    assert_eq!(state.sweep_progress(), progress(0, 0));
    assert!(state.resolved(RiskScope::Node));
    assert!(out.refusals.is_empty() && out.holds.is_empty());
}

#[test]
fn only_the_killed_scope_is_swept() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    working(&mut state, &mut chain, &["a"], &mut out);
    for scope in [
        RiskScope::Instrument(instrument("OTHER")),
        RiskScope::Strategy(StrategyTag(9)),
        RiskScope::Account(Scope::new("V1", "A2").unwrap()),
    ] {
        state.kill(scope, &mut out).unwrap();
        state.sweep(ms(1), &mut out).unwrap();
        assert!(state.resolved(scope));
    }
    assert!(out.commands.is_empty());
    for scope in [
        RiskScope::Instrument(instrument("ACME")),
        RiskScope::Strategy(ME),
        RiskScope::Account(account()),
    ] {
        assert!(!state.resolved(scope));
    }
    state.kill(RiskScope::Strategy(ME), &mut out).unwrap();
    state.sweep(ms(1), &mut out).unwrap();
    assert_eq!(out.commands.len(), 1);
}

#[test]
fn a_cancel_that_did_not_succeed_is_evidence_and_a_later_kill_tries_again() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    working(&mut state, &mut chain, &["a"], &mut out);
    let id = id_of("a");
    let refused = CommandOutcome::Refused {
        code: RejectCode::Other,
    };
    let sweep = |state: &mut ExecutionState, out: &mut Seen| {
        state.kill(RiskScope::Node, out).unwrap();
        state.sweep(ms(-1), out).unwrap();
        out.commands.last().unwrap().command_id()
    };

    // Refused by the transport, as a read-only connection does.
    let first = sweep(&mut state, &mut out);
    state.delivery(first, id, &refused, SENT, &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::CancelIncomplete]);

    // Refused before it left.
    let second = sweep(&mut state, &mut out);
    assert_ne!(first, second);
    state.command_refused(second, ms(1), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::CancelIncomplete]);

    // Refused by the venue.
    let third = sweep(&mut state, &mut out);
    let event = OrderEvent::CommandRefused {
        command_id: third,
        code: RejectCode::Other,
    };
    state.venue_event(account(), id, &event, ms(1), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::CancelIncomplete]);

    // No reply: it is asked about, never replaced.
    let fourth = sweep(&mut state, &mut out);
    state
        .delivery(fourth, id, &CommandOutcome::Unknown, SENT, &mut out)
        .unwrap();
    assert_eq!(out.reasons(), [Reason::DeliveryUnknown, Reason::CancelIncomplete]);
    assert_eq!(out.queries.len(), 1);
    out.commands.clear();
    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(ms(100), &mut out).unwrap();
    assert!(out.commands.is_empty());
    assert_eq!(out.reasons(), [Reason::CancelIncomplete]);
    assert_eq!(out.queries.len(), 2);
    assert_eq!(state.sweep_progress(), progress(0, 1));
    assert!(!state.resolved(RiskScope::Node));
}

#[test]
fn an_unknown_place_is_cancelled_and_asked_about_and_a_terminal_order_with_an_unknown_command_stays_open() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    let place = out.commands[0].command_id();
    state
        .delivery(place, id, &CommandOutcome::Unknown, SENT, &mut out)
        .unwrap();
    out = Seen::default();

    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(ms(-1), &mut out).unwrap();
    let cancel = out.commands[0].command_id();
    assert_eq!(out.queries.len(), 1);

    state
        .delivery(cancel, id, &CommandOutcome::Unknown, SENT, &mut out)
        .unwrap();
    state
        .venue_event(account(), id, &OrderEvent::Cancelled, ms(1), &mut out)
        .unwrap();
    // The cancel's own outcome is still unknown.
    assert!(!state.resolved(RiskScope::Node));
    out.reasons();
    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(ms(-1), &mut out).unwrap();
    assert_eq!(out.commands.len(), 1);
    assert_eq!(out.reasons(), [Reason::CancelIncomplete]);
    let confirmed = OrderEvent::CommandConfirmed { command_id: cancel };
    state
        .venue_event(account(), id, &confirmed, ms(1), &mut out)
        .unwrap();
    assert!(state.resolved(RiskScope::Node));
}

#[test]
fn a_place_that_never_left_resolves_its_order_and_its_cancel_is_no_contradiction() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    let place = out.commands[0].command_id();
    out = Seen::default();
    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(ms(-1), &mut out).unwrap();
    let cancel = out.commands[0].command_id();

    state.command_refused(place, ms(1), &mut out).unwrap();
    let refused = CommandOutcome::Refused {
        code: RejectCode::Other,
    };
    state.delivery(cancel, id, &refused, SENT, &mut out).unwrap();
    assert_eq!(status(&state, id), Status::NeverSent);
    assert!(out.refusals.is_empty() && out.holds.is_empty());
    assert!(state.resolved(RiskScope::Node));
}

#[test]
fn a_sweep_resumes_from_saved_state_and_allocates_nothing() {
    let (mut state, mut chain, mut out) = (one_a_turn(4), Chain::new(), Seen::default());
    working(&mut state, &mut chain, &["a", "b"], &mut out);
    let mut copy = one_a_turn(4);
    let counted = allocation_counter::measure(|| {
        state.kill(RiskScope::Node, &mut out).unwrap();
        state.sweep(ms(1), &mut out).unwrap();
        copy.copy_from(&state);
        assert!(!copy.resolved(RiskScope::Node));
    });
    assert_eq!(counted.count_total, 0);

    let saved: Vec<SavedOrder> = state.orders().map(SavedOrder::from).collect();
    let mut restored = one_a_turn(4);
    restored
        .restore(
            state.issued(),
            saved,
            state.ledger().observed_at(),
            std::iter::empty(),
        )
        .unwrap();
    // The cursor is part of what is saved, and one past an order still due is refused.
    assert_eq!(state.sweep_cursor(), Some(id_of("a")));
    assert_eq!(copy.sweep_cursor(), Some(id_of("a")));
    assert!(restored.restore_sweep(Some(id_of("b"))).is_err());
    restored.restore_sweep(state.sweep_cursor()).unwrap();
    assert_eq!(restored.sweep_progress(), progress(1, 2));
    let counted = allocation_counter::measure(|| restored.sweep(ms(2), &mut out).unwrap());
    assert_eq!(counted.count_total, 0);
    assert_eq!(out.commands.last().unwrap().client_order_id(), id_of("b"));
    assert_eq!(
        restored.order(&id_of("b")).unwrap().cancel().unwrap().send,
        SendState::Staged
    );
    assert_eq!(restored.sweep_cursor(), None);
    assert_eq!(size_of::<SweepProgress>(), 8);
}

#[test]
fn a_second_kill_during_a_sweep_starts_again_and_cancels_no_order_twice() {
    let (mut state, mut chain, mut out) = (one_a_turn(4), Chain::new(), Seen::default());
    working(&mut state, &mut chain, &["a", "b", "c"], &mut out);
    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(ms(1), &mut out).unwrap();
    assert_eq!(state.sweep_cursor(), Some(id_of("a")));

    state.kill(RiskScope::Node, &mut out).unwrap();
    assert_eq!(state.sweep_cursor(), None);
    assert_eq!(out.sweeps.last(), Some(&3));
    for _ in 0..3 {
        state.sweep(ms(1), &mut out).unwrap();
    }
    let cancelled: Vec<_> = out.commands.iter().map(Command::client_order_id).collect();
    assert_eq!(cancelled, [id_of("a"), id_of("b"), id_of("c")]);
    assert_eq!(out.sweeps.last(), Some(&0));
}

#[test]
fn orders_added_and_closed_between_turns_move_no_marked_order_past_the_sweep() {
    let (mut state, mut chain, mut out) = (one_a_turn(8), Chain::new(), Seen::default());
    working(&mut state, &mut chain, &["b", "d", "f"], &mut out);
    state.kill(RiskScope::Node, &mut out).unwrap();
    state.sweep(ms(1), &mut out).unwrap();

    // One order before the cursor and one after it, and a marked one closes.
    working(&mut state, &mut chain, &["a", "c"], &mut out);
    state
        .venue_event(account(), id_of("d"), &OrderEvent::Cancelled, ms(1), &mut out)
        .unwrap();
    // One order of the table a turn: `c`, which no kill marked, then `d`, which closed, then `f`.
    for (looked_at, cancels) in [("c", 0), ("d", 0), ("f", 1)] {
        state.sweep(ms(1), &mut out).unwrap();
        assert_eq!(out.commands.len(), cancels, "{looked_at}");
        assert_eq!(state.sweep_cursor(), (looked_at != "f").then(|| id_of(looked_at)));
    }
    assert_eq!(out.commands[0].client_order_id(), id_of("f"));
    // The end of the table is reached, so nothing is due.
    assert_eq!(out.sweeps, [2, 1, 0]);
    assert_eq!(state.sweep_progress(), progress(0, 2));
    assert_eq!(state.sweep_cursor(), None);
    assert_eq!(
        (mark(&state, "a"), mark(&state, "c")),
        (KillMark::None, KillMark::None)
    );
}
