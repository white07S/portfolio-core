#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests assert failures"
)]

use ids::{EvidenceId, InstrumentId, StrategyTag};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Price};
use orders::Scope;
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
    }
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
fn a_long_adoption_sets_the_lots_and_the_basis_and_nothing_else() {
    let mut book = book();
    let held = adoption("holding-1", &[lot("10", "5.50"), lot("5", "6")]);
    assert_eq!(book.adopt(&held, &spec()), Ok(AdoptionDisposition::Applied));
    let position = book.position(&instrument()).unwrap();
    assert_eq!(position.quantity(), dec("15"));
    assert_eq!(position.cost_basis().amount(), dec("85"));
    assert_eq!(position.realized_profit().amount(), Decimal::ZERO);
    assert_eq!(
        position.lots().map(|(quantity, _)| quantity).collect::<Vec<_>>(),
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
        vec![lot("2", "5"), lot("-1", "5")],
        vec![lot("1.5", "5")],
        vec![lot("-0.5", "5")],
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
fn an_adoption_has_one_to_eight_lots_and_equality_looks_at_them_alone() {
    let id = EvidenceId::new("holding-1").unwrap();
    assert_eq!(
        Adoption::new(scope(), instrument(), id, None, &[]),
        Err(ApplyError::InvalidAdoption)
    );
    let nine = [lot("1", "5"); MAX_ADOPTED_LOTS + 1];
    assert_eq!(
        Adoption::new(scope(), instrument(), id, None, &nine),
        Err(ApplyError::InvalidAdoption)
    );
    let eight = Adoption::new(scope(), instrument(), id, None, &nine[..MAX_ADOPTED_LOTS]).unwrap();
    assert_eq!(eight.lots().len(), MAX_ADOPTED_LOTS);
    let few = owned("holding-1", None, &[lot("1", "5"), lot("2", "6")]);
    assert_eq!(few.lots(), [lot("1", "5"), lot("2", "6")]);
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
fn an_instrument_already_held_is_refused() {
    let mut book = book();
    book.adopt(&adoption("holding-1", &[lot("1", "5")]), &spec())
        .unwrap();
    let before = book.clone();
    assert_eq!(
        book.adopt(&adoption("holding-2", &[lot("2", "5")]), &spec()),
        Err(ApplyError::PositionHeld)
    );
    assert_eq!(book, before);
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
fn the_adopted_position_trades_on_from_its_lots_in_first_in_first_out_order() {
    let mut book = book();
    book.adopt(&adoption("holding-1", &[lot("2", "5"), lot("2", "7")]), &spec())
        .unwrap();
    let position = book.position(&instrument()).unwrap();
    assert_eq!(position.open_lots(), 2);
    assert_eq!(
        position.lots().next().unwrap().1,
        Price::from_decimal(dec("5")).unwrap()
    );
}

#[test]
fn an_adopted_book_restores_from_its_saved_form() {
    let mut book = book();
    let held = owned("holding-1", Some(StrategyTag(7)), &[lot("2", "5"), lot("1", "6")]);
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
                lots: position.lots(),
            }],
            RestoredAccounting {
                fees: [],
                movements: [],
                fee_totals: [],
                movement_totals: [],
                adoptions: book.adoptions().iter().copied(),
            },
        )
        .unwrap();
    assert_eq!(restored, book);
    assert_eq!(restored.adopt(&held, &spec()), Ok(AdoptionDisposition::Duplicate));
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
        Vec::<RestoredPosition<std::vec::IntoIter<(Decimal, Price)>>>::new(),
        RestoredAccounting {
            fees: [],
            movements: [],
            fee_totals: [],
            movement_totals: [],
            adoptions: [record],
        },
    );
    assert_eq!(result, Err(ApplyError::BrokenState));
}
