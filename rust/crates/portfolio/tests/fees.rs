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
use ids::{EvidenceId, ExecutionPhase, FeeId, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, MoneyError};
use orders::{Admission, Execution, ExecutionLedger, Fill, FillRefused, Order, PlaceOrder, Scope};
use portfolio::{
    ApplyError, Balance, Book, Capacity, ExecutionConfirmation, ExecutionFee, FeeDisposition, FeeStatus,
    Limits,
};
use proptest::prelude::*;
use rust_decimal::Decimal;

const GRACE: Duration = Duration::from_secs(60);
const LIMITS: Limits = Limits {
    positions: 4,
    lots_per_position: 8,
    currencies: 3,
    accounting_identities: 8,
    waiting_fees: 4,
};

fn dec(value: &str) -> Decimal {
    Decimal::from_str_exact(value).unwrap()
}
fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}
fn eur() -> Currency {
    Currency::new("EUR", 2).unwrap()
}
fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}
fn secs(s: i64) -> Timestamp {
    Timestamp::from_unix_millis(s * 1000)
}
fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        dec("0.01"),
        dec("0.01"),
        Decimal::ZERO,
        usd(),
        PriceSign::Positive,
    )
    .unwrap()
}
fn execution(id: &str, quantity: &str, price: &str) -> Execution {
    Execution {
        scope: scope(),
        instrument: InstrumentId::new("EXAMPLE").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: spec().quantity(dec(quantity)).unwrap(),
            price: spec().price(dec(price)).unwrap(),
            executed_at: secs(0),
        },
        currency: usd(),
    }
}
fn fee_in(id: &str, execution: &str, amount: &str, currency: Currency) -> ExecutionFee {
    ExecutionFee::new(
        scope(),
        FeeId::new(id).unwrap(),
        ExecutionId::new(execution).unwrap(),
        Balance::new(dec(amount), currency),
        secs(0),
        EvidenceId::new(format!("evidence-{id}")).unwrap(),
    )
    .unwrap()
}
fn fee(id: &str, execution: &str, amount: &str) -> ExecutionFee {
    fee_in(id, execution, amount, usd())
}
fn fee_id(id: &str) -> FeeId {
    FeeId::new(id).unwrap()
}

/// A book with the ledger its fills pass through.
#[derive(Debug, Clone, PartialEq)]
struct Tracked {
    book: Book,
    ledger: ExecutionLedger,
}

fn tracked_with(limits: Limits) -> Tracked {
    let mut ledger = ExecutionLedger::new(100, Duration::from_secs(3600)).unwrap();
    ledger.restore(secs(0), []).unwrap();
    Tracked {
        book: Book::new(scope(), limits, vec![Balance::new(dec("1000"), usd())]).unwrap(),
        ledger,
    }
}
fn tracked() -> Tracked {
    tracked_with(LIMITS)
}

impl Tracked {
    fn fill(&mut self, id: &str, quantity: &str, price: &str) -> Result<(), ApplyError> {
        let execution = execution(id, quantity, price);
        let order = PlaceOrder::new(
            CommandId::new("place-1").unwrap(),
            execution.client_order_id,
            scope(),
            InstrumentId::new("EXAMPLE").unwrap(),
            execution.side,
            execution.fill.quantity,
            None,
            PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            1000,
        );
        let Admission::New(new) = self.ledger.admit(execution, secs(0)).unwrap() else {
            panic!("expected a new execution")
        };
        match new.apply(&mut Order::new(&order), &mut self.book) {
            Ok(_) => Ok(()),
            Err(FillRefused::Book(error)) => Err(error),
            Err(FillRefused::Order(reason)) => panic!("the order refused: {reason}"),
        }
    }
    fn confirmation(&self, id: &str) -> Option<ExecutionConfirmation> {
        ExecutionConfirmation::from_ledger(&self.ledger, &scope(), &ExecutionId::new(id).unwrap())
    }
    /// A fee as the engine admits it: with the association the ledger can show.
    fn admit(&mut self, fee: ExecutionFee, now: i64) -> Result<FeeDisposition, ApplyError> {
        let confirmation = self.confirmation(fee.execution().as_str());
        self.book.admit_fee(fee, secs(now), GRACE, confirmation.as_ref())
    }
    fn cash(&self, currency: Currency) -> Decimal {
        self.book
            .cash()
            .iter()
            .find(|b| b.currency() == currency)
            .map_or(Decimal::ZERO, |b| b.amount())
    }
    fn fees(&self, currency: Currency) -> Decimal {
        self.book
            .applied_fees()
            .iter()
            .find(|b| b.currency() == currency)
            .map_or(Decimal::ZERO, |b| b.amount())
    }
    fn waiting(&self, currency: Currency) -> Decimal {
        self.book.waiting_amount(currency).unwrap().amount()
    }
}

/// The identity of the book, for one currency, with all fees applied or waiting.
fn assert_identity(t: &Tracked, opening: &str) {
    let position = t
        .book
        .positions()
        .next()
        .map_or((Decimal::ZERO, Decimal::ZERO), |(_, p)| {
            (p.realized_profit().amount(), p.cost_basis().amount())
        });
    assert_eq!(
        t.cash(usd()) - dec(opening),
        position.0 - position.1 - t.fees(usd())
    );
}

#[test]
fn a_fee_for_a_booked_execution_applies_once_through_the_cash_path() {
    let mut t = tracked();
    t.fill("t1", "2", "100").unwrap();
    let before_position = t.book.positions().next().unwrap().1.clone();
    assert_eq!(t.admit(fee("f1", "t1", "1.50"), 1), Ok(FeeDisposition::Applied));
    assert_eq!(t.cash(usd()), dec("798.50"));
    assert_eq!(t.fees(usd()), dec("1.50"));
    assert_eq!(t.book.fee(&fee_id("f1")).unwrap().1, FeeStatus::Applied);
    assert_identity(&t, "1000");
    // The fill's quantity, lots and gross profit are untouched.
    assert_eq!(t.book.positions().next().unwrap().1, &before_position);
    let applied = t.clone();
    assert_eq!(
        t.admit(fee("f1", "t1", "1.50"), 99),
        Ok(FeeDisposition::Duplicate)
    );
    assert_eq!(t, applied);
}

#[test]
fn a_duplicate_stays_a_duplicate_after_the_ledger_forgets_the_fill() {
    let mut t = tracked();
    t.fill("t1", "1", "10").unwrap();
    t.admit(fee("f1", "t1", "1"), 1).unwrap();
    let before = t.clone();
    // No confirmation is available any more, and the identity is still found first.
    let result = t.book.admit_fee(fee("f1", "t1", "1"), secs(100_000), GRACE, None);
    assert_eq!(result, Ok(FeeDisposition::Duplicate));
    assert_eq!(t, before);
}

#[test]
fn a_fee_before_its_fill_waits_and_booking_applies_it_atomically() {
    let mut t = tracked();
    let waiting = t.admit(fee("f1", "t1", "2"), 10).unwrap();
    assert_eq!(waiting, FeeDisposition::Waiting { deadline: secs(70) });
    assert_eq!(t.cash(usd()), dec("1000"));
    assert_eq!(t.fees(usd()), Decimal::ZERO);
    assert_eq!(t.waiting(usd()), dec("2"));
    assert_eq!(t.book.fee(&fee_id("f1")).unwrap().1, FeeStatus::Waiting);
    let due: Vec<_> = t
        .book
        .waiting_for(&ExecutionId::new("t1").unwrap())
        .map(|f| f.id())
        .collect();
    assert_eq!(due, [fee_id("f1")]);

    t.fill("t1", "1", "100").unwrap();
    assert_eq!(t.cash(usd()), dec("898"));
    assert_eq!(t.fees(usd()), dec("2"));
    assert_eq!(t.waiting(usd()), Decimal::ZERO);
    assert_eq!(t.book.waiting_fees().count(), 0);
    assert_eq!(t.book.next_fee_deadline(), None);
    assert_identity(&t, "1000");

    // Fill first, fee second: the same book.
    let mut other = tracked();
    other.fill("t1", "1", "100").unwrap();
    other.admit(fee("f1", "t1", "2"), 10).unwrap();
    assert_eq!(other, t);
}

#[test]
fn several_fees_for_one_execution_apply_in_fee_id_order_and_only_for_that_execution() {
    let mut t = tracked();
    for (id, exec, amount) in [
        ("f3", "t1", "3"),
        ("f1", "t1", "1"),
        ("f2", "t2", "5"),
        ("f4", "t1", "0"),
    ] {
        assert!(matches!(
            t.admit(fee(id, exec, amount), 0),
            Ok(FeeDisposition::Waiting { .. })
        ));
    }
    let order: Vec<_> = t
        .book
        .waiting_for(&ExecutionId::new("t1").unwrap())
        .map(|f| f.id().as_str().to_owned())
        .collect();
    assert_eq!(order, ["f1", "f3", "f4"]);
    assert_eq!(t.waiting(usd()), dec("9"));
    t.fill("t1", "1", "10").unwrap();
    assert_eq!(t.cash(usd()), dec("986"));
    assert_eq!(t.fees(usd()), dec("4"));
    assert_eq!(t.waiting(usd()), dec("5"));
    assert_eq!(t.book.waiting_fees().count(), 1);
    assert_eq!(t.book.fee_count(), 4);
}

#[test]
fn a_conflicting_redelivery_keeps_the_original_in_every_state() {
    let mut t = tracked();
    t.fill("t1", "1", "10").unwrap();
    t.admit(fee("applied", "t1", "1"), 0).unwrap();
    t.admit(fee("waiting", "t2", "1"), 0).unwrap();
    t.admit(fee("overdue", "t3", "1"), 0).unwrap();
    t.book.expire_fees(secs(60), |_| {});
    // `waiting` was admitted at the same time, so it is overdue too: re-admit a fresh one.
    t.admit(fee("fresh", "t4", "1"), 60).unwrap();
    let before = t.clone();
    for (id, exec) in [
        ("applied", "t1"),
        ("waiting", "t2"),
        ("overdue", "t3"),
        ("fresh", "t4"),
    ] {
        for changed in [
            fee(id, exec, "9"),
            fee(id, "other", "1"),
            fee_in(id, exec, "1", eur()),
        ] {
            assert_eq!(t.admit(changed, 61), Err(ApplyError::AccountingConflict));
            assert_eq!(t, before);
        }
        let mut other_evidence = fee(id, exec, "1");
        other_evidence = ExecutionFee::new(
            scope(),
            other_evidence.id(),
            other_evidence.execution(),
            other_evidence.amount(),
            other_evidence.effective_at(),
            EvidenceId::new("different").unwrap(),
        )
        .unwrap();
        assert_eq!(t.admit(other_evidence, 61), Err(ApplyError::AccountingConflict));
    }
    assert_eq!(t, before);
}

#[test]
fn the_grace_runs_from_first_admission_and_expires_at_equality_once() {
    let mut t = tracked();
    t.admit(fee("f1", "t1", "1"), 10).unwrap();
    // A redelivery, even much later, neither moves the deadline nor adds an entry.
    assert_eq!(t.admit(fee("f1", "t1", "1"), 50), Ok(FeeDisposition::Duplicate));
    assert_eq!(t.book.next_fee_deadline(), Some(secs(70)));
    let mut seen = Vec::new();
    t.book.expire_fees(secs(69), |f| seen.push(f.id()));
    assert!(seen.is_empty());
    assert_eq!(t.book.fee(&fee_id("f1")).unwrap().1, FeeStatus::Waiting);
    t.book.expire_fees(secs(70), |f| seen.push(f.id()));
    assert_eq!(seen, [fee_id("f1")]);
    assert_eq!(t.book.fee(&fee_id("f1")).unwrap().1, FeeStatus::Overdue);
    t.book.expire_fees(secs(500), |f| seen.push(f.id()));
    assert_eq!(seen.len(), 1);
    // The finding is not repeated, the deadline is not re-armed, the amount stays deducted.
    assert_eq!(t.book.next_fee_deadline(), None);
    assert_eq!(t.waiting(usd()), dec("1"));
    let overdue = t.book.waiting_fees().next().unwrap();
    assert_eq!((overdue.admitted_at, overdue.deadline), (secs(10), secs(70)));
    assert_eq!(overdue.status, FeeStatus::Overdue);
}

#[test]
fn overdue_fees_are_visited_by_deadline_then_id_and_a_late_fill_still_applies_them() {
    let mut t = tracked();
    t.admit(fee("b", "t1", "1"), 10).unwrap();
    t.admit(fee("a", "t1", "1"), 20).unwrap();
    t.admit(fee("c", "t1", "1"), 10).unwrap();
    t.admit(fee("z", "t9", "1"), 100).unwrap();
    let mut seen = Vec::new();
    t.book
        .expire_fees(secs(80), |f| seen.push(f.id().as_str().to_owned()));
    assert_eq!(seen, ["b", "c", "a"]);
    assert_eq!(t.book.next_fee_deadline(), Some(secs(160)));
    t.fill("t1", "1", "10").unwrap();
    assert_eq!(t.fees(usd()), dec("3"));
    assert_eq!(t.cash(usd()), dec("987"));
    assert_eq!(t.book.fee(&fee_id("a")).unwrap().1, FeeStatus::Applied);
    assert_eq!(t.waiting(usd()), dec("1"));
}

fn evidence_confirmation(execution: &str) -> ExecutionConfirmation {
    ExecutionConfirmation::from_evidence(
        scope(),
        ExecutionId::new(execution).unwrap(),
        ClientOrderId::new("order-1").unwrap(),
        EvidenceId::new("record-1").unwrap(),
    )
}

#[test]
fn an_admitted_but_unbooked_execution_confirms_nothing() {
    let mut t = tracked();
    let Admission::New(new) = t.ledger.admit(execution("t1", "1", "10"), secs(0)).unwrap() else {
        panic!("expected a new execution")
    };
    drop(new);
    assert!(t.confirmation("t1").is_none());
    t.admit(fee("f1", "t1", "1"), 0).unwrap();
    assert_eq!(t.waiting(usd()), dec("1"));
}

#[test]
fn execution_evidence_beyond_retention_applies_waiting_fees_without_a_fill() {
    let mut t = tracked();
    t.admit(fee("f1", "old", "1"), 0).unwrap();
    t.admit(fee("f2", "old", "2"), 0).unwrap();
    let confirmation = evidence_confirmation("old");
    assert_eq!(t.book.confirm_execution(&confirmation), Ok(2));
    assert_eq!((t.cash(usd()), t.fees(usd())), (dec("997"), dec("3")));
    assert_eq!(t.book.positions().count(), 0);
    assert_eq!(t.book.confirm_execution(&confirmation), Ok(0));
    // A fee that arrives later is applied at once from the same evidence.
    let late = fee("f3", "old", "1");
    assert_eq!(
        t.book.admit_fee(late, secs(5000), GRACE, Some(&confirmation)),
        Ok(FeeDisposition::Applied)
    );
    assert_eq!(t.fees(usd()), dec("4"));
    let foreign = ExecutionConfirmation::from_evidence(
        Scope::new("example-venue", "ACC-0002").unwrap(),
        confirmation.execution(),
        confirmation.order(),
        EvidenceId::new("record-1").unwrap(),
    );
    assert_eq!(t.book.confirm_execution(&foreign), Err(ApplyError::ScopeMismatch));
    let before = t.clone();
    let wrong = evidence_confirmation("new");
    let result = t
        .book
        .admit_fee(fee("f4", "old", "1"), secs(1), GRACE, Some(&wrong));
    assert_eq!(result, Err(ApplyError::AssociationMismatch));
    assert_eq!(t, before);
}

#[test]
fn refused_fees_change_nothing() {
    let mut t = tracked();
    let negative = ExecutionFee::new(
        scope(),
        fee_id("n"),
        ExecutionId::new("t1").unwrap(),
        Balance::new(dec("-1"), usd()),
        secs(0),
        EvidenceId::new("e").unwrap(),
    );
    assert_eq!(negative, Err(ApplyError::InvalidFee));
    let before = t.clone();
    let future = ExecutionFee::new(
        scope(),
        fee_id("future"),
        ExecutionId::new("t1").unwrap(),
        Balance::new(dec("1"), usd()),
        secs(11),
        EvidenceId::new("e").unwrap(),
    )
    .unwrap();
    assert_eq!(t.admit(future, 10), Err(ApplyError::NotEffective));
    let foreign = ExecutionFee::new(
        Scope::new("example-venue", "ACC-0002").unwrap(),
        fee_id("x"),
        ExecutionId::new("t1").unwrap(),
        Balance::new(dec("1"), usd()),
        secs(0),
        EvidenceId::new("e").unwrap(),
    )
    .unwrap();
    assert_eq!(t.admit(foreign, 10), Err(ApplyError::ScopeMismatch));
    // A deadline that cannot be represented.
    let result = t.book.admit_fee(
        fee("f", "t1", "1"),
        Timestamp::from_unix_nanos(i64::MAX - 1),
        Duration::from_secs(9),
        None,
    );
    assert_eq!(result, Err(ApplyError::Arithmetic(MoneyError::Overflow)));
    assert_eq!(t, before);
}

#[test]
fn a_full_table_refuses_a_new_fee_but_never_evicts() {
    let limits = Limits {
        accounting_identities: 3,
        waiting_fees: 2,
        ..LIMITS
    };
    let mut t = tracked_with(limits);
    t.fill("t1", "1", "10").unwrap();
    t.admit(fee("w1", "a", "1"), 0).unwrap();
    t.admit(fee("w2", "b", "1"), 0).unwrap();
    let before = t.clone();
    assert_eq!(
        t.admit(fee("w3", "c", "1"), 0),
        Err(ApplyError::CapacityReached(Capacity::WaitingFees))
    );
    assert_eq!(t, before);
    // An applied fee needs only an identity.
    assert_eq!(t.admit(fee("ok", "t1", "1"), 0), Ok(FeeDisposition::Applied));
    let before = t.clone();
    assert_eq!(
        t.admit(fee("ok2", "t1", "1"), 0),
        Err(ApplyError::CapacityReached(Capacity::AccountingIdentities))
    );
    assert_eq!(t, before);
    // Applying a waiting fee does not free its identity, so an old redelivery stays a duplicate.
    t.fill("a", "1", "1").unwrap();
    assert_eq!(t.admit(fee("w1", "a", "1"), 0), Ok(FeeDisposition::Duplicate));
    assert_eq!(t.book.fee_count(), 3);
    assert_eq!(
        Book::new(
            scope(),
            Limits {
                waiting_fees: 4,
                accounting_identities: 3,
                ..LIMITS
            },
            vec![]
        ),
        Err(ApplyError::WaitingFeesExceedIdentities)
    );
    for limits in [
        Limits {
            accounting_identities: 0,
            ..LIMITS
        },
        Limits {
            waiting_fees: 0,
            ..LIMITS
        },
    ] {
        assert_eq!(Book::new(scope(), limits, vec![]), Err(ApplyError::ZeroCapacity));
    }
}

#[test]
fn a_failed_fill_rolls_back_the_fill_and_the_fees_together() {
    let limits = Limits {
        currencies: 1,
        ..LIMITS
    };
    let mut t = tracked_with(limits);
    t.admit(fee_in("e1", "t1", "1", eur()), 0).unwrap();
    t.admit(fee("u1", "t1", "1"), 0).unwrap();
    let before = t.clone();
    // The waiting EUR fee needs a second currency the book cannot hold.
    assert_eq!(
        t.fill("t1", "1", "10"),
        Err(ApplyError::CapacityReached(Capacity::Currencies))
    );
    assert_eq!(t, before);
    assert!(t.confirmation("t1").is_none());
    // Confirmation by evidence fails the same way, as a whole.
    let confirmation = evidence_confirmation("t1");
    assert_eq!(
        t.book.confirm_execution(&confirmation),
        Err(ApplyError::CapacityReached(Capacity::Currencies))
    );
    assert_eq!(t, before);
}

#[test]
fn totals_are_exact_per_currency_and_scales_may_not_differ() {
    let mut t = tracked();
    t.fill("t1", "1", "10").unwrap();
    t.admit(fee("f1", "t1", "0.001"), 0).unwrap();
    t.admit(fee_in("f2", "t1", "2.5", eur()), 0).unwrap();
    t.admit(fee("f3", "t1", "0.002"), 0).unwrap();
    assert_eq!(t.fees(usd()), dec("0.003"));
    assert_eq!(t.fees(eur()), dec("2.5"));
    assert_eq!(t.cash(eur()), dec("-2.5"));
    assert_eq!(t.cash(usd()), dec("989.997"));
    t.admit(fee("w1", "t2", "1"), 0).unwrap();
    t.admit(fee_in("w2", "t2", "4", eur()), 0).unwrap();
    assert_eq!((t.waiting(usd()), t.waiting(eur())), (dec("1"), dec("4")));
    let finer = Currency::new("USD", 4).unwrap();
    assert!(t.book.waiting_amount(finer).is_err());
    assert_identity(&t, "1000");
}

#[test]
fn copy_and_clone_carry_identities_waiting_entries_and_totals() {
    let mut source = tracked();
    source.fill("t1", "1", "10").unwrap();
    source.admit(fee("a", "t1", "1"), 0).unwrap();
    source.admit(fee("w", "t2", "2"), 5).unwrap();
    source.admit(fee("o", "t3", "3"), 0).unwrap();
    source.book.expire_fees(secs(60), |_| {});
    assert_eq!(source.book, source.book.clone());
    let mut target = tracked();
    target.fill("x", "2", "5").unwrap();
    target.admit(fee("junk", "x", "1"), 0).unwrap();
    target.admit(fee("junk2", "y", "1"), 0).unwrap();
    target.book.copy_from(&source.book);
    assert_eq!(target.book, source.book);
    assert_eq!(target.book.next_fee_deadline(), Some(secs(65)));
    assert_eq!(target.book.fee(&fee_id("o")).unwrap().1, FeeStatus::Overdue);
    // Different waiting state is a different book.
    let mut changed = target.book.clone();
    changed.expire_fees(secs(65), |_| {});
    assert_ne!(changed, source.book);
    // The copy keeps working: the late fill applies the overdue fee.
    target.ledger = source.ledger.clone();
    target.fill("t3", "1", "1").unwrap();
    assert_eq!(target.fees(usd()), dec("4"));
}

#[test]
fn fee_operations_and_copies_do_not_allocate_after_construction() {
    let mut t = tracked_with(Limits {
        currencies: 3,
        ..LIMITS
    });
    let mut other = t.book.clone();
    let fills = [execution("t1", "1", "10"), execution("t2", "1", "10")];
    let place = |e: &Execution| {
        PlaceOrder::new(
            CommandId::new("place-1").unwrap(),
            e.client_order_id,
            scope(),
            InstrumentId::new("EXAMPLE").unwrap(),
            e.side,
            e.fill.quantity,
            None,
            PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            1000,
        )
    };
    let places = [place(&fills[0]), place(&fills[1])];
    let orders = [Order::new(&places[0]), Order::new(&places[1])];
    let inputs = [
        fee("f1", "t1", "1"),
        fee_in("f2", "t1", "1", eur()),
        fee("f3", "t2", "1"),
        fee("f4", "t3", "1"),
    ];
    let late = fee("f5", "t2", "1");
    let [first, second] = fills;
    let [mut order_1, mut order_2] = orders;
    let scope = scope();
    let t2 = ExecutionId::new("t2").unwrap();
    let allocated = allocation_counter::measure(|| {
        let book = &mut t.book;
        for input in inputs {
            book.admit_fee(input, secs(0), GRACE, None).unwrap();
        }
        assert_eq!(
            book.admit_fee(inputs[0], secs(1), GRACE, None),
            Ok(FeeDisposition::Duplicate)
        );
        let _ = book.waiting_amount(usd()).unwrap();
        book.expire_fees(secs(60), |_| {});
        // Booking applies the waiting fees with the fill, in one step.
        let Admission::New(new) = t.ledger.admit(first, secs(0)).unwrap() else {
            panic!("expected a new execution")
        };
        assert!(new.apply(&mut order_1, book).is_ok());
        let Admission::New(new) = t.ledger.admit(second, secs(0)).unwrap() else {
            panic!("expected a new execution")
        };
        assert!(new.apply(&mut order_2, book).is_ok());
        let confirmation = ExecutionConfirmation::from_ledger(&t.ledger, &scope, &t2).unwrap();
        assert_eq!(book.confirm_execution(&confirmation), Ok(0));
        other.copy_from(book);
        book.admit_fee(late, secs(60), GRACE, Some(&confirmation))
            .unwrap();
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(other.fee_count(), 4);
    assert_eq!(t.fees(usd()), dec("3"));
}

#[test]
fn fee_values_are_small_and_plain() {
    assert_eq!(size_of::<ExecutionConfirmation>(), SIZE_CONFIRMATION);
    assert_eq!(size_of::<ExecutionFee>(), SIZE_FEE);
    fn copyable<T: Copy + Send + Sync>() {}
    copyable::<ExecutionFee>();
    copyable::<ExecutionConfirmation>();
}
const SIZE_CONFIRMATION: usize = 234;
const SIZE_FEE: usize = 304;

proptest! {
    /// Any delivery order of the same fills and fees ends in the same book.
    #[test]
    fn delivery_order_does_not_change_the_final_book(
        order in Just((0..6usize).collect::<Vec<_>>()).prop_shuffle(),
    ) {
        // 0..2 are fills t0..t2; 3..5 are fees, one for each fill, with distinct ids.
        let run = |sequence: &[usize]| {
            let mut t = tracked();
            for &step in sequence {
                if step < 3 {
                    t.fill(&format!("t{step}"), "1", "10").unwrap();
                } else {
                    let n = step - 3;
                    t.admit(fee(&format!("f{n}"), &format!("t{n}"), &format!("{}", n + 1)), 0).unwrap();
                }
            }
            t
        };
        let reference = run(&[0, 1, 2, 3, 4, 5]);
        let shuffled = run(&order);
        prop_assert_eq!(&shuffled, &reference);
        prop_assert_eq!(shuffled.fees(usd()), Decimal::from(6));
        prop_assert_eq!(shuffled.book.waiting_fees().count(), 0);
        assert_identity(&shuffled, "1000");
    }
}
