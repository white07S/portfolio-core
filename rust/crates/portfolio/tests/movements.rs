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
use ids::{EvidenceId, FeeId, MovementId};
use money::{Currency, MoneyError};
use orders::Scope;
use portfolio::{
    ApplyError, Balance, Book, Capacity, CashMovement, ExecutionFee, Limits, MovementDisposition,
    MovementKind, MovementTotals,
};
use proptest::prelude::*;
use rust_decimal::Decimal;

use MovementKind::{Charge, Deposit, Dividend, Interest, Withdrawal};

const LIMITS: Limits = Limits {
    positions: 2,
    lots_per_position: 4,
    currencies: 2,
    accounting_identities: 6,
    waiting_fees: 2,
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
fn book() -> Book {
    Book::new(scope(), LIMITS, vec![Balance::new(dec("1000"), usd())]).unwrap()
}
fn movement_in(
    id: &str,
    kind: MovementKind,
    amount: &str,
    currency: Currency,
) -> Result<CashMovement, ApplyError> {
    CashMovement::new(
        scope(),
        MovementId::new(id).unwrap(),
        kind,
        Balance::new(dec(amount), currency),
        secs(0),
        EvidenceId::new(format!("evidence-{id}")).unwrap(),
    )
}
fn movement(id: &str, kind: MovementKind, amount: &str) -> CashMovement {
    movement_in(id, kind, amount, usd()).unwrap()
}
fn cash(book: &Book, currency: Currency) -> Decimal {
    book.cash()
        .iter()
        .find(|b| b.currency() == currency)
        .map_or(Decimal::ZERO, |b| b.amount())
}
fn totals(book: &Book, currency: Currency) -> MovementTotals {
    *book
        .movement_totals()
        .iter()
        .find(|t| t.currency() == currency)
        .expect("totals for the currency")
}

#[test]
fn every_kind_has_one_allowed_sign() {
    let accepted = [
        (Deposit, "5"),
        (Withdrawal, "-5"),
        (Interest, "5"),
        (Interest, "-5"),
        (Dividend, "5"),
        (Charge, "-5"),
    ];
    for (kind, amount) in accepted {
        assert!(movement_in("m", kind, amount, usd()).is_ok(), "{kind:?} {amount}");
    }
    let refused = [
        (Deposit, "-5"),
        (Withdrawal, "5"),
        (Dividend, "-5"),
        (Charge, "5"),
        (Deposit, "0"),
        (Withdrawal, "0"),
        (Interest, "0"),
        (Dividend, "0"),
        (Charge, "0"),
    ];
    for (kind, amount) in refused {
        assert_eq!(
            movement_in("m", kind, amount, usd()),
            Err(ApplyError::InvalidCashMovement),
            "{kind:?} {amount}"
        );
    }
}

#[test]
fn each_kind_posts_cash_and_its_own_category_total() {
    let mut b = book();
    for (id, kind, amount) in [
        ("m1", Deposit, "100.50"),
        ("m2", Withdrawal, "-30.25"),
        ("m3", Interest, "2"),
        ("m4", Interest, "-0.50"),
        ("m5", Dividend, "7"),
        ("m6", Charge, "-4"),
    ] {
        assert_eq!(
            b.admit_movement(movement(id, kind, amount), secs(1)),
            Ok(MovementDisposition::Applied)
        );
    }
    let t = totals(&b, usd());
    assert_eq!(t.deposits(), dec("100.50"));
    assert_eq!(t.withdrawals(), dec("30.25"));
    assert_eq!(t.interest(), dec("1.50"));
    assert_eq!(t.dividends(), dec("7"));
    assert_eq!(t.charges(), dec("4"));
    assert_eq!(t.net().unwrap(), dec("74.75"));
    assert_eq!(cash(&b, usd()), dec("1074.75"));
    assert_eq!(b.movement_count(), 6);
    assert_eq!(
        b.movement(&MovementId::new("m2").unwrap()).unwrap().kind(),
        Withdrawal
    );
    // Movements are not fees, and leave positions alone.
    assert!(b.applied_fees().is_empty());
    assert_eq!(b.positions().count(), 0);
}

#[test]
fn a_withdrawal_may_make_cash_negative() {
    let mut b = book();
    b.admit_movement(movement("m1", Withdrawal, "-1500"), secs(0))
        .unwrap();
    assert_eq!(cash(&b, usd()), dec("-500"));
}

#[test]
fn a_duplicate_changes_nothing_and_a_conflict_keeps_the_original() {
    let mut b = book();
    let deposit = movement("m1", Deposit, "10");
    b.admit_movement(deposit, secs(0)).unwrap();
    let applied = b.clone();
    assert_eq!(
        b.admit_movement(deposit, secs(99)),
        Ok(MovementDisposition::Duplicate)
    );
    assert_eq!(b, applied);
    for other in [
        movement("m1", Withdrawal, "-10"),
        movement("m1", Deposit, "11"),
        movement_in("m1", Deposit, "10", eur()).unwrap(),
        CashMovement::new(
            scope(),
            MovementId::new("m1").unwrap(),
            Deposit,
            Balance::new(dec("10"), usd()),
            secs(0),
            EvidenceId::new("other").unwrap(),
        )
        .unwrap(),
    ] {
        assert_eq!(
            b.admit_movement(other, secs(1)),
            Err(ApplyError::AccountingConflict)
        );
        assert_eq!(b, applied);
    }
}

#[test]
fn a_fee_and_a_movement_with_one_id_are_separate_identities() {
    let mut b = book();
    b.admit_movement(movement("x", Charge, "-1"), secs(0)).unwrap();
    let fee = ExecutionFee::new(
        scope(),
        FeeId::new("x").unwrap(),
        ids::ExecutionId::new("t1").unwrap(),
        Balance::new(dec("2"), usd()),
        secs(0),
        EvidenceId::new("e").unwrap(),
    )
    .unwrap();
    assert!(b.admit_fee(fee, secs(0), Duration::from_secs(60), None).is_ok());
    assert_eq!(b.fee_count(), 1);
    assert_eq!(b.movement_count(), 1);
}

#[test]
fn refused_movements_change_nothing() {
    let mut b = book();
    b.admit_movement(movement("m0", Deposit, "1"), secs(0)).unwrap();
    let before = b.clone();
    let foreign = CashMovement::new(
        Scope::new("example-venue", "ACC-0002").unwrap(),
        MovementId::new("m1").unwrap(),
        Deposit,
        Balance::new(dec("1"), usd()),
        secs(0),
        EvidenceId::new("e").unwrap(),
    )
    .unwrap();
    assert_eq!(b.admit_movement(foreign, secs(0)), Err(ApplyError::ScopeMismatch));
    assert_eq!(
        b.admit_movement(movement("m1", Deposit, "1"), secs(-1)),
        Err(ApplyError::NotEffective)
    );
    // The same currency at another scale.
    let scaled = Currency::new("USD", 3).unwrap();
    assert!(matches!(
        b.admit_movement(movement_in("m2", Deposit, "1", scaled).unwrap(), secs(0)),
        Err(ApplyError::Arithmetic(MoneyError::CurrencyMismatch { .. }))
    ));
    // Cash would overflow.
    let huge = movement_in("m3", Deposit, "79228162514264337593543950335", usd()).unwrap();
    assert!(matches!(
        b.admit_movement(huge, secs(0)),
        Err(ApplyError::Arithmetic(MoneyError::Overflow))
    ));
    assert_eq!(b, before);
}

#[test]
fn a_new_currency_beyond_the_limit_changes_nothing() {
    let mut b = Book::new(scope(), LIMITS, vec![]).unwrap();
    b.admit_movement(movement("m1", Deposit, "1"), secs(0)).unwrap();
    b.admit_movement(movement_in("m2", Deposit, "1", eur()).unwrap(), secs(0))
        .unwrap();
    let before = b.clone();
    let gbp = Currency::new("GBP", 2).unwrap();
    assert_eq!(
        b.admit_movement(movement_in("m3", Deposit, "1", gbp).unwrap(), secs(0)),
        Err(ApplyError::CapacityReached(Capacity::Currencies))
    );
    assert_eq!(b, before);
}

#[test]
fn fees_and_movements_share_the_identity_table_and_nothing_is_evicted() {
    let mut b = book();
    for n in 0..5 {
        b.admit_movement(movement(&format!("m{n}"), Deposit, "1"), secs(0))
            .unwrap();
    }
    let fee = |id: &str| {
        ExecutionFee::new(
            scope(),
            FeeId::new(id).unwrap(),
            ids::ExecutionId::new("t1").unwrap(),
            Balance::new(dec("1"), usd()),
            secs(0),
            EvidenceId::new("e").unwrap(),
        )
        .unwrap()
    };
    assert!(
        b.admit_fee(fee("f1"), secs(0), Duration::from_secs(60), None)
            .is_ok()
    );
    let full = b.clone();
    assert_eq!(
        b.admit_movement(movement("m9", Deposit, "1"), secs(0)),
        Err(ApplyError::CapacityReached(Capacity::AccountingIdentities))
    );
    assert_eq!(
        b.admit_fee(fee("f2"), secs(0), Duration::from_secs(60), None),
        Err(ApplyError::CapacityReached(Capacity::AccountingIdentities))
    );
    // Redeliveries still resolve against the full table.
    assert_eq!(
        b.admit_movement(movement("m0", Deposit, "1"), secs(0)),
        Ok(MovementDisposition::Duplicate)
    );
    assert_eq!(b, full);
}

#[test]
fn totals_are_exact_per_currency() {
    let mut b = book();
    for _ in 0..1 {
        b.admit_movement(movement("m1", Deposit, "0.1"), secs(0)).unwrap();
        b.admit_movement(movement("m2", Deposit, "0.2"), secs(0)).unwrap();
        b.admit_movement(movement_in("m3", Withdrawal, "-3", eur()).unwrap(), secs(0))
            .unwrap();
    }
    assert_eq!(totals(&b, usd()).deposits(), dec("0.3"));
    assert_eq!(totals(&b, eur()).withdrawals(), dec("3"));
    assert_eq!(cash(&b, usd()), dec("1000.3"));
    assert_eq!(cash(&b, eur()), dec("-3"));
}

#[test]
fn the_cash_identity_closes_with_fees_and_movements() {
    let mut b = book();
    b.admit_movement(movement("m1", Deposit, "200"), secs(0)).unwrap();
    b.admit_movement(movement("m2", Charge, "-5"), secs(0)).unwrap();
    // Without fills the realized profit and cost basis are zero.
    let net = totals(&b, usd()).net().unwrap();
    assert_eq!(cash(&b, usd()) - dec("1000"), net);
    assert_eq!(net, dec("195"));
}

#[test]
fn the_net_survives_partial_sums_beyond_the_decimal_range() {
    let max = Decimal::MAX.to_string();
    let mut b = book();
    for (id, kind, amount) in [
        ("m1", Deposit, max.clone()),
        ("m2", Withdrawal, format!("-{max}")),
        ("m3", Interest, "1".to_string()),
    ] {
        b.admit_movement(movement_in(id, kind, &amount, eur()).unwrap(), secs(0))
            .unwrap();
    }
    assert_eq!(cash(&b, eur()), dec("1"));
    assert_eq!(totals(&b, eur()).net().unwrap(), dec("1"));
}

#[test]
fn replaying_the_history_in_any_order_and_copying_give_one_book() {
    let history = [
        movement("m1", Deposit, "10"),
        movement("m2", Withdrawal, "-3"),
        movement("m3", Interest, "-1"),
        movement("m4", Dividend, "2"),
    ];
    let mut live = book();
    for m in history {
        live.admit_movement(m, secs(0)).unwrap();
    }
    let mut replayed = book();
    for m in history.iter().rev().chain(history.iter()) {
        let _ = replayed.admit_movement(*m, secs(5));
    }
    assert_eq!(replayed, live);
    let mut copy = book();
    copy.copy_from(&live);
    assert_eq!(copy, live);
    assert_eq!(live.clone(), live);
}

#[test]
fn movement_operations_and_copies_do_not_allocate_after_construction() {
    let mut b = book();
    let mut other = b.clone();
    let inputs = [
        movement("m1", Deposit, "10"),
        movement("m2", Withdrawal, "-3"),
        movement_in("m3", Interest, "1", eur()).unwrap(),
    ];
    let gbp_deposit = movement_in("m4", Deposit, "1", Currency::new("GBP", 2).unwrap()).unwrap();
    let allocated = allocation_counter::measure(|| {
        for m in inputs {
            b.admit_movement(m, secs(0)).unwrap();
        }
        assert_eq!(
            b.admit_movement(inputs[0], secs(1)),
            Ok(MovementDisposition::Duplicate)
        );
        assert!(b.admit_movement(gbp_deposit, secs(0)).is_err());
        other.copy_from(&b);
        let _ = totals(&b, usd()).net();
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!(other.movement_count(), 3);
}

#[test]
fn movement_values_are_small_and_plain() {
    assert_eq!(size_of::<CashMovement>(), SIZE_MOVEMENT);
    assert_eq!(size_of::<MovementTotals>(), SIZE_TOTALS);
    fn copyable<T: Copy + Send + Sync>() {}
    copyable::<CashMovement>();
    copyable::<MovementTotals>();
}
const SIZE_MOVEMENT: usize = 240;
const SIZE_TOTALS: usize = 96;

proptest! {
    /// Any delivery order, with repeats, ends in the same book, and cash follows the net total.
    #[test]
    fn delivery_order_does_not_change_the_final_book(
        order in Just((0..4usize).collect::<Vec<_>>()).prop_shuffle(),
        repeat in 0..4usize,
    ) {
        let inputs = [
            movement("m0", Deposit, "10"),
            movement("m1", Withdrawal, "-3.5"),
            movement("m2", Interest, "-0.25"),
            movement("m3", Charge, "-1"),
        ];
        let mut reference = book();
        for m in inputs {
            reference.admit_movement(m, secs(0)).unwrap();
        }
        let mut shuffled = book();
        for &i in &order {
            shuffled.admit_movement(inputs[i], secs(0)).unwrap();
        }
        shuffled.admit_movement(inputs[repeat], secs(0)).unwrap();
        prop_assert_eq!(&shuffled, &reference);
        prop_assert_eq!(cash(&shuffled, usd()) - dec("1000"), totals(&shuffled, usd()).net().unwrap());
    }
}
