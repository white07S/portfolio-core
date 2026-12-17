#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests assert failures"
)]

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{EvidenceId, ExecutionPhase, InstrumentId, PhaseId, SessionId, StrategyTag};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Price};
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use portfolio::{
    AdoptedLot, Adoption, AdoptionDisposition, ApplyError, Balance, Book, Capacity, Limits, MAX_ADOPTED_LOTS,
    RestoredAccounting, RestoredPosition,
};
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
/// Lots of one whole unit.
fn spec() -> InstrumentSpec {
    InstrumentSpec::new(dec("0.01"), dec("1"), Decimal::ZERO, usd(), PriceSign::Any).unwrap()
}
const LIMITS: Limits = Limits {
    positions: 2,
    lots_per_position: 3,
    currencies: 2,
    accounting_identities: 4,
    waiting_fees: 2,
};
fn book() -> Book {
    Book::new(scope(), LIMITS, vec![Balance::new(dec("1000"), usd())]).unwrap()
}
fn lot(quantity: &str, cost: &str) -> AdoptedLot {
    AdoptedLot {
        quantity: dec(quantity),
        cost: Price::from_decimal(dec(cost)).unwrap(),
        opened_at: None,
    }
}
/// Books a fill of one whole-unit lot size through the ledger and an order, as a node does.
fn fill(
    book: &mut Book,
    ledger: &mut ExecutionLedger,
    id: &str,
    side: OrderSide,
    quantity: &str,
    price: &str,
) {
    let execution = Execution {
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
    };
    let mut order = Order::new(&PlaceOrder::new(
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
    ));
    let Admission::New(new) = ledger.admit(execution, Timestamp::from_unix_nanos(0)).unwrap() else {
        panic!("expected a new execution")
    };
    new.apply(&mut order, book).unwrap();
}
fn ledger() -> ExecutionLedger {
    let mut ledger = ExecutionLedger::new(100, Duration::from_secs(60)).unwrap();
    ledger.restore(Timestamp::from_unix_nanos(0), []).unwrap();
    ledger
}
fn adoption(evidence: &str, lots: &[AdoptedLot]) -> Adoption {
    owned(evidence, None, lots)
}
fn owned(evidence: &str, owner: Option<StrategyTag>, lots: &[AdoptedLot]) -> Adoption {
    Adoption::new(
        scope(),
        instrument(),
        EvidenceId::new(evidence).unwrap(),
        owner,
        lots,
    )
    .unwrap()
}

#[test]
fn adoption_equality_distinguishes_an_unknown_opening_time_from_epoch_zero() {
    let unknown = adoption("holding-1", &[lot("1", "10")]);
    let epoch = AdoptedLot {
        opened_at: Some(Timestamp::from_unix_nanos(0)),
        ..lot("1", "10")
    };
    assert_ne!(unknown, adoption("holding-1", &[epoch]));
    assert_eq!(unknown, adoption("holding-1", &[lot("1", "10")]));
}

#[test]
fn a_long_adoption_sets_the_lots_and_the_basis_and_nothing_else() {
    let mut book = book();
    let held = adoption("holding-1", &[lot("10", "5.50"), lot("5", "6")]);
    assert_eq!(book.adopt(&held, &spec()), Ok(AdoptionDisposition::Applied));
    let position = book.position(&instrument()).unwrap();
    assert_eq!(position.quantity(), dec("15"));
    assert_eq!(position.cost_basis().amount(), dec("85"));
    assert_eq!(position.realized_profit().amount(), Decimal::ZERO);
    assert_eq!(
        position.lots().map(|(quantity, ..)| quantity).collect::<Vec<_>>(),
        [dec("10"), dec("5")]
    );
    assert_eq!(book.cash(), [Balance::new(dec("1000"), usd())]);
    assert_eq!(book.adoptions().len(), 1);
}

#[test]
fn a_short_adoption_has_a_negative_quantity_and_basis() {
    let mut book = book();
    book.adopt(&adoption("holding-1", &[lot("-4", "10")]), &spec())
        .unwrap();
    let position = book.position(&instrument()).unwrap();
    assert_eq!(position.quantity(), dec("-4"));
    assert_eq!(position.cost_basis().amount(), dec("-40"));
    assert_eq!(position.lots().next().unwrap().0, dec("4"));
}

#[test]
fn adopting_makes_the_cash_balance_of_the_settlement_currency_when_there_is_none() {
    let mut book = Book::new(scope(), LIMITS, Vec::new()).unwrap();
    book.adopt(&adoption("holding-1", &[lot("1", "10")]), &spec())
        .unwrap();
    assert_eq!(book.cash(), [Balance::new(Decimal::ZERO, usd())]);
}

#[test]
fn invalid_lots_are_refused_and_change_nothing() {
    for lots in [
        vec![lot("0", "5")],
        // Mixed signs.
        vec![lot("2", "5"), lot("-1", "5")],
        // Off the lot grid, long and short.
        vec![lot("1.5", "5")],
        vec![lot("-0.5", "5")],
        vec![lot("2", "5"), lot("0.5", "5")],
    ] {
        let mut book = book();
        let before = book.clone();
        assert_eq!(
            book.adopt(&adoption("holding-1", &lots), &spec()),
            Err(ApplyError::InvalidAdoption),
            "{lots:?}"
        );
        assert_eq!(book, before);
    }
}

#[test]
fn another_book_scope_is_refused() {
    let other = Scope::new("example-venue", "ACC-0002").unwrap();
    let id = EvidenceId::new("holding-1").unwrap();
    let elsewhere = Adoption::new(other, instrument(), id, None, &[lot("1", "5")]).unwrap();
    assert_eq!(book().adopt(&elsewhere, &spec()), Err(ApplyError::ScopeMismatch));
}

#[test]
fn an_adoption_has_one_to_seven_lots_and_equality_looks_at_them_alone() {
    let id = EvidenceId::new("holding-1").unwrap();
    assert_eq!(
        Adoption::new(scope(), instrument(), id, None, &[]),
        Err(ApplyError::InvalidAdoption)
    );
    let eight = [lot("1", "5"); MAX_ADOPTED_LOTS + 1];
    assert_eq!(
        Adoption::new(scope(), instrument(), id, None, &eight),
        Err(ApplyError::InvalidAdoption)
    );
    let seven = Adoption::new(scope(), instrument(), id, None, &eight[..MAX_ADOPTED_LOTS]).unwrap();
    assert_eq!(seven.lots().len(), MAX_ADOPTED_LOTS);
    let few = owned("holding-1", None, &[lot("1", "5"), lot("2", "6")]);
    assert_eq!(few.lots().collect::<Vec<_>>(), [lot("1", "5"), lot("2", "6")]);
    assert_ne!(few, owned("holding-1", None, &[lot("1", "5")]));
}

#[test]
fn more_lots_than_the_limit_are_refused_with_the_capacity_code() {
    let mut book = book();
    let before = book.clone();
    let lots = [lot("1", "5"), lot("1", "5"), lot("1", "5"), lot("1", "5")];
    assert_eq!(
        book.adopt(&adoption("holding-1", &lots), &spec()),
        Err(ApplyError::CapacityReached(Capacity::Lots))
    );
    assert_eq!(book, before);
    let lots = [lot("1", "5"), lot("1", "5"), lot("1", "5")];
    assert!(book.adopt(&adoption("holding-1", &lots), &spec()).is_ok());
}

#[test]
fn an_adoption_keeps_its_quantities_in_normal_form() {
    // Exact arithmetic depends on the scale, and the journal writes the normal form: a replay
    // must see the quantity the live turn saw.
    let written = lot("5.000000000000000000000000", "5");
    let held = adoption("holding-1", &[written]);
    assert_eq!(held.lots().next().unwrap().quantity.scale(), 0);
    assert_eq!(held, adoption("holding-1", &[lot("5", "5")]));
    let mut book = book();
    assert_eq!(book.adopt(&held, &spec()), Ok(AdoptionDisposition::Applied));
    assert_eq!(book.position(&instrument()).unwrap().quantity(), dec("5"));
}

#[test]
fn a_further_adoption_appends_its_lots_after_those_adopted() {
    let mut book = book();
    let first = adoption("holding-1", &[lot("2", "5"), lot("1", "6")]);
    let second = adoption("holding-2", &[lot("3", "7")]);
    assert_eq!(book.adopt(&first, &spec()), Ok(AdoptionDisposition::Applied));
    assert_eq!(book.adopt(&second, &spec()), Ok(AdoptionDisposition::Applied));
    let position = book.position(&instrument()).unwrap();
    assert_eq!(position.quantity(), dec("6"));
    assert_eq!(position.cost_basis().amount(), dec("37"));
    assert_eq!(position.realized_profit().amount(), Decimal::ZERO);
    assert_eq!(
        position.lots().map(|(quantity, ..)| quantity).collect::<Vec<_>>(),
        [dec("2"), dec("1"), dec("3")]
    );
    let records = book.adoptions();
    assert_eq!((records[0].first, records[0].count), (0, 2));
    assert_eq!((records[1].first, records[1].count), (2, 1));
    assert_eq!(book.cash(), [Balance::new(dec("1000"), usd())]);
}

#[test]
fn a_redelivery_is_a_duplicate_also_after_a_later_adoption_of_the_instrument() {
    let mut book = book();
    let first = adoption("holding-1", &[lot("2", "5")]);
    book.adopt(&first, &spec()).unwrap();
    book.adopt(&adoption("holding-2", &[lot("3", "7")]), &spec())
        .unwrap();
    let before = book.clone();
    assert_eq!(book.adopt(&first, &spec()), Ok(AdoptionDisposition::Duplicate));
    assert_eq!(
        book.adopt(&adoption("holding-1", &[lot("2", "6")]), &spec()),
        Err(ApplyError::AccountingConflict)
    );
    assert_eq!(
        book.adopt(&adoption("holding-1", &[lot("2", "5"), lot("3", "7")]), &spec()),
        Err(ApplyError::AccountingConflict)
    );
    assert_eq!(book, before);
}

#[test]
fn all_adoptions_of_an_instrument_have_one_sign_and_one_owner_within_the_lot_limit() {
    let mut book = book();
    let owner = Some(StrategyTag(3));
    book.adopt(&owned("holding-1", owner, &[lot("2", "5")]), &spec())
        .unwrap();
    let before = book.clone();
    for other in [
        owned("holding-2", owner, &[lot("-1", "5")]),
        owned("holding-3", None, &[lot("1", "5")]),
        owned("holding-4", Some(StrategyTag(4)), &[lot("1", "5")]),
    ] {
        assert_eq!(book.adopt(&other, &spec()), Err(ApplyError::InvalidAdoption));
    }
    // One lot is held and three are allowed: three more do not fit.
    let too_many = owned("holding-5", owner, &[lot("1", "5"), lot("1", "5"), lot("1", "5")]);
    assert_eq!(
        book.adopt(&too_many, &spec()),
        Err(ApplyError::CapacityReached(Capacity::Lots))
    );
    assert_eq!(book, before);
    book.adopt(&owned("holding-6", owner, &[lot("1", "5")]), &spec())
        .unwrap();
    assert_eq!(book.position(&instrument()).unwrap().open_lots(), 2);
}

#[test]
fn a_position_that_adoptions_did_not_make_is_held() {
    // Opened by a fill.
    let (mut book, mut ledger) = (book(), ledger());
    fill(&mut book, &mut ledger, "1", OrderSide::Buy, "2", "10");
    let before = book.clone();
    assert_eq!(
        book.adopt(&adoption("holding-1", &[lot("1", "5")]), &spec()),
        Err(ApplyError::PositionHeld)
    );
    assert_eq!(book, before);

    // Opened and closed again: flat, but the entry is still there.
    fill(&mut book, &mut ledger, "2", OrderSide::Sell, "2", "10");
    assert_eq!(book.position(&instrument()).unwrap().quantity(), Decimal::ZERO);
    assert_eq!(
        book.adopt(&adoption("holding-1", &[lot("1", "5")]), &spec()),
        Err(ApplyError::PositionHeld)
    );

    // Adopted, then changed by a fill: a further adoption is refused too.
    let (mut book, mut ledger) = (self::book(), self::ledger());
    book.adopt(&adoption("holding-1", &[lot("2", "5")]), &spec())
        .unwrap();
    fill(&mut book, &mut ledger, "1", OrderSide::Sell, "2", "5");
    assert_eq!(
        book.adopt(&adoption("holding-2", &[lot("1", "5")]), &spec()),
        Err(ApplyError::PositionHeld)
    );

    // A sale at exactly the cost realizes nothing and leaves the lots as adopted, but a fill
    // has been booked: a further adoption is refused.
    let (mut book, mut ledger) = (self::book(), self::ledger());
    book.adopt(&adoption("holding-1", &[lot("2", "5")]), &spec())
        .unwrap();
    fill(&mut book, &mut ledger, "1", OrderSide::Sell, "1", "5");
    assert_eq!(
        book.position(&instrument()).unwrap().realized_profit().amount(),
        Decimal::ZERO
    );
    let before = book.clone();
    assert_eq!(
        book.adopt(&adoption("holding-2", &[lot("1", "5")]), &spec()),
        Err(ApplyError::PositionHeld)
    );
    assert_eq!(book, before);

    // A sale at cost of all the lots, then a purchase: the one open lot is the fill's.
    let (mut book, mut ledger) = (self::book(), self::ledger());
    book.adopt(&adoption("holding-1", &[lot("2", "5")]), &spec())
        .unwrap();
    fill(&mut book, &mut ledger, "1", OrderSide::Sell, "2", "5");
    fill(&mut book, &mut ledger, "2", OrderSide::Buy, "1", "9");
    assert_eq!(
        book.adopt(&adoption("holding-2", &[lot("1", "5")]), &spec()),
        Err(ApplyError::PositionHeld)
    );
}

#[test]
fn an_identical_redelivery_is_a_duplicate_and_another_content_a_conflict() {
    let mut book = book();
    let held = adoption("holding-1", &[lot("2", "5"), lot("1", "6")]);
    book.adopt(&held, &spec()).unwrap();
    let before = book.clone();
    assert_eq!(book.adopt(&held, &spec()), Ok(AdoptionDisposition::Duplicate));
    for other in [
        adoption("holding-1", &[lot("2", "5"), lot("1", "7")]),
        adoption("holding-1", &[lot("3", "5")]),
        owned("holding-1", Some(StrategyTag(1)), &[lot("2", "5"), lot("1", "6")]),
    ] {
        assert_eq!(book.adopt(&other, &spec()), Err(ApplyError::AccountingConflict));
    }
    assert_eq!(book, before);
}

#[test]
fn a_sale_takes_the_oldest_adopted_lot_first_and_realizes_against_its_cost() {
    let (mut book, mut ledger) = (book(), ledger());
    book.adopt(&adoption("holding-1", &[lot("2", "5"), lot("2", "7")]), &spec())
        .unwrap();
    book.adopt(&adoption("holding-2", &[lot("1", "9")]), &spec())
        .unwrap();
    fill(&mut book, &mut ledger, "1", OrderSide::Sell, "3", "8");
    let position = book.position(&instrument()).unwrap();
    // 2 at 5 and 1 at 7 are closed: proceeds 24 against cost 17.
    assert_eq!(position.realized_profit().amount(), dec("7"));
    assert_eq!(position.quantity(), dec("2"));
    assert_eq!(position.cost_basis().amount(), dec("16"));
    assert_eq!(
        position.lots().map(|(quantity, ..)| quantity).collect::<Vec<_>>(),
        [dec("1"), dec("1")]
    );
    assert_eq!(book.cash(), [Balance::new(dec("1024"), usd())]);
}

#[test]
fn a_short_adopted_position_is_covered_by_a_purchase() {
    let (mut book, mut ledger) = (book(), ledger());
    book.adopt(
        &adoption("holding-1", &[lot("-2", "10"), lot("-2", "12")]),
        &spec(),
    )
    .unwrap();
    assert_eq!(
        book.position(&instrument()).unwrap().cost_basis().amount(),
        dec("-44")
    );
    fill(&mut book, &mut ledger, "1", OrderSide::Buy, "3", "9");
    let position = book.position(&instrument()).unwrap();
    // Covers 2 at 10 and 1 at 12: cost 27 against proceeds 32.
    assert_eq!(position.realized_profit().amount(), dec("5"));
    assert_eq!(position.quantity(), dec("-1"));
    assert_eq!(position.cost_basis().amount(), dec("-12"));
}

#[test]
fn negative_prices_hold_for_adopted_lots() {
    let (mut book, mut ledger) = (book(), ledger());
    book.adopt(&adoption("holding-1", &[lot("2", "-3")]), &spec())
        .unwrap();
    assert_eq!(
        book.position(&instrument()).unwrap().cost_basis().amount(),
        dec("-6")
    );
    fill(&mut book, &mut ledger, "1", OrderSide::Sell, "1", "-5");
    let position = book.position(&instrument()).unwrap();
    // Sold at -5 what cost -3: a loss of 2.
    assert_eq!(position.realized_profit().amount(), dec("-2"));
    assert_eq!(position.cost_basis().amount(), dec("-3"));
    assert_eq!(book.cash(), [Balance::new(dec("995"), usd())]);
}

#[test]
fn an_adopted_book_restores_from_its_saved_form() {
    let mut book = book();
    let timed = |nanos| AdoptedLot {
        opened_at: Some(Timestamp::from_unix_nanos(nanos)),
        ..lot("1", "6")
    };
    let holding = |second| owned("holding-1", Some(StrategyTag(7)), &[lot("2", "5"), second]);
    let held = holding(timed(0));
    book.adopt(&held, &spec()).unwrap();
    let position = book.position(&instrument()).unwrap();
    let mut restored = Book::new(scope(), LIMITS, Vec::new()).unwrap();
    restored
        .restore(
            book.cash().iter().copied(),
            [RestoredPosition {
                instrument: instrument(),
                quantity: position.quantity(),
                realized: position.realized_profit(),
                filled: position.filled(),
                lots: position.lots(),
            }],
            RestoredAccounting {
                fees: [],
                movements: [],
                conversions: [],
                fee_totals: [],
                movement_totals: [],
                adoptions: book.adoptions().iter().copied(),
            },
        )
        .unwrap();
    assert_eq!(restored, book);
    assert_eq!(restored.adopt(&held, &spec()), Ok(AdoptionDisposition::Duplicate));
    for different in [timed(1), lot("1", "6")] {
        assert_eq!(
            restored.adopt(&holding(different), &spec()),
            Err(ApplyError::AccountingConflict)
        );
    }
    assert_eq!(
        restored.adopt(
            &owned("holding-2", Some(StrategyTag(7)), &[lot("1", "8")]),
            &spec()
        ),
        Ok(AdoptionDisposition::Applied)
    );
    let mut copy = Book::new(scope(), LIMITS, Vec::new()).unwrap();
    copy.copy_from(&book);
    assert_eq!(copy, book);
}

#[test]
fn a_saved_adoption_of_an_instrument_the_book_does_not_hold_is_refused() {
    let mut book = book();
    book.adopt(&adoption("holding-1", &[lot("1", "5")]), &spec())
        .unwrap();
    let record = book.adoptions()[0];
    let mut restored = Book::new(scope(), LIMITS, Vec::new()).unwrap();
    let result = restored.restore(
        [Balance::new(dec("1000"), usd())],
        Vec::<RestoredPosition<std::vec::IntoIter<(Decimal, Price, Option<Timestamp>)>>>::new(),
        RestoredAccounting {
            fees: [],
            movements: [],
            conversions: [],
            fee_totals: [],
            movement_totals: [],
            adoptions: [record],
        },
    );
    assert_eq!(result, Err(ApplyError::BrokenState));
}

#[test]
fn a_saved_adoption_that_overlaps_another_or_exceeds_the_limit_is_refused() {
    let mut book = book();
    book.adopt(&adoption("holding-1", &[lot("2", "5"), lot("1", "5")]), &spec())
        .unwrap();
    book.adopt(&adoption("holding-2", &[lot("1", "5")]), &spec())
        .unwrap();
    let position = book.position(&instrument()).unwrap();
    for change in [
        |records: &mut [portfolio::AdoptionRecord]| records[1].first = 1,
        |records: &mut [portfolio::AdoptionRecord]| records[1].first = 3,
        |records: &mut [portfolio::AdoptionRecord]| records[1].count = 0,
        // A gap: the first record ends before the second starts, and nothing overlaps or exceeds.
        |records: &mut [portfolio::AdoptionRecord]| records[0].count = 1,
        |records: &mut [portfolio::AdoptionRecord]| records[1].owner = Some(StrategyTag(1)),
    ] {
        let mut records = book.adoptions().to_vec();
        change(&mut records);
        let mut restored = Book::new(scope(), LIMITS, Vec::new()).unwrap();
        let result = restored.restore(
            book.cash().iter().copied(),
            [RestoredPosition {
                instrument: instrument(),
                quantity: position.quantity(),
                realized: position.realized_profit(),
                filled: position.filled(),
                lots: position.lots(),
            }],
            RestoredAccounting {
                fees: [],
                movements: [],
                conversions: [],
                fee_totals: [],
                movement_totals: [],
                adoptions: records,
            },
        );
        assert_eq!(result, Err(ApplyError::BrokenState));
    }
}
