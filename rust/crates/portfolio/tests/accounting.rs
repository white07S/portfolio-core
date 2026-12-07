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
use ids::InstrumentId;
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, MoneyError};
use orders::{
    Admission, Execution, ExecutionLedger, Fill, FillRefused, InvalidReason, LedgerError, Order, OrderEvent,
    PlaceOrder, Scope, Status,
};
use portfolio::{
    ApplyError, Balance, Book, Difference, ForeignPolicy, Reconciliation, Report, ReportedPosition, Snapshot,
    SnapshotError,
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
        execution.side,
        execution.fill.quantity,
        None,
        1000,
    ))
}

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
        book: Book::new(scope, opening).unwrap(),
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
        policy: impl Fn(&Execution) -> ForeignPolicy,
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
    let position = book.positions().get(&instrument()).unwrap();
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
        let mut second = tracked(other.clone(), vec![]);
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
        first.side,
        spec().quantity(dec("3")).unwrap(),
        None,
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
        book.positions().get(&instrument()).unwrap().cost_basis().amount(),
        dec("200")
    );
    assert_eq!(
        book.positions()
            .get(&other.instrument)
            .unwrap()
            .cost_basis()
            .amount(),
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
        Book::new(scope(), vec![cash("1"), cash("2")]),
        Err(ApplyError::DuplicateCurrency)
    );
    assert_eq!(
        Book::new(
            scope(),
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
        .reconcile_with(Report::Complete(&report), |e| {
            match e.fill.execution_id.as_str() {
                "excluded" => ForeignPolicy::Excluded,
                "adopted" => ForeignPolicy::PreAdopted,
                "foreign" => ForeignPolicy::Foreign,
                _ => panic!("policy must not receive known execution ids"),
            }
        })
        .unwrap();
    assert!(!result.is_reconciled());
    let Reconciliation::Compared {
        differences,
        foreign_executions,
        excluded,
        pre_adopted,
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
        Snapshot::new(wrong.clone(), vec![], vec![], vec![fill]),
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
            let position = live.positions().get(&instrument()).unwrap();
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
            let position = tracked.positions().get(&instrument());
            prop_assert_eq!(position.map_or(Decimal::ZERO, |p| p.quantity()), total);
            let cash = tracked.cash().first().map_or(Decimal::ZERO, |b| b.amount());
            prop_assert_eq!(cash, -total * Decimal::TEN);
        }
    }
}
