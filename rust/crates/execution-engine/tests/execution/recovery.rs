//! Delivery outcomes, the questions they raise, order reports and the retry decision.

use execution_engine::{
    BehaviourSetting, DuplicateSendSetting, ReportAgreement, ReportEnd, ReportOrder, ReportRow, Retry,
    SendState, VenueGuarantees, VenueSettings,
};
use orders::CommandOutcome;

use super::*;

const NOW: Timestamp = Timestamp::from_unix_nanos(-500_000);
const IDEMPOTENT: VenueGuarantees = VenueGuarantees {
    absence_is_final: false,
    idempotent_resend: true,
};
const FINAL_ABSENCE: VenueGuarantees = VenueGuarantees {
    absence_is_final: true,
    idempotent_resend: false,
};

fn rejected() -> CommandOutcome {
    CommandOutcome::Refused {
        code: RejectCode::InsufficientFunds,
    }
}

/// The settings entry declaring a venue's behaviour.
fn declared(venue: &str, duplicate_send: DuplicateSendSetting, absence_is_final: bool) -> VenueSettings {
    VenueSettings {
        venue: venue.into(),
        behaviour: BehaviourSetting {
            duplicate_send,
            absence_is_final,
        },
    }
}

fn declaring(venues: Vec<VenueSettings>) -> ExecutionState {
    let mut settings = settings(4, 8);
    settings.venues = venues;
    ExecutionState::try_new(&settings).unwrap()
}

fn idempotent() -> ExecutionState {
    declaring(vec![declared("V1", DuplicateSendSetting::Idempotent, false)])
}

/// An order whose place was sent and whose reply was lost.
fn lost(state: &mut ExecutionState, chain: &mut Chain, id: &str, out: &mut Seen) -> ClientOrderId {
    let order = placed(state, chain, id, out);
    let command = out.commands.last().unwrap().command_id();
    state
        .delivery(command, order, &CommandOutcome::Unknown, ms(-1), out)
        .unwrap();
    order
}

fn place_send(state: &ExecutionState, id: ClientOrderId) -> SendState {
    state.order(&id).unwrap().place().unwrap().send
}

#[test]
fn a_lost_reply_keeps_the_order_halts_and_asks_under_the_original_ids() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = lost(&mut state, &mut chain, "a", &mut out);

    let query = Query::Command {
        scope: account(),
        command_id: command_id("node-a-1"),
        client_order_id: id,
    };
    assert_eq!(status(&state, id), Status::PendingNew);
    assert_eq!(place_send(&state, id), SendState::Unknown { since: ms(-1) });
    assert_eq!(out.queries, [query]);
    assert_eq!(out.holds, [(account(), Reason::DeliveryUnknown)]);
    assert_eq!(out.reasons(), [Reason::DeliveryUnknown]);
    // The same result again asks nothing new.
    state
        .delivery(
            command_id("node-a-1"),
            id,
            &CommandOutcome::Unknown,
            ms(0),
            &mut out,
        )
        .unwrap();
    assert_eq!(out.queries.len(), 1);
    assert_eq!(place_send(&state, id), SendState::Unknown { since: ms(-1) });
    // The order may be at the venue, so it cannot be recorded as never sent.
    state
        .command_refused(command_id("node-a-1"), ms(1), &mut out)
        .unwrap();
    assert_eq!(status(&state, id), Status::PendingNew);
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    // The venue's own fact settles it.
    state
        .venue_event(account(), id, &OrderEvent::Acknowledged, ms(1), &mut out)
        .unwrap();
    assert_eq!(place_send(&state, id), SendState::Delivered);
    assert_eq!(status(&state, id), Status::Working);
}

#[test]
fn success_records_delivery_only_and_a_refusal_rejects_the_place() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let a = placed(&mut state, &mut chain, "a", &mut out);
    let b = placed(&mut state, &mut chain, "b", &mut out);
    state
        .delivery(command_id("node-a-1"), a, &CommandOutcome::Success, NOW, &mut out)
        .unwrap();
    assert_eq!(status(&state, a), Status::PendingNew);
    assert_eq!(place_send(&state, a), SendState::Delivered);
    state
        .delivery(command_id("node-a-2"), b, &rejected(), NOW, &mut out)
        .unwrap();
    assert_eq!(status(&state, b), Status::Rejected);
    assert_eq!(
        state.order(&b).unwrap().order().reject_code(),
        Some(RejectCode::InsufficientFunds)
    );
    assert!(out.holds.is_empty() && out.queries.is_empty());
}

#[test]
fn a_reply_the_venues_facts_overtook_changes_nothing() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    state
        .fill(&execution("exec-1", id, 4), ns(800), &mut books(2), &mut out)
        .unwrap();
    state
        .delivery(
            command_id("node-a-1"),
            id,
            &CommandOutcome::Unknown,
            NOW,
            &mut out,
        )
        .unwrap();
    assert_eq!(place_send(&state, id), SendState::Delivered);
    assert!(out.holds.is_empty() && out.queries.is_empty());
}

#[test]
fn a_result_that_is_not_of_the_order_is_refused() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let a = placed(&mut state, &mut chain, "a", &mut out);
    placed(&mut state, &mut chain, "b", &mut out);
    // Another order's command, ids never issued, and one of another namespace.
    for id in ["node-a-2", "node-a-0", "node-a-9", "other-1"] {
        state
            .delivery(command_id(id), a, &CommandOutcome::Success, NOW, &mut out)
            .unwrap();
        assert_eq!(out.reasons(), [Reason::OrderContradiction], "{id}");
    }
    state
        .delivery(
            command_id("node-a-1"),
            id_of("none"),
            &CommandOutcome::Unknown,
            NOW,
            &mut out,
        )
        .unwrap();
    assert_eq!(out.reasons(), [Reason::UnknownOrder]);
    assert_eq!(place_send(&state, a), SendState::Staged);
    assert!(out.queries.is_empty());
}

#[test]
fn an_unknown_cancel_stays_outstanding_until_a_correlated_answer() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    state.cancel(id, None, ms(1), &mut out).unwrap();
    let cancel = command_id("node-a-2");
    state
        .delivery(cancel, id, &CommandOutcome::Unknown, ms(1), &mut out)
        .unwrap();
    assert!(state.order(&id).unwrap().order().unresolved().eq([cancel]));
    assert_eq!(out.holds, [(account(), Reason::DeliveryUnknown)]);
    assert_eq!(out.queries.len(), 1);
    // Past its deadline, and still not replaced.
    state.cancel(id, None, ms(100), &mut out).unwrap();
    assert_eq!(out.commands.len(), 2);

    // A partial fill while the cancel is unresolved books as any fill.
    state
        .fill(&execution("exec-1", id, 4), ns(800), &mut books(2), &mut out)
        .unwrap();
    assert_eq!(status(&state, id), Status::PartiallyFilled);
    assert!(state.order(&id).unwrap().order().unresolved().eq([cancel]));

    state
        .delivery(cancel, id, &rejected(), ms(100), &mut out)
        .unwrap();
    assert_eq!(state.order(&id).unwrap().order().unresolved().count(), 0);
    assert_eq!(state.order(&id).unwrap().cancel(), None);
    state.cancel(id, None, ms(100), &mut out).unwrap();
    assert_eq!(out.commands.last().unwrap().command_id(), command_id("node-a-3"));
}

#[test]
fn only_a_venue_guarantee_in_time_permits_the_unchanged_command_again() {
    let unknown = SendState::Unknown { since: ms(10) };
    let decide = |send, observed, now, venue| Retry::decide(send, 20, ms(observed), ms(now), venue);
    let nothing = VenueGuarantees::default();
    assert_eq!(decide(unknown, 11, 12, nothing), Retry::Unproven);
    assert_eq!(decide(unknown, 11, 12, IDEMPOTENT), Retry::Resend);
    assert_eq!(decide(unknown, 11, 12, FINAL_ABSENCE), Retry::Resend);
    assert_eq!(decide(unknown, 9, 12, FINAL_ABSENCE), Retry::EarlyObservation);
    assert_eq!(decide(unknown, 19, 20, FINAL_ABSENCE), Retry::Expired);
    // Within one millisecond, an observation before the outcome was recorded is still early.
    let later = SendState::Unknown {
        since: Timestamp::from_unix_nanos(10_900_000),
    };
    let observed = Timestamp::from_unix_nanos(10_100_000);
    assert_eq!(
        Retry::decide(later, 20, observed, ms(12), FINAL_ABSENCE),
        Retry::EarlyObservation
    );
    for send in [SendState::Staged, SendState::Delivered] {
        assert_eq!(decide(send, 11, 12, FINAL_ABSENCE), Retry::NotUnknown);
    }
}

#[test]
fn not_found_changes_nothing_and_the_command_keeps_its_ids_and_deadline() {
    let (mut state, mut chain, mut out) = (idempotent(), Chain::new(), Seen::default());
    let id = lost(&mut state, &mut chain, "a", &mut out);
    out.reasons();
    let before = SavedOrder::from(state.order(&id).unwrap());
    let command = command_id("node-a-1");
    let ask = |state: &mut ExecutionState, scope, now, out: &mut Seen| {
        state.not_found(scope, command, id, ms(-1), now, out).unwrap()
    };
    assert_eq!(ask(&mut state, account(), ms(-1), &mut out), Retry::Resend);
    assert_eq!(out.reasons(), []);
    assert_eq!(ask(&mut state, account(), ms(5), &mut out), Retry::Expired);
    assert_eq!(out.reasons(), [Reason::CommandExpired]);
    let other = Scope::new("V1", "A2").unwrap();
    assert_eq!(ask(&mut state, other, ms(-1), &mut out), Retry::NotUnknown);
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    assert_eq!(SavedOrder::from(state.order(&id).unwrap()), before);
    // Nothing was staged for any of it.
    assert_eq!(out.commands.len(), 1);
    assert_eq!(state.issued(), 1);
}

#[test]
fn the_retry_decision_follows_what_the_settings_declare_for_the_venue() {
    use DuplicateSendSetting::{Idempotent, Refused};
    let cases = [
        (vec![], Retry::Unproven),
        (vec![declared("V2", Idempotent, true)], Retry::Unproven),
        // A refused second send would read as a refusal of the command.
        (vec![declared("V1", Refused, false)], Retry::Unproven),
        (vec![declared("V1", Refused, true)], Retry::Resend),
        (vec![declared("V1", Idempotent, false)], Retry::Resend),
    ];
    for (venues, expected) in cases {
        let (mut state, mut chain, mut out) = (declaring(venues), Chain::new(), Seen::default());
        let id = lost(&mut state, &mut chain, "a", &mut out);
        out.reasons();
        let command = command_id("node-a-1");
        let retry = state.not_found(account(), command, id, ms(-1), ms(-1), &mut out);
        assert_eq!(retry.unwrap(), expected);
    }
}

#[test]
fn a_venue_that_is_no_id_or_listed_twice_is_refused() {
    let refused = |venues| {
        let mut settings = settings(4, 8);
        settings.venues = venues;
        ExecutionState::try_new(&settings).unwrap_err()
    };
    let one = declared("V1", DuplicateSendSetting::Refused, false);
    assert_eq!(refused(vec![one.clone(), one]), SettingsError::DuplicateVenue);
    let none = declared("", DuplicateSendSetting::Refused, false);
    assert_eq!(refused(vec![none]), SettingsError::Venue);
}

fn row(state: &ExecutionState, id: ClientOrderId) -> ReportOrder {
    let order = state.order(&id).unwrap().order();
    ReportOrder {
        client_order_id: id,
        quantity: order.quantity(),
        filled: order.filled(),
        phase: order.phase(),
    }
}

fn end(rows: u64) -> ReportEnd {
    ReportEnd {
        rows,
        complete: true,
        cutoff: ms(0),
    }
}

/// Two working orders, one of them partly filled.
fn working(state: &mut ExecutionState, chain: &mut Chain, out: &mut Seen) -> [ClientOrderId; 2] {
    let ids = ["a", "b"].map(|name| {
        let id = placed(state, chain, name, out);
        state
            .venue_event(account(), id, &OrderEvent::Acknowledged, ms(1), out)
            .unwrap();
        id
    });
    state
        .fill(&execution("exec-1", ids[0], 4), ns(800), &mut books(2), out)
        .unwrap();
    ids
}

fn run(
    state: &mut ExecutionState,
    request: &str,
    rows: &[ReportRow],
    marker: ReportEnd,
    out: &mut Seen,
) -> ReportResult {
    let request = command_id(request);
    state.reconcile(request, account(), ms(0), out).unwrap();
    for row in rows {
        state.report_row(request, account(), Some(row.clone()), NOW);
    }
    state.report_end(request, account(), marker, out).unwrap();
    while let Some((request, scope)) = out.pending.pop() {
        state.report_continue(request, scope, out).unwrap();
    }
    assert_eq!(state.report(), None);
    out.reports.pop().unwrap().1
}

#[test]
fn a_matching_report_agrees() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let [a, b] = working(&mut state, &mut chain, &mut out);
    let rows = [
        ReportRow::Order(row(&state, b)),
        ReportRow::Order(row(&state, a)),
        ReportRow::Execution(execution("exec-1", a, 4)),
    ];
    assert_eq!(
        run(&mut state, "r-1", &rows, end(3), &mut out),
        ReportResult::Agreed
    );
    assert!(out.refusals.is_empty() && out.holds.is_empty());
    assert_eq!(
        out.queries,
        [Query::Report {
            scope: account(),
            request_id: command_id("r-1"),
            // The ledger's retention of a second back.
            since: ms(-1_000),
        }]
    );
}

#[test]
fn only_the_latest_report_of_an_account_leaves_an_agreement() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let [a, b] = working(&mut state, &mut chain, &mut out);
    let rows = [ReportRow::Order(row(&state, a)), ReportRow::Order(row(&state, b))];
    run(&mut state, "r-1", &rows, end(2), &mut out);
    let agreed = ReportAgreement {
        scope: account(),
        request_id: command_id("r-1"),
        requested_at: ms(0),
        cutoff: ms(0),
    };
    assert_eq!(state.report_agreement(&account()), Some(agreed));

    // Asking again forgets it, and a report that differs or is incomplete leaves none.
    state
        .reconcile(command_id("r-2"), account(), ms(0), &mut out)
        .unwrap();
    assert_eq!(state.report_agreement(&account()), None);
    for (request, marker) in [("r-3", end(0)), ("r-4", end(1))] {
        run(&mut state, "r-1", &rows, end(2), &mut out);
        run(&mut state, request, &[], marker, &mut out);
        assert_eq!(state.report_agreement(&account()), None, "{request}");
    }

    assert!(state.restore_agreements([agreed, agreed]).is_err());
    state.restore_agreements([agreed]).unwrap();
    assert_eq!(state.report_agreements().collect::<Vec<_>>(), [&agreed]);
}

#[test]
fn differences_are_found_in_both_directions_and_change_no_order() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let [a, b] = working(&mut state, &mut chain, &mut out);
    let mut wrong = row(&state, a);
    wrong.filled = Size::ZERO;
    let mut stranger = row(&state, a);
    stranger.client_order_id = id_of("z");
    let rows = [
        ReportRow::Order(wrong),
        ReportRow::Order(stranger),
        ReportRow::Execution(execution("exec-1", a, 3)),
        ReportRow::Execution(execution("exec-9", a, 1)),
    ];
    assert_eq!(
        run(&mut state, "r-1", &rows, end(4), &mut out),
        ReportResult::Differs
    );
    assert_eq!(
        out.reasons(),
        [
            Reason::OrderContradiction,
            Reason::UnknownOrder,
            Reason::DuplicateConflict,
            Reason::OrderContradiction,
            // `b` is working here and not listed.
            Reason::OrderContradiction,
        ]
    );
    assert_eq!(out.holds, [(account(), Reason::OrderContradiction)]);
    assert_eq!(
        out.queries.last(),
        Some(&Query::Command {
            scope: account(),
            command_id: command_id("node-a-2"),
            client_order_id: b,
        })
    );
    assert_eq!(status(&state, a), Status::PartiallyFilled);
    assert_eq!(status(&state, b), Status::Working);
}

#[test]
fn an_incomplete_report_concludes_nothing_from_absence() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let [a, _] = working(&mut state, &mut chain, &mut out);
    let listed = [ReportRow::Order(row(&state, a))];
    let unasserted = ReportEnd {
        complete: false,
        ..end(1)
    };
    let twice = [listed[0].clone(), listed[0].clone()];
    let nine = std::array::from_fn::<_, 9, _>(|_| ReportRow::Execution(execution("exec-1", a, 4)));
    for (rows, marker) in [
        (&listed[..], unasserted),
        (&listed[..], end(2)),
        (&twice[..], end(2)),
        // One more than `report_rows`.
        (&nine[..], end(9)),
    ] {
        assert_eq!(
            run(&mut state, "r-1", rows, marker, &mut out),
            ReportResult::Incomplete
        );
        assert!(out.refusals.is_empty() && out.holds.is_empty());
    }
}

#[test]
fn a_report_asks_again_about_what_is_unknown_and_leaves_it_unknown() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = lost(&mut state, &mut chain, "a", &mut out);
    out.reasons();
    assert_eq!(
        run(&mut state, "r-1", &[], end(0), &mut out),
        ReportResult::Differs
    );
    assert_eq!(out.reasons(), [Reason::DeliveryUnknown]);
    assert_eq!(out.queries.len(), 3);
    assert_eq!(out.queries[2], out.queries[0]);
    assert_eq!(status(&state, id), Status::PendingNew);
    assert_eq!(place_send(&state, id), SendState::Unknown { since: ms(-1) });
}

#[test]
fn rows_and_ends_of_another_report_are_ignored_and_a_new_request_gives_up_the_old() {
    let (mut state, mut out) = (state(4), Seen::default());
    state
        .reconcile(command_id("r-1"), account(), ms(0), &mut out)
        .unwrap();
    state.report_row(command_id("r-0"), account(), None, NOW);
    state
        .report_end(command_id("r-0"), account(), end(0), &mut out)
        .unwrap();
    assert_eq!(state.report().unwrap().received, 0);
    assert!(out.reports.is_empty());
    state
        .reconcile(command_id("r-2"), account(), ms(0), &mut out)
        .unwrap();
    assert_eq!(out.reports, [(command_id("r-1"), ReportResult::Incomplete)]);
}

#[test]
fn a_staged_report_and_delivery_states_copy_and_restore() {
    let (mut source, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = lost(&mut source, &mut chain, "a", &mut out);
    source
        .reconcile(command_id("r-1"), account(), ms(0), &mut out)
        .unwrap();
    source.report_row(
        command_id("r-1"),
        account(),
        Some(ReportRow::Order(row(&source, id))),
        NOW,
    );
    let mut copy = state(4);
    copy.copy_from(&source);
    assert!(copy.orders().eq(source.orders()));
    assert_eq!(copy.report(), source.report());
    assert!(copy.report_orders().eq(source.report_orders()));

    let saved: Vec<SavedOrder> = source.orders().map(SavedOrder::from).collect();
    let rows: Vec<ReportOrder> = source.report_orders().copied().collect();
    let observed = source.ledger().observed_at();
    copy.restore(source.issued(), saved, observed, []).unwrap();
    assert_eq!(copy.report(), None);
    copy.restore_report(source.report(), rows.clone(), []).unwrap();
    assert_eq!(copy.report(), source.report());
    assert!(copy.report_orders().eq(source.report_orders()));
    assert!(copy.orders().eq(source.orders()));
    // Rows without a report, or more than fit.
    assert!(state(4).restore_report(None, rows.clone(), []).is_err());
    assert!(
        state(4)
            .restore_report(source.report(), vec![rows[0]; 9], [])
            .is_err()
    );
}

#[test]
fn recovery_allocates_nothing() {
    let mut small = settings(4, 8);
    small.capacity.report_step = 2;
    let (mut state, mut chain, mut out) = (
        ExecutionState::try_new(&small).unwrap(),
        Chain::new(),
        Seen::default(),
    );
    let mut copy = ExecutionState::try_new(&small).unwrap();
    let [a, _] = working(&mut state, &mut chain, &mut out);
    let c = placed(&mut state, &mut chain, "c", &mut out);
    let place = out.commands.last().unwrap().command_id();
    let rows = [
        ReportRow::Order(row(&state, a)),
        ReportRow::Execution(execution("exec-1", a, 4)),
    ];
    let request = command_id("r-1");

    let counted = allocation_counter::measure(|| {
        state
            .delivery(place, c, &CommandOutcome::Unknown, ms(-1), &mut out)
            .unwrap();
        state
            .not_found(account(), place, c, ms(0), ms(0), &mut out)
            .unwrap();
        state.reconcile(request, account(), ms(0), &mut out).unwrap();
        for row in rows {
            state.report_row(request, account(), Some(row), NOW);
        }
        state.report_end(request, account(), end(2), &mut out).unwrap();
        copy.copy_from(&state);
        while let Some((request, scope)) = out.pending.pop() {
            state.report_continue(request, scope, &mut out).unwrap();
        }
        state.copy_from(&copy);
        state.report_continue(request, account(), &mut out).unwrap();
        while let Some((request, scope)) = out.pending.pop() {
            state.report_continue(request, scope, &mut out).unwrap();
        }
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(out.reports.len(), 2);
}

#[test]
fn the_sizes_of_recovery_values_are_pinned() {
    assert_eq!(size_of::<Query>(), 144);
    assert!(size_of::<ReportRow>() <= 256, "{}", size_of::<ReportRow>());
    assert_eq!(size_of::<SendState>(), 16);
}

#[test]
fn a_replaced_cancel_still_correlates_and_an_unrelated_one_does_not() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let a = placed(&mut state, &mut chain, "a", &mut out);
    let b = placed(&mut state, &mut chain, "b", &mut out);
    // `node-a-3`, past its deadline and replaced by `node-a-4`.
    state.cancel(a, None, ms(1), &mut out).unwrap();
    state.cancel(a, None, ms(100), &mut out).unwrap();
    let old = command_id("node-a-3");
    state
        .delivery(old, b, &CommandOutcome::Unknown, ms(100), &mut out)
        .unwrap();
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    assert!(out.queries.is_empty());

    state
        .delivery(old, a, &CommandOutcome::Unknown, ms(100), &mut out)
        .unwrap();
    assert!(state.order(&a).unwrap().order().unresolved().eq([old]));
    assert_eq!(out.queries.len(), 1);
    // Unknown, so nothing replaces the current cancel until it is settled.
    state.cancel(a, None, ms(200), &mut out).unwrap();
    assert_eq!(out.commands.len(), 4);
    out.reasons();
    let retry = state.not_found(account(), old, a, ms(100), ms(200), &mut out);
    assert_eq!(retry.unwrap(), Retry::Expired);
}

#[test]
fn a_result_the_venues_refusal_of_a_cancel_overtook_changes_nothing() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    state.cancel(id, None, ms(1), &mut out).unwrap();
    let cancel = command_id("node-a-2");
    let refusal = OrderEvent::CommandRefused {
        command_id: cancel,
        code: RejectCode::InsufficientFunds,
    };
    state
        .venue_event(account(), id, &refusal, ms(1), &mut out)
        .unwrap();
    out.reasons();
    for outcome in [CommandOutcome::Unknown, rejected()] {
        state.delivery(cancel, id, &outcome, ms(2), &mut out).unwrap();
    }
    assert_eq!(out.reasons(), []);
    assert!(out.queries.is_empty() && out.holds.is_empty());
}

#[test]
fn a_late_local_refusal_does_not_forget_an_unknown_cancel() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    state.cancel(id, None, ms(1), &mut out).unwrap();
    let cancel = command_id("node-a-2");
    state
        .delivery(cancel, id, &CommandOutcome::Unknown, ms(1), &mut out)
        .unwrap();
    out.reasons();
    state.command_refused(cancel, ms(1), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    assert_eq!(state.order(&id).unwrap().cancel().unwrap().command_id, cancel);
    state.cancel(id, None, ms(100), &mut out).unwrap();
    assert_eq!(out.commands.len(), 2);
}

#[test]
fn a_report_observed_before_it_was_asked_for_is_incomplete() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let [a, b] = working(&mut state, &mut chain, &mut out);
    let rows = [ReportRow::Order(row(&state, a)), ReportRow::Order(row(&state, b))];
    let stale = ReportEnd {
        cutoff: ms(-1),
        ..end(2)
    };
    assert_eq!(
        run(&mut state, "r-1", &rows, stale, &mut out),
        ReportResult::Incomplete
    );
    assert!(out.refusals.is_empty() && out.holds.is_empty());
}

#[test]
fn a_comparison_goes_on_over_turns_and_survives_a_restore() {
    let mut small = settings(4, 8);
    small.capacity.report_step = 1;
    let mut state = ExecutionState::try_new(&small).unwrap();
    let (mut chain, mut out) = (Chain::new(), Seen::default());
    let [a, _] = working(&mut state, &mut chain, &mut out);
    let request = command_id("r-1");
    state.reconcile(request, account(), ms(0), &mut out).unwrap();
    let mut stranger = row(&state, a);
    stranger.client_order_id = id_of("z");
    state.report_row(request, account(), Some(ReportRow::Order(stranger)), NOW);
    state.report_end(request, account(), end(1), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::UnknownOrder]);
    assert!(out.reports.is_empty());
    // Rows and a second end marker are too late.
    state.report_row(request, account(), None, NOW);
    state.report_end(request, account(), end(1), &mut out).unwrap();
    assert_eq!(state.report().unwrap().received, 1);
    assert_eq!(out.pending.len(), 1);

    // An order placed meanwhile is no part of the comparison.
    placed(&mut state, &mut chain, "0", &mut out);
    placed(&mut state, &mut chain, "c", &mut out);

    let saved: Vec<SavedOrder> = state.orders().map(SavedOrder::from).collect();
    let rows: Vec<ReportOrder> = state.report_orders().copied().collect();
    let observed = state.ledger().observed_at();
    let held: Vec<_> = state.ledger().entries().cloned().collect();
    let mut restored = ExecutionState::try_new(&small).unwrap();
    restored.restore(state.issued(), saved, observed, held).unwrap();
    restored.restore_report(state.report(), rows, []).unwrap();

    let mut turns = 0;
    while let Some((request, scope)) = out.pending.pop() {
        let before = out.refusals.len();
        restored.report_continue(request, scope, &mut out).unwrap();
        assert!(out.refusals.len() <= before + 1);
        turns += 1;
    }
    assert_eq!(turns, 2);
    // `a` and `b` are working and unlisted.
    assert_eq!(
        out.reasons(),
        [Reason::OrderContradiction, Reason::OrderContradiction]
    );
    assert_eq!(out.holds, [(account(), Reason::UnknownOrder)]);
    assert_eq!(out.reports, [(request, ReportResult::Differs)]);
    assert_eq!(restored.report(), None);
}

#[test]
fn a_saved_result_for_an_order_that_was_never_sent_is_refused() {
    let (mut source, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut source, &mut chain, "a", &mut out);
    source
        .command_refused(command_id("node-a-1"), ms(1), &mut out)
        .unwrap();
    assert_eq!(status(&source, id), Status::NeverSent);
    let saved = SavedOrder::from(source.order(&id).unwrap());
    let observed = source.ledger().observed_at();
    assert!(state(4).restore(1, [saved], observed, []).is_ok());
    let mut waiting = saved;
    waiting.order.status = Status::WaitingForApproval;
    for never_sent in [saved, waiting] {
        for send in [SendState::Delivered, SendState::Unknown { since: ms(0) }] {
            let mut impossible = never_sent;
            impossible.place.as_mut().unwrap().send = send;
            assert!(state(4).restore(1, [impossible], observed, []).is_err());
        }
    }
}

#[test]
fn a_command_nothing_reports_is_unknown_and_a_repeat_changes_nothing() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    let command = command_id("node-a-1");
    state.undelivered(command, id, ms(-1), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::DeliveryUnknown]);
    assert_eq!(out.queries.len(), 1);
    let before = SavedOrder::from(state.order(&id).unwrap());
    assert!(matches!(before.place.unwrap().send, SendState::Unknown { .. }));
    state.undelivered(command, id, ms(0), &mut out).unwrap();
    assert_eq!(out.reasons(), []);
    assert_eq!(out.queries.len(), 1);
    assert_eq!(SavedOrder::from(state.order(&id).unwrap()), before);
}

#[test]
fn not_found_settles_a_command_only_where_absence_is_final() {
    use DuplicateSendSetting::Refused;
    for absence_is_final in [false, true] {
        let venues = vec![declared("V1", Refused, absence_is_final)];
        let (mut state, mut chain, mut out) = (declaring(venues), Chain::new(), Seen::default());
        let id = lost(&mut state, &mut chain, "a", &mut out);
        let command = command_id("node-a-1");
        // Seen before the outcome was recorded: the command may have arrived since.
        let early = ms(-1_000);
        state
            .absent(account(), command, id, early, ms(1), &mut out)
            .unwrap();
        assert_eq!(state.order(&id).unwrap().order().status(), Status::PendingNew);
        state
            .absent(account(), command, id, ms(-1), ms(1), &mut out)
            .unwrap();
        let order = state.order(&id).unwrap();
        let expected = if absence_is_final {
            Status::NeverSent
        } else {
            Status::PendingNew
        };
        assert_eq!(order.order().status(), expected);
    }
}

#[test]
fn not_found_where_absence_is_final_refuses_a_cancel_so_that_another_may_be_staged() {
    let venues = vec![declared("V1", DuplicateSendSetting::Refused, true)];
    let (mut state, mut chain, mut out) = (declaring(venues), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    state
        .venue_event(account(), id, &OrderEvent::Acknowledged, ms(1), &mut out)
        .unwrap();
    state.cancel(id, None, ms(0), &mut out).unwrap();
    let cancel = command_id("node-a-2");
    state.undelivered(cancel, id, ms(0), &mut out).unwrap();
    assert!(state.order(&id).unwrap().order().unresolved().eq([cancel]));
    state
        .absent(account(), cancel, id, ms(0), ms(1), &mut out)
        .unwrap();
    let order = state.order(&id).unwrap();
    assert_eq!(order.order().status(), Status::Working);
    assert_eq!(order.order().unresolved().next(), None);
    state.cancel(id, None, ms(1), &mut out).unwrap();
    assert_eq!(out.commands.len(), 3);
}
