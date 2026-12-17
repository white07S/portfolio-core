//! Fee and cash-movement inputs through whole node turns: waiting, the grace timer, atomic
//! application by the fill, refusals, rollback and recovery from a snapshot and the journal.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

#[path = "engines/books.rs"]
mod books;
mod engines;
#[path = "engines/wiring.rs"]
mod wiring;

use clock::Timestamp;
use contracts::ExecutionId;
use journal::{Disposition, RecordSeq, TurnId};
use market_data::SourceTag;
use money::Currency;
use node::{
    AccountingId, AccountingInput, AccountingRefusal, Code, Confirmation, Fact, FeeChange, Input,
    MovementChange, Node, Output, OutputData, Reason, ReceivedInput, Recorder, Refused, Restriction, Scope,
    Selection, accounting_code, decode_snapshot, decode_turn, received_input,
};
use node::{CashConversion, ConversionChange, ConversionLeg};
use portfolio::{Balance, CashMovement, ExecutionFee, FeeStatus, MovementKind};
use rust_decimal::Decimal;

use books::*;

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn other() -> orders::Scope {
    orders::Scope::new("XNAS", "ACC-0002").unwrap()
}

fn usd(amount: i64) -> Balance {
    Balance::new(Decimal::from(amount), Currency::new("USD", 2).unwrap())
}

fn fee_of(scope: orders::Scope, id: &str, execution: &str, amount: i64) -> ExecutionFee {
    ExecutionFee::new(
        scope,
        ids::FeeId::new(id).unwrap(),
        ExecutionId::new(execution).unwrap(),
        usd(amount),
        at(1),
        ids::EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap()
}

fn fee(id: &str, amount: i64) -> AccountingInput {
    AccountingInput::Fee(fee_of(account(), id, "exec-1", amount))
}

fn movement(id: &str, kind: MovementKind, amount: i64) -> AccountingInput {
    AccountingInput::Movement(
        CashMovement::new(
            account(),
            ids::MovementId::new(id).unwrap(),
            kind,
            usd(amount),
            at(1),
            ids::EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap(),
    )
}

fn euro(amount: i64) -> Balance {
    Balance::new(Decimal::from(amount), Currency::new("EUR", 2).unwrap())
}

fn conversion(id: &str, sold: i64, bought: Balance) -> AccountingInput {
    AccountingInput::Conversion(
        CashConversion::new(
            account(),
            ids::MovementId::new(id).unwrap(),
            usd(sold),
            bought,
            at(1),
            ids::EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap(),
    )
}

fn arrived(input: AccountingInput, now: i64) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: at(now),
        // The test books take confirmations from their own source.
        source: SourceTag::new(match input {
            AccountingInput::Confirmation(_) => 2,
            AccountingInput::Fee(_)
            | AccountingInput::Movement(_)
            | AccountingInput::Conversion(_)
            | AccountingInput::Classification(_)
            | AccountingInput::Adoption(_) => 1,
        }),
        source_key: None,
        input: Input::Accounting(input),
    }
}

fn fill_at(now: i64) -> ReceivedInput {
    ReceivedInput {
        now: at(now),
        ..filled(&execution("exec-1", "ACME", 1, 10))
    }
}

/// What one turn published about accounting.
#[derive(Debug, Default, PartialEq)]
struct Seen {
    fees: Vec<FeeChange>,
    movements: Vec<MovementChange>,
    conversions: Vec<ConversionChange>,
    refused: Vec<Refused>,
    /// The scope and code of each account halt asked for.
    halts: Vec<(Scope, Code)>,
    timers_armed: Vec<Timestamp>,
    timers_cancelled: usize,
}

fn run(node: &mut Node<Test>, input: &ReceivedInput) -> (Disposition, Seen) {
    let candidate = node.step(input, &mut Booker::default());
    let disposition = candidate.disposition();
    let mut seen = Seen::default();
    for envelope in candidate.outputs() {
        match envelope.output() {
            Output::Fact(Fact::Fee(change)) => seen.fees.push(*change),
            Output::Fact(Fact::Movement(change)) => seen.movements.push(*change),
            Output::Fact(Fact::Conversion(change)) => seen.conversions.push(*change),
            Output::Fact(Fact::AccountingRefused(refused)) => seen.refused.push(*refused),
            Output::Fact(Fact::TimerScheduled(timer)) => seen.timers_armed.push(timer.scheduled_at),
            Output::Fact(Fact::TimerCancelled(_)) => seen.timers_cancelled += 1,
            Output::HoldRequest(request) if disposition == Disposition::Applied => {
                assert_eq!(request.restriction, Restriction::Halt);
                let Reason::Fault(code) = request.reason else {
                    unreachable!("{request:?}")
                };
                seen.halts.push((request.scope, code));
            }
            Output::Fact(_)
            | Output::Command(())
            | Output::Notice(_)
            | Output::StrategyRecord(_)
            | Output::HoldRequest(_) => {}
        }
    }
    candidate.commit();
    (disposition, seen)
}

/// The turn of the timer that is due at `now`, if one is.
fn due(node: &Node<Test>, now: i64) -> Option<ReceivedInput> {
    match node.select(at(now), false) {
        Selection::Timer(fired) => Some(ReceivedInput {
            input: Input::Timer(fired),
            ..arrived(fee("unused", 0), now)
        }),
        Selection::External | Selection::Idle => None,
    }
}

/// Run the turn of the timer due at `now`.
fn expire(node: &mut Node<Test>, now: i64) -> (Disposition, Seen) {
    let input = due(node, now).unwrap();
    run(node, &input)
}

/// Cash, applied fees, waiting fees and revision of the book of `scope`.
fn book(node: &Node<Test>, scope: orders::Scope) -> (Decimal, Decimal, Decimal, u64) {
    node.read(|state| {
        let views = state.get().views();
        let books = views.portfolio.get();
        let book = books.book(&scope).unwrap();
        let usd = Currency::new("USD", 2).unwrap();
        (
            book.cash().iter().map(|cash| cash.amount()).sum(),
            book.applied_fees().iter().map(|fees| fees.amount()).sum(),
            book.waiting_amount(usd).unwrap().amount(),
            books.revision(&scope).unwrap(),
        )
    })
}

/// The fault hold controls has placed.
fn fault_hold(node: &Node<books::Test>) -> Option<Code> {
    node.read(|state| state.get().views().controls.get().1)
}

fn dec(value: i64) -> Decimal {
    Decimal::from(value)
}

#[test]
fn a_fee_before_its_fill_waits_and_is_applied_with_it_in_fee_id_order() {
    let mut node = node(1, 16);
    let (_, seen) = run(&mut node, &arrived(fee("fee-2", 3), 2));
    let [waiting] = seen.fees[..] else {
        unreachable!("{seen:?}")
    };
    assert_eq!(waiting.status, FeeStatus::Waiting);
    assert_eq!(waiting.deadline, Some(at(102)));
    assert_eq!(
        (
            waiting.cash_delta,
            waiting.cash,
            waiting.waiting,
            waiting.revision
        ),
        (dec(0), dec(1000), dec(3), 1)
    );
    assert_eq!(seen.timers_armed, [at(102)]);
    assert!(seen.halts.is_empty());

    // A later fee for the same execution leaves the earlier deadline armed.
    let (_, seen) = run(&mut node, &arrived(fee("fee-1", 2), 5));
    assert!(seen.timers_armed.is_empty());
    assert_eq!(book(&node, account()), (dec(1000), dec(0), dec(5), 2));

    let (_, seen) = run(&mut node, &fill_at(6));
    let applied: Vec<_> = seen
        .fees
        .iter()
        .map(|fee| {
            (
                fee.id.to_string(),
                fee.status,
                fee.cash_delta,
                fee.cash,
                fee.waiting,
            )
        })
        .collect();
    assert_eq!(
        applied,
        [
            ("fee-1".to_owned(), FeeStatus::Applied, dec(-2), dec(985), dec(0)),
            ("fee-2".to_owned(), FeeStatus::Applied, dec(-3), dec(985), dec(0)),
        ]
    );
    assert_eq!(seen.fees[0].applied_fees, dec(5));
    assert_eq!(seen.fees[0].net_income, dec(-5));
    assert_eq!(seen.timers_cancelled, 1);
    assert_eq!(book(&node, account()), (dec(985), dec(5), dec(0), 3));
    assert_eq!(due(&node, 1_000), None);
}

#[test]
fn a_fee_after_its_fill_is_applied_at_once() {
    let mut node = node(1, 16);
    run(&mut node, &fill_at(2));
    let (_, seen) = run(&mut node, &arrived(fee("fee-1", 5), 3));
    let [applied] = seen.fees[..] else {
        unreachable!("{seen:?}")
    };
    assert_eq!(
        (applied.status, applied.deadline, applied.cash_delta, applied.cash),
        (FeeStatus::Applied, None, dec(-5), dec(985))
    );
    assert!(seen.timers_armed.is_empty());
    assert_eq!(book(&node, account()), (dec(985), dec(5), dec(0), 2));
}

#[test]
fn the_grace_ends_at_the_deadline_once_and_a_late_fill_still_applies_the_fee() {
    let mut node = node(1, 16);
    run(&mut node, &arrived(fee("fee-1", 3), 2));
    let second = AccountingInput::Fee(fee_of(account(), "fee-2", "exec-2", 4));
    run(&mut node, &arrived(second, 50));
    assert_eq!(due(&node, 101), None);
    let (_, seen) = expire(&mut node, 102);
    let [overdue] = seen.fees[..] else {
        unreachable!("{seen:?}")
    };
    assert_eq!(
        (
            overdue.status,
            overdue.cash_delta,
            overdue.waiting,
            overdue.revision
        ),
        (FeeStatus::Overdue, dec(0), dec(7), 3)
    );
    assert_eq!(
        seen.halts,
        [(Scope::Account(account()), Code::FeeExecutionOverdue)]
    );
    assert_eq!(seen.timers_armed, [at(150)]);

    // A redelivery restarts nothing.
    let (_, seen) = run(&mut node, &arrived(fee("fee-1", 3), 120));
    assert_eq!(seen.refused[0].reason, AccountingRefusal::Duplicate);
    assert!(seen.timers_armed.is_empty() && seen.halts.is_empty());

    let (_, seen) = expire(&mut node, 150);
    assert_eq!(seen.fees.len(), 1);
    assert_eq!(due(&node, 10_000), None);

    // The late fill applies its fee and asks for no release: the hold stays.
    let (_, seen) = run(&mut node, &fill_at(200));
    assert_eq!(seen.fees[0].status, FeeStatus::Applied);
    assert!(seen.halts.is_empty());
    assert_eq!(fault_hold(&node), Some(Code::FeeExecutionOverdue));
    assert_eq!(book(&node, account()), (dec(987), dec(3), dec(4), 5));
}

#[test]
fn a_fill_at_the_deadline_resolves_the_fee_after_the_timer_found_it_overdue() {
    let mut node = node(1, 16);
    run(&mut node, &arrived(fee("fee-1", 3), 2));
    // The node selects the due timer before a queued input.
    assert!(matches!(node.select(at(102), true), Selection::Timer(_)));
    let (_, seen) = expire(&mut node, 102);
    assert_eq!(seen.halts.len(), 1);
    let (_, seen) = run(&mut node, &fill_at(102));
    assert_eq!(seen.fees[0].status, FeeStatus::Applied);
    assert_eq!(book(&node, account()).2, dec(0));
}

#[test]
fn a_reused_id_with_other_contents_halts_its_account_in_every_state() {
    let mut node = node(1, 16);
    let check = |node: &mut Node<Test>, now| {
        let before = book(node, account());
        let (_, seen) = run(node, &arrived(fee("fee-1", 9), now));
        assert_eq!(seen.refused[0].reason, AccountingRefusal::Conflict);
        assert_eq!(
            seen.refused[0].id,
            AccountingId::Fee(ids::FeeId::new("fee-1").unwrap())
        );
        assert_eq!(
            seen.halts,
            [(Scope::Account(account()), Code::AccountingConflict)]
        );
        assert!(seen.fees.is_empty() && seen.timers_armed.is_empty());
        let (_, seen) = run(node, &arrived(fee("fee-1", 3), now));
        assert_eq!(seen.refused[0].reason, AccountingRefusal::Duplicate);
        assert!(seen.halts.is_empty());
        assert_eq!(book(node, account()), before);
    };
    run(&mut node, &arrived(fee("fee-1", 3), 2));
    check(&mut node, 3);
    expire(&mut node, 102);
    check(&mut node, 103);
    run(&mut node, &fill_at(104));
    check(&mut node, 105);

    // A movement cannot change its kind under one id.
    run(
        &mut node,
        &arrived(movement("move-1", MovementKind::Interest, 5), 106),
    );
    let (_, seen) = run(
        &mut node,
        &arrived(movement("move-1", MovementKind::Deposit, 5), 107),
    );
    assert_eq!(seen.refused[0].reason, AccountingRefusal::Conflict);
}

#[test]
fn every_kind_of_movement_changes_cash_and_its_total() {
    let mut node = node(1, 16);
    let kinds = [
        (MovementKind::Deposit, 100),
        (MovementKind::Withdrawal, -2_000),
        (MovementKind::Interest, -3),
        (MovementKind::Dividend, 7),
        (MovementKind::Charge, -1),
    ];
    let mut last = None;
    for (index, (kind, amount)) in kinds.into_iter().enumerate() {
        // Four identities per book: use a fresh node for the fifth.
        if index == 4 {
            break;
        }
        let (_, seen) = run(
            &mut node,
            &arrived(movement(&format!("move-{index}"), kind, amount), 2),
        );
        let [change] = seen.movements[..] else {
            unreachable!("{seen:?}")
        };
        assert_eq!((change.kind, change.amount), (kind, usd(amount)));
        last = Some(change);
    }
    let last = last.unwrap();
    // Cash may go negative; capital flows are not income.
    assert_eq!(
        (last.cash, last.net_income, last.revision),
        (dec(-896), dec(4), 4)
    );
    assert_eq!(
        (
            last.totals.deposits(),
            last.totals.withdrawals(),
            last.totals.interest(),
            last.totals.dividends()
        ),
        (dec(100), dec(2_000), dec(-3), dec(7))
    );
    let mut charged = books::node(1, 16);
    let (_, seen) = run(
        &mut charged,
        &arrived(movement("move-4", MovementKind::Charge, -1), 2),
    );
    assert_eq!(seen.movements[0].totals.charges(), dec(1));
}

#[test]
fn a_conversion_is_one_fact_of_both_legs_and_a_conflict_halts_its_account() {
    let mut node = node(1, 16);
    let (disposition, seen) = run(&mut node, &arrived(conversion("fx-1", -110, euro(100)), 2));
    assert_eq!(disposition, Disposition::Applied);
    assert_eq!(
        seen.conversions,
        [ConversionChange {
            scope: account(),
            id: ids::MovementId::new("fx-1").unwrap(),
            evidence: ids::EvidenceId::new("statement-1").unwrap(),
            sold: ConversionLeg {
                amount: usd(-110),
                cash: dec(890),
                converted: dec(-110),
            },
            bought: ConversionLeg {
                amount: euro(100),
                cash: dec(100),
                converted: dec(100),
            },
            revision: 1,
        }]
    );
    assert!(seen.movements.is_empty() && seen.halts.is_empty());
    // [`book`] adds the two currencies' cash.
    assert_eq!(book(&node, account()), (dec(990), dec(0), dec(0), 1));

    let (_, seen) = run(&mut node, &arrived(conversion("fx-1", -110, euro(100)), 3));
    assert_eq!(seen.refused[0].reason, AccountingRefusal::Duplicate);
    assert!(seen.halts.is_empty());

    for other in [
        conversion("fx-1", -110, euro(101)),
        movement("fx-1", MovementKind::Withdrawal, -110),
    ] {
        let (_, seen) = run(&mut node, &arrived(other, 4));
        assert_eq!(seen.refused[0].reason, AccountingRefusal::Conflict);
        assert_eq!(
            seen.halts,
            [(Scope::Account(account()), Code::AccountingConflict)]
        );
        assert!(seen.conversions.is_empty() && seen.movements.is_empty());
        assert_eq!(book(&node, account()), (dec(990), dec(0), dec(0), 1));
    }
    assert_eq!(fault_hold(&node), Some(Code::AccountingConflict));
}

#[test]
fn a_conversion_into_a_currency_the_book_does_not_hold_is_refused() {
    let mut node = node(1, 16);
    let pounds = Balance::new(dec(80), Currency::new("GBP", 2).unwrap());
    let (disposition, seen) = run(&mut node, &arrived(conversion("fx-1", -100, pounds), 2));
    assert_eq!(disposition, Disposition::Applied);
    let [refused] = seen.refused[..] else {
        unreachable!("{seen:?}")
    };
    assert_eq!(refused.reason, AccountingRefusal::CurrencyNotHeld);
    assert_eq!(accounting_code(refused.reason), Code::InvalidInput);
    let written = serde_json::to_string(&OutputData::<()>::Fact(Fact::AccountingRefused(refused))).unwrap();
    assert!(written.contains(r#""currency_not_held""#), "{written}");
    assert!(seen.conversions.is_empty() && seen.halts.is_empty());
    assert_eq!(book(&node, account()), (dec(1000), dec(0), dec(0), 0));
}

#[test]
fn accounts_are_separate() {
    let mut node = node(1, 16);
    let input = AccountingInput::Fee(fee_of(other(), "fee-1", "exec-1", 3));
    run(&mut node, &arrived(input, 2));
    assert_eq!(book(&node, account()), (dec(1000), dec(0), dec(0), 0));
    // The fill of the same execution id in another account does not apply it.
    let (_, seen) = run(&mut node, &fill_at(3));
    assert!(seen.fees.is_empty());
    assert_eq!(book(&node, other()), (dec(1000), dec(0), dec(3), 1));
    let (_, seen) = expire(&mut node, 102);
    assert_eq!(seen.halts, [(Scope::Account(other()), Code::FeeExecutionOverdue)]);
}

#[test]
fn unbound_unknown_and_future_inputs_are_refused() {
    let mut node = node(1, 16);
    let unknown = orders::Scope::new("XNAS", "ACC-0009").unwrap();
    // ACC-0002 takes fees only.
    let deposit = CashMovement::new(
        other(),
        ids::MovementId::new("move-1").unwrap(),
        MovementKind::Deposit,
        usd(1),
        at(1),
        ids::EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap();
    let unbound_source = ReceivedInput {
        source: SourceTag::new(2),
        ..arrived(fee("fee-1", 3), 2)
    };
    for (input, reason) in [
        (unbound_source, AccountingRefusal::EvidenceMissing),
        (
            arrived(AccountingInput::Movement(deposit), 2),
            AccountingRefusal::EvidenceMissing,
        ),
        (
            arrived(AccountingInput::Fee(fee_of(unknown, "fee-1", "exec-1", 3)), 2),
            AccountingRefusal::UnknownBook,
        ),
        (arrived(fee("fee-1", 3), 0), AccountingRefusal::NotEffective),
    ] {
        let (disposition, seen) = run(&mut node, &input);
        assert_eq!(disposition, Disposition::Applied);
        assert_eq!(seen.refused[0].reason, reason);
        assert!(seen.fees.is_empty() && seen.halts.is_empty());
    }
    assert_eq!(book(&node, account()).3 + book(&node, other()).3, 0);
}

#[test]
fn a_full_table_or_a_failed_fill_rolls_the_whole_turn_back() {
    let mut node = node(1, 16);
    run(&mut node, &arrived(fee("fee-1", 1), 2));
    run(&mut node, &arrived(fee("fee-2", 1), 2));
    let before = book(&node, account());
    let (disposition, seen) = run(&mut node, &arrived(fee("fee-3", 1), 3));
    assert_eq!(disposition, Disposition::NotApplied);
    assert!(seen.fees.is_empty());
    assert_eq!(book(&node, account()), before);

    // A failure after the booking leaves the fees waiting.
    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    node.step(&fill_at(4), &mut failing).commit();
    assert_eq!(book(&node, account()), before);

    // With no room for the fee facts, the fill is not booked either.
    let mut small = books::node(1, 3);
    run(&mut small, &arrived(fee("fee-1", 1), 2));
    run(&mut small, &arrived(fee("fee-2", 1), 2));
    assert_eq!(run(&mut small, &fill_at(3)).0, Disposition::NotApplied);
    assert_eq!(book(&small, account()), (dec(1000), dec(0), dec(2), 2));
}

fn confirmation(scope: orders::Scope, execution: &str) -> AccountingInput {
    AccountingInput::Confirmation(Confirmation {
        scope,
        execution: ExecutionId::new(execution).unwrap(),
        order: ids::ClientOrderId::new("order-1").unwrap(),
        evidence: ids::EvidenceId::new("record-1").unwrap(),
    })
}

/// The execution was booked earlier and the ledger no longer holds it, so its fees wait until
/// retained evidence confirms the booking.
#[test]
fn a_confirmation_applies_the_waiting_fees_without_booking_a_fill() {
    let mut node = node(1, 16);
    run(&mut node, &arrived(fee("fee-2", 3), 2));
    run(&mut node, &arrived(fee("fee-1", 2), 3));
    expire(&mut node, 102);
    expire(&mut node, 103);

    let (disposition, seen) = run(&mut node, &arrived(confirmation(account(), "exec-1"), 200));
    assert_eq!(disposition, Disposition::Applied);
    let applied: Vec<_> = seen
        .fees
        .iter()
        .map(|fee| (fee.id.to_string(), fee.status, fee.cash_delta, fee.cash))
        .collect();
    assert_eq!(
        applied,
        [
            ("fee-1".to_owned(), FeeStatus::Applied, dec(-2), dec(995)),
            ("fee-2".to_owned(), FeeStatus::Applied, dec(-3), dec(995)),
        ]
    );
    // It releases nothing: no request leaves this turn, and the hold stays.
    assert!(seen.halts.is_empty() && seen.refused.is_empty());
    assert_eq!(fault_hold(&node), Some(Code::FeeExecutionOverdue));
    assert_eq!(book(&node, account()), (dec(995), dec(5), dec(0), 5));

    let (_, seen) = run(&mut node, &arrived(confirmation(account(), "exec-1"), 201));
    assert_eq!(seen.refused[0].reason, AccountingRefusal::NothingWaiting);
    assert_eq!(
        seen.refused[0].id,
        AccountingId::Confirmation(ExecutionId::new("exec-1").unwrap())
    );
    assert!(seen.fees.is_empty());
    assert_eq!(book(&node, account()), (dec(995), dec(5), dec(0), 5));
}

#[test]
fn a_confirmation_cancels_the_grace_timer_and_needs_a_bound_source() {
    let mut node = node(1, 16);
    run(&mut node, &arrived(fee("fee-1", 3), 2));
    let unbound = ReceivedInput {
        source: SourceTag::new(3),
        ..arrived(confirmation(account(), "exec-1"), 3)
    };
    // The source of the fees may not confirm them.
    let fee_source = ReceivedInput {
        source: SourceTag::new(1),
        ..arrived(confirmation(account(), "exec-1"), 3)
    };
    // ACC-0002 takes fees only.
    for input in [unbound, fee_source, arrived(confirmation(other(), "exec-1"), 3)] {
        let (_, seen) = run(&mut node, &input);
        assert_eq!(seen.refused[0].reason, AccountingRefusal::EvidenceMissing);
        assert!(seen.fees.is_empty());
    }
    assert_eq!(book(&node, account()).2, dec(3));

    let (_, seen) = run(&mut node, &arrived(confirmation(account(), "exec-1"), 4));
    assert_eq!(seen.fees[0].status, FeeStatus::Applied);
    assert_eq!(seen.timers_cancelled, 1);
    assert_eq!(due(&node, 1_000), None);
}

/// A waiting fee, an overdue one, an applied one and a movement.
fn history() -> Vec<ReceivedInput> {
    let later = AccountingInput::Fee(fee_of(account(), "fee-2", "exec-2", 4));
    let overdue = AccountingInput::Fee(fee_of(account(), "fee-3", "exec-3", 2));
    vec![
        arrived(overdue, 2),
        fill_at(40),
        arrived(fee("fee-1", 3), 45),
        arrived(later, 50),
        arrived(movement("move-1", MovementKind::Dividend, 8), 62),
    ]
}

fn restored_from(source: &Node<Test>) -> Node<Test> {
    let (mut data, mut bytes) = (source.empty_data(), vec![0; 65_536]);
    let len = encoded(source, &mut data, &mut bytes);
    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot(codec(), bytes.get(..len).unwrap(), &mut scratch).unwrap();
    let mut restored = books::node(1, 16);
    let counted = allocation_counter::measure(|| {
        restored.restore(STREAM, MANIFEST, &snapshot).unwrap();
    });
    assert_eq!(counted.count_total, 0);
    restored
}

#[test]
fn a_restored_book_keeps_fees_movements_and_original_deadlines() {
    let mut source = node(1, 16);
    for input in history() {
        assert_eq!(run(&mut source, &input).0, Disposition::Applied);
    }
    expire(&mut source, 102);
    let mut restored = restored_from(&source);
    assert!(books_equal(&source, &restored));
    assert_eq!(due(&restored, 149), None);
    let expected = expire(&mut source, 150);
    let actual = expire(&mut restored, 150);
    assert_eq!(actual, expected);
    assert!(books_equal(&source, &restored));
}

#[test]
fn replaying_the_journal_gives_the_same_records_and_books() {
    let (mut live, mut replayed) = (node(1, 16), node(1, 16));
    let mut recorder = Recorder::try_new(&live, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    let mut again = Recorder::try_new(&replayed, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    let (mut bytes, mut scratch) = (vec![0; 65_536], vec![0; 65_536]);
    let mut inputs = history();
    // A redelivery after a reconnect, a conflict and the expiry.
    inputs.push(arrived(fee("fee-1", 3), 70));
    inputs.push(arrived(fee("fee-1", 9), 71));
    inputs.push(arrived(confirmation(account(), "exec-2"), 72));
    let mut position = RecordSeq::BEFORE_FIRST;
    for index in 0..=inputs.len() {
        let mut input = match inputs.get(index) {
            Some(input) => input.clone(),
            None => due(&live, 102).unwrap(),
        };
        input.turn = TurnId::new(position.next().unwrap()).unwrap();
        let candidate = live.step(&input, &mut Booker::default());
        let turn = recorder.record(&candidate).unwrap();
        candidate.commit();
        position = turn.footer().end;
        let len = codec().encode_turn(&turn, &mut bytes).unwrap();
        let stored = decode_turn::<()>(codec(), bytes.get(..len).unwrap(), &mut scratch).unwrap();

        let recorded = received_input(stored.input()).unwrap();
        let candidate = replayed.step(&recorded, &mut Booker::default());
        let repeated = again.record(&candidate).unwrap();
        candidate.commit();
        assert_eq!(repeated, stored, "turn {index}");
        recorder.recycle(turn);
        again.recycle(repeated);
    }
    assert!(books_equal(&live, &replayed));
}

#[test]
fn a_saved_book_in_an_earlier_form_or_with_broken_accounting_is_refused() {
    let mut source = node(1, 16);
    for input in history() {
        run(&mut source, &input);
    }
    let mut data = source.empty_data();
    let snapshot = source.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let good = serde_json::to_value(snapshot).unwrap();
    let refused = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut bad = good.clone();
        edit(&mut bad["state"]["portfolio"]["books"][0]["contents"]);
        assert_ne!(bad, good);
        match serde_json::from_str(&bad.to_string()) {
            // The form itself refuses it.
            Err(_) => {}
            Ok(snapshot) => assert!(node(1, 16).restore(STREAM, MANIFEST, &snapshot).is_err()),
        }
    };
    for field in [
        "fees",
        "movements",
        "conversions",
        "fee_totals",
        "movement_totals",
        "adoptions",
    ] {
        refused(&|book| {
            book.as_object_mut().unwrap().remove(field);
        });
    }
    refused(&|book| {
        book["movement_totals"][0]
            .as_object_mut()
            .unwrap()
            .remove("conversions");
    });
    refused(&|book| {
        book["fees"][0].as_object_mut().unwrap().remove("waiting");
    });
    refused(&|book| book["fees"].as_array_mut().unwrap().reverse());
    refused(&|book| book["fee_totals"][0]["amount"] = serde_json::json!("0"));
    refused(&|book| book["movement_totals"][0]["dividends"] = serde_json::json!("0"));
    refused(&|book| book["fee_totals"] = serde_json::json!([]));
    refused(&|book| book["movement_totals"] = serde_json::json!([]));
    refused(&|book| book["fees"][1]["waiting"]["deadline"] = serde_json::json!(0));
    refused(&|book| book["revision"] = serde_json::json!(1));
    // A wrong sign does not decode.
    refused(&|book| book["movements"][0]["amount"]["amount"] = serde_json::json!("-8"));
}

#[test]
fn an_adoptions_journal_form_refuses_what_it_cannot_take() {
    let lot = |quantity: i64| portfolio::AdoptedLot {
        quantity: Decimal::from(quantity),
        cost: money::Price::from_decimal(Decimal::TEN).unwrap(),
        opened_at: None,
    };
    let adoption = |lots: &[portfolio::AdoptedLot]| {
        portfolio::Adoption::new(
            account(),
            ids::InstrumentId::new("ACME").unwrap(),
            ids::EvidenceId::new("holding-1").unwrap(),
            None,
            lots,
        )
        .unwrap()
    };
    let written = serde_json::to_value(node::InputData(Input::Accounting(AccountingInput::Adoption(
        adoption(&[lot(2), lot(3)]),
    ))))
    .unwrap();
    let read = |value: &serde_json::Value| serde_json::from_value::<node::InputData>(value.clone());
    assert!(read(&written).is_ok(), "{written}");
    let edited = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut value = written.clone();
        edit(&mut value);
        assert_ne!(value, written);
        value
    };
    let missing = edited(&|value| {
        let lot = &mut value["accounting"]["adoption"]["lots"][1];
        assert_eq!(
            lot.as_object_mut().unwrap().remove("opened_at"),
            Some(serde_json::Value::Null)
        );
    });
    assert!(
        read(&missing)
            .unwrap_err()
            .to_string()
            .contains("missing field `opened_at`")
    );
    let unknown = edited(&|value| value["accounting"]["adoption"]["extra"] = serde_json::json!(1));
    assert!(read(&unknown).is_err());
    let none = edited(&|value| value["accounting"]["adoption"]["lots"] = serde_json::json!([]));
    assert!(read(&none).is_err());
    let eight = edited(&|value| {
        let one = value["accounting"]["adoption"]["lots"][0].clone();
        value["accounting"]["adoption"]["lots"] = serde_json::Value::Array(vec![one; 8]);
    });
    assert!(read(&eight).is_err());
}

#[test]
fn accounting_turns_do_not_allocate() {
    let mut node = node(1, 16);
    let inputs = history();
    // Applies an overdue fee, then one whose timer it cancels, then finds nothing waiting.
    let confirmations =
        ["exec-3", "exec-2", "exec-2"].map(|execution| arrived(confirmation(account(), execution), 200));
    let counted = allocation_counter::measure(|| {
        for input in &inputs {
            node.step(input, &mut Booker::default()).commit();
        }
        let timer = due(&node, 102).unwrap();
        node.step(&timer, &mut Booker::default()).commit();
        for input in &confirmations {
            node.step(input, &mut Booker::default()).commit();
        }
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(book(&node, account()).2, dec(0));
    assert_eq!(due(&node, 1_000), None);
}

#[test]
fn the_facts_have_fixed_sizes() {
    const fn copy<T: Copy>() {}
    copy::<AccountingInput>();
    copy::<node::AdoptionChange>();
    copy::<FeeChange>();
    copy::<MovementChange>();
    copy::<Refused>();
    assert!(size_of::<Fact>() <= node::MAX_ENVELOPE_BYTES);
}
