#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests assert failures and use bounded integer reference arithmetic"
)]

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{EvidenceId, ExecutionPhase, FeeId, InstrumentId, MovementId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, MoneyError};
use orders::{
    Admission, Execution, ExecutionLedger, Fill, FillRefused, InvalidReason, LedgerError, Order, OrderEvent,
    PlaceOrder, Scope, Status,
};
use portfolio::{
    AdoptionRecord, ApplyError, Balance, Book, Capacity, CashConversion, CashMovement, Difference,
    ExecutionConfirmation, ExecutionFee, ForeignPolicy, Limits, MovementKind, MovementTotals, Reconciliation,
    Report, ReportedPosition, RestoredAccounting, RestoredFee, RestoredPosition, Snapshot, SnapshotError,
    Unattributed,
};
use proptest::prelude::*;
use rust_decimal::Decimal;

fn dec(value: &str) -> Decimal {
    Decimal::from_str_exact(value).unwrap()
}
fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}
fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}
fn instrument() -> InstrumentId {
    InstrumentId::new("EXAMPLE").unwrap()
}
#[derive(Debug, PartialEq)]
enum Outcome {
    Applied,
    Duplicate,
}

/// An order that accepts this execution, whatever else is true of it.
fn order_for(execution: &Execution) -> Order {
    Order::new(&PlaceOrder::new(
        CommandId::new("place-1").unwrap(),
        execution.client_order_id,
        execution.scope,
        execution.instrument,
        execution.side,
        execution.fill.quantity,
        None,
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        1000,
    ))
}

const LIMITS: Limits = Limits {
    positions: 8,
    lots_per_position: 128,
    currencies: 4,
    accounting_identities: 16,
    waiting_fees: 8,
};

/// A book with the ledger its fills pass through.
#[derive(Debug, Clone, PartialEq)]
struct Tracked {
    book: Book,
    ledger: ExecutionLedger,
}

impl std::ops::Deref for Tracked {
    type Target = Book;
    fn deref(&self) -> &Book {
        &self.book
    }
}

fn tracked(scope: Scope, opening: Vec<Balance>) -> Tracked {
    let mut ledger = ExecutionLedger::new(1_000, Duration::from_secs(60)).unwrap();
    // Already at the one time these tests use, so that equality ignores it.
    ledger.restore(Timestamp::from_unix_nanos(0), []).unwrap();
    Tracked {
        book: Book::new(scope, LIMITS, opening).unwrap(),
        ledger,
    }
}

impl Tracked {
    fn apply(&mut self, execution: &Execution) -> Result<Outcome, ApplyError> {
        let now = Timestamp::from_unix_nanos(0);
        match self.ledger.admit(execution.clone(), now).unwrap() {
            Admission::Duplicate => Ok(Outcome::Duplicate),
            Admission::New(new) => match new.apply(&mut order_for(execution), &mut self.book) {
                Ok(_) => Ok(Outcome::Applied),
                Err(FillRefused::Book(error)) => Err(error),
                Err(FillRefused::Order(reason)) => panic!("the order refused: {reason}"),
            },
        }
    }

    fn reconcile(&self, report: Report<'_>) -> Result<Reconciliation, SnapshotError> {
        self.book.reconcile(&self.ledger, report)
    }

    fn reconcile_with(
        &self,
        report: Report<'_>,
        policy: impl Fn(&ExecutionId) -> ForeignPolicy,
    ) -> Result<Reconciliation, SnapshotError> {
        self.book.reconcile_with(&self.ledger, report, policy)
    }

    fn execution(&self, id: &ExecutionId) -> Option<&Execution> {
        self.ledger.get(self.book.scope(), id)
    }
}

fn book() -> Tracked {
    tracked(scope(), vec![])
}
fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        dec("0.000000001"),
        dec("0.000000001"),
        Decimal::ZERO,
        usd(),
        PriceSign::Any,
    )
    .unwrap()
}
fn execution(id: &str, side: OrderSide, quantity: &str, price: &str) -> Execution {
    Execution {
        scope: scope(),
        instrument: instrument(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: spec().quantity(dec(quantity)).unwrap(),
            price: spec().price(dec(price)).unwrap(),
            executed_at: Timestamp::from_unix_nanos(0),
        },
        currency: usd(),
    }
}
fn row(quantity: &str) -> ReportedPosition {
    ReportedPosition {
        instrument: instrument(),
        quantity: dec(quantity),
        currency: usd(),
    }
}
fn cash(amount: &str) -> Balance {
    Balance::new(dec(amount), usd())
}
fn snapshot(positions: Vec<ReportedPosition>, cash: Vec<Balance>, executions: Vec<Execution>) -> Snapshot {
    Snapshot::new(scope(), positions, cash, executions).unwrap()
}
fn assert_state(book: &Tracked, quantity: &str, basis: &str, realized: &str, balance: &str) {
    let position = book.position(&instrument()).unwrap();
    assert_eq!(position.quantity(), dec(quantity));
    assert_eq!(position.cost_basis().amount(), dec(basis));
    assert_eq!(position.realized_profit().amount(), dec(realized));
    assert_eq!(book.cash()[0].amount(), dec(balance));
    assert_eq!(
        position.realized_profit().amount() - position.cost_basis().amount(),
        book.cash()[0].amount()
    );
}

#[test]
fn fifo_closes_old_lots_then_opens_the_other_side() {
    let mut book = book();
    let cases = [
        (OrderSide::Buy, "2", "100", "2", "200", "0", "-200"),
        (OrderSide::Buy, "3", "110", "5", "530", "0", "-530"),
        (OrderSide::Sell, "3", "120", "2", "220", "50", "-170"),
        (OrderSide::Sell, "5", "90", "-3", "-270", "10", "280"),
        (OrderSide::Buy, "1", "80", "-2", "-180", "20", "200"),
        (OrderSide::Buy, "4", "100", "2", "200", "0", "-200"),
        (OrderSide::Sell, "2", "100", "0", "0", "0", "0"),
    ];
    for (index, (side, q, p, quantity, basis, realized, cash)) in cases.into_iter().enumerate() {
        book.apply(&execution(&index.to_string(), side, q, p)).unwrap();
        assert_state(&book, quantity, basis, realized, cash);
    }
}

#[test]
fn lot_times_follow_booking_order_through_closes_and_reversals() {
    for (open, close) in [
        (OrderSide::Buy, OrderSide::Sell),
        (OrderSide::Sell, OrderSide::Buy),
    ] {
        let mut book = book();
        let timed = |id, side, quantity, price, nanos| {
            let mut fill = execution(id, side, quantity, price);
            fill.fill.executed_at = Timestamp::from_unix_nanos(nanos);
            fill
        };
        let lot = |quantity, fill: &Execution| (dec(quantity), fill.fill.price, Some(fill.fill.executed_at));
        let lots = |book: &Tracked| book.position(&instrument()).unwrap().lots().collect::<Vec<_>>();

        // The ledger sees time zero. The first execution lies ahead and the second behind.
        let first = timed("1", open, "3", "100", 101);
        let second = timed("2", open, "4", "110", -17);
        book.apply(&first).unwrap();
        assert_eq!(lots(&book), [lot("3", &first)]);
        book.apply(&second).unwrap();
        assert_eq!(lots(&book), [lot("3", &first), lot("4", &second)]);

        book.apply(&timed("3", close, "1", "120", 33)).unwrap();
        assert_eq!(lots(&book), [lot("2", &first), lot("4", &second)]);
        book.apply(&timed("4", close, "3", "120", 44)).unwrap();
        assert_eq!(lots(&book), [lot("3", &second)]);

        let reversal = timed("5", close, "5", "90", 55);
        book.apply(&reversal).unwrap();
        assert_eq!(lots(&book), [lot("2", &reversal)]);
        let before = book.clone();
        assert_eq!(book.apply(&reversal), Ok(Outcome::Duplicate));
        assert_eq!(book, before);
    }
}

#[test]
fn fractional_lots_and_negative_prices_remain_exact() {
    let mut book = book();
    book.apply(&execution("1", OrderSide::Buy, "0.3", "-1.11"))
        .unwrap();
    assert_state(&book, "0.3", "-0.333", "0", "0.333");
    book.apply(&execution("2", OrderSide::Sell, "0.1", "0")).unwrap();
    assert_state(&book, "0.2", "-0.222", "0.111", "0.333");
    book.apply(&execution("3", OrderSide::Sell, "0.3", "-2")).unwrap();
    assert_state(&book, "-0.1", "0.2", "-0.067", "-0.267");
}

fn conflicts(book: &mut Tracked, execution: &Execution) -> bool {
    let now = Timestamp::from_unix_nanos(0);
    matches!(
        book.ledger.admit(execution.clone(), now),
        Err(LedgerError::Conflict { .. })
    )
}

#[test]
fn duplicates_after_later_fills_and_conflicting_restatements_change_nothing() {
    let mut book = book();
    let fill = execution("1", OrderSide::Buy, "2", "100");
    book.apply(&fill).unwrap();
    book.apply(&execution("2", OrderSide::Sell, "3", "110")).unwrap();
    let before = book.clone();
    assert_eq!(book.apply(&fill), Ok(Outcome::Duplicate));
    assert_eq!(book, before);
    let mut changed = fill.clone();
    changed.instrument = InstrumentId::new("OTHER").unwrap();
    assert!(conflicts(&mut book, &changed));
    changed = fill.clone();
    changed.client_order_id = ClientOrderId::new("order-2").unwrap();
    assert!(conflicts(&mut book, &changed));
    changed = execution("1", OrderSide::Buy, "2", "101");
    assert!(conflicts(&mut book, &changed));
    assert_eq!(book, before);
}

#[test]
fn identities_are_scoped_by_both_venue_and_account() {
    for other in [
        Scope::new("other-venue", "ACC-0001").unwrap(),
        Scope::new("example-venue", "ACC-0002").unwrap(),
    ] {
        let mut first = book();
        let mut second = tracked(other, vec![]);
        let mut fill = execution("1", OrderSide::Buy, "1", "100");
        first.apply(&fill).unwrap();
        let before = second.clone();
        assert_eq!(second.apply(&fill), Err(ApplyError::ScopeMismatch));
        assert_eq!(second, before);
        fill.scope = other;
        assert_eq!(second.apply(&fill), Ok(Outcome::Applied));
    }
}

fn fill_both(order: &mut Order, book: &mut Tracked, execution: &Execution) {
    let now = Timestamp::from_unix_nanos(0);
    let Admission::New(new) = book.ledger.admit(execution.clone(), now).unwrap() else {
        panic!("expected a new execution")
    };
    new.apply(order, &mut book.book).unwrap();
}

#[test]
fn late_and_overfilled_orders_still_contribute_every_execution() {
    let first = execution("1", OrderSide::Buy, "2", "100");
    let place = PlaceOrder::new(
        CommandId::new("place-1").unwrap(),
        first.client_order_id,
        scope(),
        instrument(),
        first.side,
        spec().quantity(dec("3")).unwrap(),
        None,
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        1000,
    );
    let mut order = Order::new(&place);
    let mut book = book();
    order.apply(OrderEvent::Acknowledged);
    fill_both(&mut order, &mut book, &first);
    order.apply(OrderEvent::Cancelled);
    let late = execution("2", OrderSide::Buy, "4", "110");
    fill_both(&mut order, &mut book, &late);
    assert_eq!(order.status(), Status::Cancelled);
    assert_state(&book, "6", "640", "0", "-640");
}

#[test]
fn every_failed_application_rolls_back_including_deduplication() {
    let huge = "79228162514264337593543950335";
    // A notional that cannot convert to Decimal, cash overflow, then an inexact cash sum.
    let cases = [
        (
            vec![],
            execution(
                "bad",
                OrderSide::Buy,
                "9223372036.854775807",
                "9223372036.854775807",
            ),
            MoneyError::OutOfRange,
        ),
        (
            vec![cash(huge)],
            execution("bad", OrderSide::Sell, "1", "1"),
            MoneyError::Overflow,
        ),
        (
            vec![cash(huge)],
            execution("bad", OrderSide::Sell, "1", "0.1"),
            MoneyError::Inexact,
        ),
    ];
    for (opening, fill, error) in cases {
        let mut book = tracked(scope(), opening);
        let before = book.clone();
        assert_eq!(book.apply(&fill), Err(ApplyError::Arithmetic(error)));
        assert_eq!(book, before);
        assert!(book.execution(&fill.fill.execution_id).is_none());
    }
}

#[test]
fn failure_after_consuming_candidate_lots_does_not_change_the_book() {
    // The full fill has an exact notional, but closing only part of the old lot does not.
    let mut book = book();
    book.apply(&execution(
        "1",
        OrderSide::Buy,
        "7000000000",
        "7000000000.000000001",
    ))
    .unwrap();
    let before = book.clone();
    assert_eq!(
        book.apply(&execution("retry", OrderSide::Sell, "6999999999.999999999", "0")),
        Err(ApplyError::Arithmetic(MoneyError::Inexact))
    );
    assert_eq!(book, before);
    // The failed execution id was not consumed.
    assert_eq!(
        book.apply(&execution("retry", OrderSide::Sell, "7000000000", "0")),
        Ok(Outcome::Applied)
    );
}

#[test]
fn inexact_basis_leaves_cash_and_position_unchanged() {
    // Arrange for cash to cancel exactly, while adding a fine amount to a large basis cannot.
    let mut book = tracked(scope(), vec![cash("49000000000000000000.000000001")]);
    book.apply(&execution("1", OrderSide::Buy, "7000000000", "7000000000"))
        .unwrap();
    let before = book.clone();
    assert_eq!(
        book.apply(&execution("2", OrderSide::Buy, "0.000000001", "0.000000001")),
        Err(ApplyError::Arithmetic(MoneyError::Inexact))
    );
    assert_eq!(book, before);
}

#[test]
fn cash_combines_instruments_but_their_cost_bases_stay_separate() {
    let mut book = book();
    book.apply(&execution("1", OrderSide::Buy, "2", "100")).unwrap();
    let mut other = execution("2", OrderSide::Sell, "3", "10");
    other.instrument = InstrumentId::new("OTHER").unwrap();
    book.apply(&other).unwrap();
    assert_eq!(book.cash(), &[cash("-170")]);
    assert_eq!(
        book.position(&instrument()).unwrap().cost_basis().amount(),
        dec("200")
    );
    assert_eq!(
        book.position(&other.instrument).unwrap().cost_basis().amount(),
        dec("-30")
    );
    let report = snapshot(
        vec![
            row("2"),
            ReportedPosition {
                instrument: other.instrument,
                quantity: dec("-3"),
                currency: usd(),
            },
        ],
        vec![cash("-170")],
        vec![],
    );
    assert!(book.reconcile(Report::Complete(&report)).unwrap().is_reconciled());
}

#[test]
fn currencies_are_isolated_and_incompatible_changes_are_atomic() {
    let mut book = book();
    let fill = execution("1", OrderSide::Buy, "1", "100");
    book.apply(&fill).unwrap();
    let before = book.clone();
    for currency in [Currency::new("EUR", 2).unwrap(), Currency::new("USD", 3).unwrap()] {
        let mut changed = execution("2", OrderSide::Buy, "1", "100");
        changed.currency = currency;
        assert!(matches!(
            book.apply(&changed),
            Err(ApplyError::Arithmetic(MoneyError::CurrencyMismatch { .. }))
        ));
        assert_eq!(book, before);
    }
    let mut other = execution("2", OrderSide::Sell, "2", "50");
    other.instrument = InstrumentId::new("OTHER").unwrap();
    other.currency = Currency::new("EUR", 2).unwrap();
    book.apply(&other).unwrap();
    assert_eq!(
        book.cash(),
        &[cash("-100"), Balance::new(dec("100"), other.currency)]
    );
    assert_eq!(
        Book::new(scope(), LIMITS, vec![cash("1"), cash("2")]),
        Err(ApplyError::DuplicateCurrency)
    );
    assert_eq!(
        Book::new(
            scope(),
            LIMITS,
            vec![
                cash("1"),
                Balance::new(dec("2"), Currency::new("USD", 3).unwrap())
            ]
        ),
        Err(ApplyError::DuplicateCurrency)
    );
}

#[test]
fn reports_distinguish_unknown_from_explicit_flat_and_compare_both_directions() {
    let mut book = book();
    book.apply(&execution("1", OrderSide::Buy, "2", "100")).unwrap();
    let before = book.clone();
    assert_eq!(book.reconcile(Report::Missing), Ok(Reconciliation::Missing));
    assert_eq!(book.reconcile(Report::Incomplete), Ok(Reconciliation::Incomplete));
    assert!(!book.reconcile(Report::Missing).unwrap().is_reconciled());
    assert!(!book.reconcile(Report::Incomplete).unwrap().is_reconciled());
    let flat = snapshot(vec![], vec![], vec![]);
    assert_eq!(
        book.reconcile(Report::Complete(&flat)).unwrap(),
        Reconciliation::Compared {
            differences: vec![
                Difference::Position {
                    instrument: instrument(),
                    book: dec("2"),
                    venue: Decimal::ZERO
                },
                Difference::Cash {
                    currency: usd(),
                    book: dec("-200"),
                    venue: Decimal::ZERO
                }
            ],
            foreign_executions: vec![],
            excluded: vec![],
            pre_adopted: vec![],
            unattributed: vec![],
        }
    );
    let matching = snapshot(vec![row("2")], vec![cash("-200")], vec![]);
    assert!(
        book.reconcile(Report::Complete(&matching))
            .unwrap()
            .is_reconciled()
    );
    let empty = tracked(scope(), vec![]);
    let unexpected = empty.reconcile(Report::Complete(&matching)).unwrap();
    assert!(matches!(unexpected, Reconciliation::Compared { differences, .. } if differences.len() == 2));
    assert_eq!(book, before);
}

#[test]
fn policy_cannot_hide_mismatches_or_conflicting_executions() {
    let mut book = book();
    book.apply(&execution("known", OrderSide::Buy, "1", "100"))
        .unwrap();
    let records = vec![
        execution("known", OrderSide::Buy, "1", "101"),
        execution("foreign", OrderSide::Sell, "1", "100"),
        execution("excluded", OrderSide::Sell, "1", "100"),
        execution("adopted", OrderSide::Sell, "1", "100"),
    ];
    let report = snapshot(vec![], vec![], records);
    let result = book
        .reconcile_with(Report::Complete(&report), |id| match id.as_str() {
            "excluded" => ForeignPolicy::Excluded,
            "adopted" => ForeignPolicy::PreAdopted,
            "foreign" => ForeignPolicy::Foreign,
            _ => panic!("policy must not receive known execution ids"),
        })
        .unwrap();
    assert!(!result.is_reconciled());
    let Reconciliation::Compared {
        differences,
        foreign_executions,
        excluded,
        pre_adopted,
        unattributed: _,
    } = result
    else {
        panic!("expected comparison");
    };
    assert_eq!(differences.len(), 3);
    assert!(matches!(
        differences.last(),
        Some(Difference::ConflictingExecution { .. })
    ));
    assert_eq!(foreign_executions[0].fill.execution_id.as_str(), "foreign");
    assert_eq!(excluded[0].fill.execution_id.as_str(), "excluded");
    assert_eq!(pre_adopted[0].fill.execution_id.as_str(), "adopted");
}

#[test]
fn foreign_executions_block_even_when_balances_match_and_exceptions_are_auditable() {
    let book = book();
    let report = snapshot(vec![], vec![], vec![execution("1", OrderSide::Buy, "1", "100")]);
    let before = book.clone();
    assert!(!book.reconcile(Report::Complete(&report)).unwrap().is_reconciled());
    for decision in [ForeignPolicy::Excluded, ForeignPolicy::PreAdopted] {
        let result = book
            .reconcile_with(Report::Complete(&report), |_| decision)
            .unwrap();
        assert!(result.is_reconciled());
        assert!(
            matches!(result, Reconciliation::Compared { excluded, pre_adopted, .. } if excluded.len() + pre_adopted.len() == 1)
        );
    }
    assert_eq!(book, before);
}

#[test]
fn snapshot_rejects_ambiguous_rows_and_wrong_scopes() {
    let fill = execution("1", OrderSide::Buy, "1", "100");
    assert_eq!(
        Snapshot::new(scope(), vec![row("1"), row("1")], vec![], vec![]),
        Err(SnapshotError::DuplicatePosition)
    );
    assert_eq!(
        Snapshot::new(scope(), vec![], vec![cash("1"), cash("1")], vec![]),
        Err(SnapshotError::DuplicateCurrency)
    );
    assert_eq!(
        Snapshot::new(scope(), vec![], vec![], vec![fill.clone(), fill.clone()]),
        Err(SnapshotError::DuplicateExecution)
    );
    let wrong = Scope::new("other-venue", "ACC-0001").unwrap();
    assert_eq!(
        Snapshot::new(wrong, vec![], vec![], vec![fill]),
        Err(SnapshotError::ScopeMismatch)
    );
    let report = Snapshot::new(wrong, vec![], vec![], vec![]).unwrap();
    assert_eq!(
        book().reconcile(Report::Complete(&report)),
        Err(SnapshotError::ScopeMismatch)
    );
    let mismatched = Balance::new(Decimal::ZERO, Currency::new("USD", 3).unwrap());
    assert_eq!(
        Snapshot::new(scope(), vec![row("1")], vec![mismatched], vec![]),
        Err(SnapshotError::CurrencyMismatch)
    );
}

fn by_hand(id: &str) -> Unattributed {
    Unattributed {
        execution_id: ExecutionId::new(id).unwrap(),
        executed_at: Timestamp::from_unix_nanos(5),
    }
}

#[test]
fn an_unattributed_execution_is_foreign_unless_the_policy_excuses_it() {
    let book = book();
    let report = Snapshot::with_unattributed(scope(), vec![], vec![], vec![], vec![by_hand("hand")]).unwrap();
    assert!(!book.reconcile(Report::Complete(&report)).unwrap().is_reconciled());
    for policy in [ForeignPolicy::Excluded, ForeignPolicy::PreAdopted] {
        let result = book
            .reconcile_with(Report::Complete(&report), |_| policy)
            .unwrap();
        assert!(result.is_reconciled());
        assert!(matches!(
            result,
            Reconciliation::Compared { unattributed, .. } if unattributed == vec![(by_hand("hand"), policy)]
        ));
    }
}

#[test]
fn an_unattributed_row_the_ledger_holds_differs_and_nothing_excuses_it() {
    let mut book = book();
    book.apply(&execution("1", OrderSide::Buy, "1", "100")).unwrap();
    let report = Snapshot::with_unattributed(
        scope(),
        vec![row("1")],
        vec![cash("-100")],
        vec![],
        vec![by_hand("1")],
    )
    .unwrap();
    let results = [
        book.reconcile(Report::Complete(&report)).unwrap(),
        book.reconcile_with(Report::Complete(&report), |_| {
            panic!("the policy is not asked about an id the ledger holds")
        })
        .unwrap(),
    ];
    for result in results {
        assert!(!result.is_reconciled());
        assert!(matches!(
            result,
            Reconciliation::Compared { differences, unattributed, .. }
                if differences.is_empty() && unattributed == vec![(by_hand("1"), ForeignPolicy::Foreign)]
        ));
    }
}

#[test]
fn an_unattributed_execution_is_one_row_with_one_id() {
    let fill = execution("1", OrderSide::Buy, "1", "100");
    assert_eq!(
        Snapshot::with_unattributed(scope(), vec![], vec![], vec![], vec![by_hand("1"), by_hand("1")]),
        Err(SnapshotError::DuplicateExecution)
    );
    assert_eq!(
        Snapshot::with_unattributed(scope(), vec![], vec![], vec![fill.clone()], vec![by_hand("1")]),
        Err(SnapshotError::DuplicateExecution)
    );
    let mut report = Snapshot::with_capacity(scope(), 2).unwrap();
    report.push_unattributed(by_hand("1")).unwrap();
    assert_eq!(
        report.push_execution(fill),
        Err(SnapshotError::DuplicateExecution)
    );
    report.push_unattributed(by_hand("2")).unwrap();
    assert_eq!(report.push_unattributed(by_hand("3")), Err(SnapshotError::Full));
    assert_eq!(report.unattributed().len(), 2);
}

#[test]
fn currency_mismatches_are_not_hidden_by_equal_numbers() {
    let mut book = book();
    book.apply(&execution("1", OrderSide::Buy, "1", "100")).unwrap();
    let other = Currency::new("USD", 3).unwrap();
    let report = snapshot(
        vec![ReportedPosition {
            currency: other,
            ..row("1")
        }],
        vec![Balance::new(dec("-100"), other)],
        vec![],
    );
    let result = book.reconcile(Report::Complete(&report)).unwrap();
    assert!(!result.is_reconciled());
    assert!(
        matches!(result, Reconciliation::Compared { differences, .. } if matches!(&differences[..], [Difference::PositionCurrency { .. }, Difference::CashCurrency { .. }]))
    );
}

fn limited(positions: usize, lots_per_position: usize, currencies: usize) -> Tracked {
    let mut tracked = book();
    let limits = Limits {
        positions,
        lots_per_position,
        currencies,
        accounting_identities: 16,
        waiting_fees: 8,
    };
    tracked.book = Book::new(scope(), limits, vec![]).unwrap();
    tracked
}

/// The refused fill leaves the book as it was and its id unrecorded.
fn assert_full(book: &mut Tracked, fill: &Execution, capacity: Capacity) {
    let before = book.clone();
    assert_eq!(book.apply(fill), Err(ApplyError::CapacityReached(capacity)));
    assert_eq!(*book, before);
    assert!(book.execution(&fill.fill.execution_id).is_none());
}

#[test]
fn a_full_book_refuses_a_new_position_lot_or_currency_and_changes_nothing() {
    let mut book = limited(1, 2, 1);
    book.apply(&execution("1", OrderSide::Buy, "1", "100")).unwrap();
    book.apply(&execution("2", OrderSide::Buy, "1", "110")).unwrap();
    assert_full(
        &mut book,
        &execution("3", OrderSide::Buy, "1", "120"),
        Capacity::Lots,
    );
    let mut other = execution("3", OrderSide::Buy, "1", "120");
    other.instrument = InstrumentId::new("OTHER").unwrap();
    assert_full(&mut book, &other, Capacity::Positions);
    other.currency = Currency::new("EUR", 2).unwrap();
    assert_full(&mut book, &other, Capacity::Currencies);

    // With every lot taken, a partial close still fits.
    book.apply(&execution("4", OrderSide::Sell, "0.5", "100"))
        .unwrap();
    assert_eq!(book.position(&instrument()).unwrap().open_lots(), 2);
    // Crossing zero frees the old lots before the new one opens.
    book.apply(&execution("5", OrderSide::Sell, "3", "100")).unwrap();
    assert_eq!(book.position(&instrument()).unwrap().open_lots(), 1);
    // A flat position keeps its place and its realized profit.
    book.apply(&execution("6", OrderSide::Buy, "1.5", "100")).unwrap();
    assert_eq!(book.position(&instrument()).unwrap().open_lots(), 0);
    let mut other = execution("7", OrderSide::Buy, "1", "100");
    other.instrument = InstrumentId::new("OTHER").unwrap();
    assert_full(&mut book, &other, Capacity::Positions);
}

#[test]
fn limits_are_checked_when_the_book_is_built() {
    let new = |positions, lots_per_position, currencies, opening| {
        let limits = Limits {
            positions,
            lots_per_position,
            currencies,
            accounting_identities: 16,
            waiting_fees: 8,
        };
        Book::new(scope(), limits, opening)
    };
    for (p, l, c) in [(0, 1, 1), (1, 0, 1), (1, 1, 0)] {
        assert_eq!(new(p, l, c, vec![]), Err(ApplyError::ZeroCapacity));
    }
    for (p, l, c) in [(usize::MAX, 2, 1), (1, usize::MAX, 1), (1, 1, usize::MAX)] {
        assert_eq!(new(p, l, c, vec![]), Err(ApplyError::CapacityTooLarge));
    }
    let two = vec![
        cash("1"),
        Balance::new(dec("1"), Currency::new("EUR", 2).unwrap()),
    ];
    assert_eq!(
        new(1, 1, 1, two.clone()),
        Err(ApplyError::CapacityReached(Capacity::Currencies))
    );
    assert_eq!(new(1, 1, 2, two.clone()).unwrap().cash(), two);
}

#[test]
fn copying_replaces_every_position_lot_and_balance() {
    let mut source = book();
    source.apply(&execution("1", OrderSide::Buy, "2", "100")).unwrap();
    source.apply(&execution("2", OrderSide::Buy, "1", "110")).unwrap();
    let mut target = book();
    for (id, name) in [("a", "AAA"), ("b", "ZZZ")] {
        let mut fill = execution(id, OrderSide::Sell, "1", "5");
        fill.instrument = InstrumentId::new(name).unwrap();
        fill.currency = Currency::new("EUR", 2).unwrap();
        target.apply(&fill).unwrap();
    }
    target.book.copy_from(&source.book);
    assert_eq!(target.book, source.book);
    assert_eq!(target.positions().len(), 1);
    // The copied lots close in the same order, and leave the source alone.
    target
        .apply(&execution("3", OrderSide::Sell, "2", "120"))
        .unwrap();
    assert_eq!(
        target.position(&instrument()).unwrap().realized_profit(),
        cash("40")
    );
    assert_eq!(source.position(&instrument()).unwrap().open_lots(), 2);
}

proptest! {
    #[test]
    fn cash_quantity_conservation_and_replay_after_every_event(events in prop::collection::vec((any::<bool>(), 1i64..20, -1000i64..1000), 1..100)) {
        let opening = vec![cash("10000")];
        let mut live = tracked(scope(), opening.clone());
        let mut replay = tracked(scope(), opening);
        let mut quantity = 0i64;
        let mut net_cash = 0i64;
        // Force both zero crossings in every generated case; random tails then vary lot consumption.
        let prefix = [(true, 2, 100), (false, 5, 110), (true, 4, 90)];
        let mut crossed_long = false;
        let mut crossed_short = false;
        for (index, (buy, q, p)) in prefix.into_iter().chain(events).enumerate() {
            let fill = execution(&index.to_string(), if buy { OrderSide::Buy } else { OrderSide::Sell }, &q.to_string(), &p.to_string());
            let signed = if buy { q } else { -q };
            let old = quantity;
            quantity += signed;
            crossed_long |= old < 0 && quantity > 0;
            crossed_short |= old > 0 && quantity < 0;
            net_cash -= signed * p;
            live.apply(&fill).unwrap();
            let before = live.clone();
            prop_assert_eq!(live.apply(&fill).unwrap(), Outcome::Duplicate);
            prop_assert_eq!(&live, &before);
            replay.apply(&fill).unwrap();
            replay.apply(&fill).unwrap();
            prop_assert_eq!(&live, &replay);
            let position = live.position(&instrument()).unwrap();
            prop_assert_eq!(position.quantity(), Decimal::from(quantity));
            prop_assert_eq!(live.cash()[0].amount(), Decimal::from(10000 + net_cash));
            prop_assert_eq!(position.realized_profit().amount() - position.cost_basis().amount(), Decimal::from(net_cash));
            if quantity == 0 { prop_assert_eq!(position.cost_basis().amount(), Decimal::ZERO); }
        }
        prop_assert!(crossed_long && crossed_short);
    }
    #[test]
    fn order_and_book_agree_with_a_list_of_the_accepted_fills(
        // (id, quantity, what is wrong with it)
        steps in prop::collection::vec((0u8..10, 1i64..5, 0u8..4), 1..80),
    ) {
        let base = execution("base", OrderSide::Buy, "1", "10");
        let mut order = order_for(&base);
        let mut tracked = book();
        let mut model: Vec<Execution> = Vec::new();
        for (id, quantity, wrong) in steps {
            let mut fill = execution(&id.to_string(), OrderSide::Buy, &quantity.to_string(), "10");
            match wrong {
                // Refused by the order.
                1 => fill.client_order_id = ClientOrderId::new("order-2").unwrap(),
                // Refused by the book unless it is the first definition of the currency it takes.
                2 => fill.currency = Currency::new("USD", 3).unwrap(),
                _ => {}
            }
            let held = model.iter().find(|e| e.fill.execution_id == fill.fill.execution_id);
            let before = (order.clone(), tracked.clone());
            let now = Timestamp::from_unix_nanos(0);
            let accepted = match tracked.ledger.admit(fill.clone(), now) {
                Ok(Admission::Duplicate) => {
                    prop_assert_eq!(held, Some(&fill));
                    false
                }
                Err(error) => {
                    let conflict = matches!(error, LedgerError::Conflict { .. });
                    prop_assert!(conflict);
                    prop_assert!(held.is_some_and(|e| *e != fill));
                    false
                }
                Ok(Admission::New(new)) => {
                    prop_assert!(held.is_none());
                    let result = new.apply(&mut order, &mut tracked.book);
                    if wrong == 1 {
                        let other = Err(FillRefused::Order(InvalidReason::OtherOrder));
                        prop_assert_eq!(&result, &other);
                    } else if model.first().is_some_and(|e| e.currency != fill.currency) {
                        let by_book = matches!(result, Err(FillRefused::Book(_)));
                        prop_assert!(by_book);
                    } else {
                        prop_assert!(result.is_ok());
                    }
                    result.is_ok()
                }
            };
            if accepted {
                model.push(fill);
            } else {
                prop_assert_eq!(&(order.clone(), tracked.clone()), &before);
            }
            let total: Decimal = model.iter().map(|e| e.fill.quantity.to_decimal()).sum();
            prop_assert_eq!(order.filled().to_decimal(), total);
            prop_assert_eq!(order.fill_count(), model.len() as u64);
            prop_assert_eq!(tracked.ledger.len(), model.len());
            let position = tracked.position(&instrument());
            prop_assert_eq!(position.map_or(Decimal::ZERO, |p| p.quantity()), total);
            let cash = tracked.cash().first().map_or(Decimal::ZERO, |b| b.amount());
            prop_assert_eq!(cash, -total * Decimal::TEN);
        }
    }
}

fn restore_from(target: &mut Book, source: &Book) -> Result<(), ApplyError> {
    let positions: Vec<_> = source
        .positions()
        .map(|(instrument, position)| RestoredPosition {
            instrument,
            quantity: position.quantity(),
            realized: position.realized_profit(),
            filled: position.filled(),
            lots: position.lots(),
        })
        .collect();
    target.restore(
        source.cash().iter().copied(),
        positions.iter().cloned(),
        RestoredAccounting {
            fees: source.saved_fees().collect::<Vec<_>>(),
            movements: source.movements().copied().collect::<Vec<_>>(),
            conversions: source.conversions().copied().collect::<Vec<_>>(),
            fee_totals: source.applied_fees().iter().copied(),
            movement_totals: source.movement_totals().iter().copied(),
            adoptions: source.adoptions().iter().copied(),
        },
    )
}

type Nothing = RestoredAccounting<
    [RestoredFee; 0],
    [CashMovement; 0],
    [CashConversion; 0],
    [Balance; 0],
    [MovementTotals; 0],
    [AdoptionRecord; 0],
>;

fn nothing_accounted() -> Nothing {
    RestoredAccounting {
        fees: [],
        movements: [],
        conversions: [],
        fee_totals: [],
        movement_totals: [],
        adoptions: [],
    }
}

#[test]
fn a_restored_book_holds_the_same_lots_in_every_direction() {
    // A part-closed long, a short, and a position that is flat again.
    let histories: [&[(OrderSide, &str, &str)]; 3] = [
        &[
            (OrderSide::Buy, "2", "100"),
            (OrderSide::Buy, "3", "110"),
            (OrderSide::Sell, "3", "120"),
        ],
        &[(OrderSide::Sell, "2", "-5"), (OrderSide::Sell, "1.5", "4")],
        &[(OrderSide::Buy, "1", "10"), (OrderSide::Sell, "1", "12")],
    ];
    for history in histories {
        let mut source = book();
        for (index, (side, quantity, price)) in history.iter().enumerate() {
            let mut fill = execution(&index.to_string(), *side, quantity, price);
            fill.fill.executed_at = Timestamp::from_unix_nanos(101 + index as i64);
            source.apply(&fill).unwrap();
        }
        let mut copy = book();
        copy.book.copy_from(&source.book);
        assert_eq!(copy.book, source.book);
        let mut restored = book();
        restored
            .apply(&execution("other", OrderSide::Buy, "7", "7"))
            .unwrap();
        restore_from(&mut restored.book, &source.book).unwrap();
        assert_eq!(restored.book, source.book);
    }
}

#[test]
fn restored_totals_must_be_what_the_fees_and_movements_add_up_to() {
    let at = Timestamp::from_unix_nanos(1);
    let evidence = EvidenceId::new("statement-1").unwrap();
    let applied = ExecutionFee::new(
        scope(),
        FeeId::new("fee-1").unwrap(),
        ExecutionId::new("exec-1").unwrap(),
        cash("3"),
        at,
        evidence,
    )
    .unwrap();
    let movement = |id: &str, kind, amount: &str| {
        CashMovement::new(
            scope(),
            MovementId::new(id).unwrap(),
            kind,
            cash(amount),
            at,
            evidence,
        )
        .unwrap()
    };
    let fees = [RestoredFee {
        fee: applied,
        waiting: None,
    }];
    // The interest was paid in before it was charged: summing it in id order would leave the
    // range of a decimal on the way.
    let large = "-50000000000000000000000000000";
    let movements = [
        movement("move-1", MovementKind::Deposit, "8"),
        movement("move-2", MovementKind::Interest, large),
        movement("move-3", MovementKind::Interest, large),
        movement("move-4", MovementKind::Interest, "50000000000000000000000000000"),
    ];
    let totals = |deposits: &str, withdrawals: &str, interest: &str| {
        MovementTotals::restored(
            usd(),
            dec(deposits),
            dec(withdrawals),
            dec(interest),
            Decimal::ZERO,
            Decimal::ZERO,
            Decimal::ZERO,
        )
    };
    let restore = |fee_total: &str, movement_total: MovementTotals| {
        let mut target = book();
        let before = target.book.clone();
        let result = target.book.restore(
            [cash("0")],
            std::iter::empty::<RestoredPosition<Vec<(Decimal, money::Price, Option<Timestamp>)>>>(),
            RestoredAccounting {
                fees,
                movements,
                conversions: [],
                fee_totals: [cash(fee_total)],
                movement_totals: [movement_total],
                adoptions: [],
            },
        );
        if result.is_err() {
            assert_eq!(target.book, before);
        }
        result
    };
    assert_eq!(restore("3", totals("8", "0", large)), Ok(()));
    for (fee_total, movement_total) in [
        ("0", totals("8", "0", large)),
        ("4", totals("8", "0", large)),
        ("3", totals("0", "0", large)),
        ("3", totals("8", "8", large)),
        ("3", totals("8", "0", "0")),
    ] {
        assert_eq!(restore(fee_total, movement_total), Err(ApplyError::BrokenState));
    }
}

#[test]
fn a_refused_restore_changes_nothing() {
    let mut source = book();
    source.apply(&execution("1", OrderSide::Buy, "2", "100")).unwrap();
    let mut target = limited(1, 1, 1);
    let before = target.book.clone();
    let lots = vec![(dec("1"), spec().price(dec("100")).unwrap(), None); 2];
    let position = RestoredPosition {
        instrument: instrument(),
        quantity: dec("2"),
        realized: cash("0"),
        filled: false,
        lots,
    };
    assert_eq!(
        target
            .book
            .restore([cash("0")], [position.clone()], nothing_accounted()),
        Err(ApplyError::CapacityReached(Capacity::Lots))
    );
    // Lots that do not add up to the position.
    let short = RestoredPosition {
        quantity: dec("3"),
        ..position
    };
    assert_eq!(
        source.book.restore([cash("0")], [short], nothing_accounted()),
        Err(ApplyError::BrokenState)
    );
    assert_eq!(target.book, before);
    assert_eq!(source.position(&instrument()).unwrap().quantity(), dec("2"));
}

#[test]
fn a_saved_book_restores_its_conversions_and_their_totals_must_add_up() {
    let eur = Currency::new("EUR", 2).unwrap();
    let opening = vec![cash("0"), Balance::new(Decimal::ZERO, eur)];
    // Signed legs both ways: summed in id order they would leave the range of a decimal.
    let large = "50000000000000000000000000000";
    let conversion = |id: &str, from: Currency, to: Currency, amount: &str| {
        CashConversion::new(
            scope(),
            MovementId::new(id).unwrap(),
            Balance::new(-dec(amount), from),
            Balance::new(dec(amount), to),
            Timestamp::from_unix_nanos(0),
            EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap()
    };
    let history = [
        conversion("c1", usd(), eur, large),
        conversion("c3", eur, usd(), large),
        conversion("c2", usd(), eur, large),
        conversion("c4", eur, usd(), large),
    ];
    let mut source = tracked(scope(), opening.clone());
    for input in history {
        source
            .book
            .admit_conversion(input, Timestamp::from_unix_nanos(0))
            .unwrap();
    }
    let mut restored = tracked(scope(), opening.clone());
    restore_from(&mut restored.book, &source.book).unwrap();
    assert_eq!(restored.book, source.book);

    let conversions: Vec<_> = source.book.conversions().copied().collect();
    let totals: Vec<_> = source.book.movement_totals().to_vec();
    let refused = |conversions: Vec<CashConversion>, totals: Vec<MovementTotals>| {
        let mut target = tracked(scope(), opening.clone());
        let before = target.book.clone();
        let result = target.book.restore(
            source.book.cash().iter().copied(),
            std::iter::empty::<RestoredPosition<Vec<(Decimal, money::Price, Option<Timestamp>)>>>(),
            RestoredAccounting {
                fees: [],
                movements: [],
                conversions,
                fee_totals: [],
                movement_totals: totals,
                adoptions: [],
            },
        );
        assert_eq!(result, Err(ApplyError::BrokenState));
        assert_eq!(target.book, before);
    };
    refused(conversions[..3].to_vec(), totals.clone());
    refused(conversions.iter().rev().copied().collect(), totals.clone());
    refused(conversions, totals[..1].to_vec());
}

#[test]
fn cash_in_each_currency_follows_the_identity_after_a_fill_a_fee_and_a_conversion() {
    let eur = Currency::new("EUR", 2).unwrap();
    let now = Timestamp::from_unix_nanos(0);
    let opening = vec![cash("1000"), Balance::new(dec("500"), eur)];
    let mut live = tracked(scope(), opening.clone());
    live.apply(&execution("exec-1", OrderSide::Buy, "2", "100"))
        .unwrap();
    let fee = ExecutionFee::new(
        scope(),
        FeeId::new("fee-1").unwrap(),
        ExecutionId::new("exec-1").unwrap(),
        cash("1.5"),
        now,
        EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap();
    let booked = ExecutionConfirmation::from_ledger(&live.ledger, &scope(), &fee.execution());
    live.book
        .admit_fee(fee, now, Duration::from_secs(1), booked.as_ref())
        .unwrap();
    let conversion = CashConversion::new(
        scope(),
        MovementId::new("conversion-1").unwrap(),
        cash("-110"),
        Balance::new(dec("100"), eur),
        now,
        EvidenceId::new("statement-2").unwrap(),
    )
    .unwrap();
    live.book.admit_conversion(conversion, now).unwrap();

    let position = live.position(&instrument()).unwrap();
    for (held, opened) in live.cash().iter().zip(&opening) {
        let currency = opened.currency();
        let trading = if currency == usd() {
            position.realized_profit().amount() - position.cost_basis().amount()
        } else {
            Decimal::ZERO
        };
        let fees: Decimal = live
            .applied_fees()
            .iter()
            .filter(|total| total.currency() == currency)
            .map(|total| total.amount())
            .sum();
        let moved = live
            .movement_totals()
            .iter()
            .find(|totals| totals.currency() == currency)
            .unwrap()
            .net()
            .unwrap();
        assert_eq!(held.amount() - opened.amount(), trading - fees + moved);
    }
    assert_eq!(live.cash()[0].amount(), dec("688.5"));
    assert_eq!(live.cash()[1].amount(), dec("600"));
}
