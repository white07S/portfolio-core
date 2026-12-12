//! The adoptions source against made-up files and settings.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod support;

use accounting_file::{AdoptionsFaultKind as Kind, AdoptionsSettings, AdoptionsSource, AdoptionsStartError};
use node::{AccountingInput, Input};
use node_runtime::External;
use portfolio::Adoption;
use support::*;

const HEADER: &str = "evidence,instrument,quantity,cost,owner\n";

fn book(kinds: &[&str], lots: usize) -> portfolio_engine::Settings {
    with_lots(kinds, lots)
}

fn adoption_of(external: &External) -> Adoption {
    let Input::Accounting(AccountingInput::Adoption(adoption)) = external.input() else {
        panic!("not an adoption")
    };
    *adoption
}

fn start(content: &str) -> Result<Vec<Adoption>, AdoptionsStartError> {
    let file = Written::new(content);
    let mut source = AdoptionsSource::start(
        &adoptions_settings(file.path()),
        &book(&["adoption"], 20),
        &instruments(),
    )?;
    Ok(ready(&mut source).iter().map(adoption_of).collect())
}

fn refused(content: &str) -> (Kind, Option<u64>) {
    match start(content) {
        Err(AdoptionsStartError::Refused { kind, row }) => (kind, row),
        other => panic!("{other:?}"),
    }
}

fn lots(count: usize) -> String {
    (1..=count)
        .map(|n| format!("holding-1,ACME,{n},{},7\n", 100 + n))
        .collect()
}

#[test]
fn a_holding_of_fifteen_lots_becomes_adoptions_of_seven_seven_and_one() {
    let adoptions = start(&format!("{HEADER}{}", lots(15))).unwrap();
    let shape: Vec<_> = adoptions
        .iter()
        .map(|adoption| (adoption.evidence().to_string(), adoption.lots().len()))
        .collect();
    assert_eq!(
        shape,
        [
            ("holding-1#1".into(), 7),
            ("holding-1#2".into(), 7),
            ("holding-1#3".into(), 1)
        ]
    );
    // The lots are in the file's order, across the adoptions.
    let quantities: Vec<_> = adoptions
        .iter()
        .flat_map(|adoption| adoption.lots().iter().map(|lot| lot.quantity.to_string()))
        .collect();
    assert_eq!(quantities, (1..=15).map(|n| n.to_string()).collect::<Vec<_>>());
    assert!(adoptions.iter().all(|adoption| {
        adoption.instrument().as_str() == "ACME"
            && adoption.owner() == Some(ids::StrategyTag(7))
            && adoption.scope().account().as_str() == "A1"
    }));
}

#[test]
fn holdings_are_adopted_in_order_with_their_own_instrument_owner_and_sign() {
    let adoptions = start(&format!(
        "{HEADER}h-1,ACME,5,10.5,\nh-1,ACME,3,11,\nh-2,OTHER,-2,20,3\n"
    ))
    .unwrap();
    let seen: Vec<_> = adoptions
        .iter()
        .map(|adoption| {
            (
                adoption.evidence().to_string(),
                adoption.instrument().to_string(),
                adoption.owner(),
                adoption.lots().len(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("h-1#1".into(), "ACME".into(), None, 2),
            ("h-2#1".into(), "OTHER".into(), Some(ids::StrategyTag(3)), 1)
        ]
    );
    assert!(adoptions[1].lots()[0].quantity.is_sign_negative());
}

#[test]
fn a_second_start_sends_the_same_adoptions_again() {
    let content = format!("{HEADER}{}", lots(9));
    assert_eq!(start(&content).unwrap(), start(&content).unwrap());
}

#[test]
fn a_row_that_cannot_be_read_refuses_the_whole_file_with_its_line() {
    let good = "h-1,ACME,5,10,\n";
    for (row, kind) in [
        ("h-2,ACME,x,10,\n", Kind::BadQuantity),
        ("h-2,ACME,0,10,\n", Kind::BadQuantity),
        ("h-2,ACME,5,ten,\n", Kind::BadCost),
        ("h-2,ACME,5,10,seven\n", Kind::BadOwner),
        ("h-2,ACME,5,10,70000\n", Kind::BadOwner),
        ("h-2,,5,10,\n", Kind::BadInstrument),
        (",ACME,5,10,\n", Kind::BadEvidence),
        ("h-2,NOPE,5,10,\n", Kind::UnknownInstrument),
    ] {
        assert_eq!(refused(&format!("{HEADER}{good}{row}")), (kind, Some(3)), "{row}");
    }
}

#[test]
fn the_rows_of_one_holding_must_be_together_of_one_instrument_sign_and_owner() {
    let other = |row: &str| refused(&format!("{HEADER}h-1,ACME,5,10,\n{row}"));
    assert_eq!(other("h-1,OTHER,5,10,\n"), (Kind::MixedHolding, Some(3)));
    assert_eq!(other("h-1,ACME,-5,10,\n"), (Kind::MixedHolding, Some(3)));
    assert_eq!(other("h-1,ACME,5,10,4\n"), (Kind::MixedHolding, Some(3)));
    assert_eq!(
        other("h-2,ACME,5,10,\nh-1,ACME,5,10,\n"),
        (Kind::ScatteredHolding, Some(4))
    );
}

#[test]
fn an_evidence_id_that_does_not_fit_with_its_part_number_is_refused() {
    let fits = "e".repeat(62);
    assert_eq!(start(&format!("{HEADER}{fits},ACME,1,10,\n")).unwrap().len(), 1);
    let long = "e".repeat(63);
    assert_eq!(
        refused(&format!("{HEADER}{long},ACME,1,10,\n")),
        (Kind::BadEvidence, Some(2))
    );
}

#[test]
fn the_start_refuses_what_the_book_and_the_set_cannot_take() {
    let file = Written::new(&format!("{HEADER}{}", lots(5)));
    let settings = adoptions_settings(file.path());
    let start =
        |portfolio: &portfolio_engine::Settings| AdoptionsSource::start(&settings, portfolio, &instruments());

    // More lots than the book's position holds.
    assert!(matches!(
        start(&book(&["adoption"], 4)),
        Err(AdoptionsStartError::Refused {
            kind: Kind::TooManyLots,
            row: Some(6)
        })
    ));
    assert!(start(&book(&["adoption"], 5)).is_ok());
    // A book that does not bind the tag for adoptions.
    assert!(matches!(
        start(&book(&["deposit"], 5)),
        Err(AdoptionsStartError::NotBound)
    ));
    // A book that is not there.
    let mut elsewhere: AdoptionsSettings = settings.clone();
    elsewhere.account = ids::AccountId::new("A9").unwrap();
    assert!(matches!(
        AdoptionsSource::start(&elsewhere, &book(&["adoption"], 5), &instruments()),
        Err(AdoptionsStartError::NoBook)
    ));
}

#[test]
fn a_file_that_is_missing_unfinished_or_not_the_format_is_refused() {
    assert_eq!(refused_file("/nonexistent/adoptions.csv"), (Kind::Missing, None));
    assert_eq!(
        refused(&format!("{HEADER}h-1,ACME,5,10,")),
        (Kind::Incomplete, None)
    );
    assert_eq!(
        refused("evidence,instrument,quantity\nh-1,ACME,5\n"),
        (Kind::Malformed, None)
    );
    let many: String = (0..=ADOPTION_ROWS)
        .map(|n| format!("h-{n},ACME,1,1,\n"))
        .collect();
    assert_eq!(refused(&format!("{HEADER}{many}")), (Kind::TooManyRows, None));
}

fn refused_file(path: &str) -> (Kind, Option<u64>) {
    match AdoptionsSource::start(
        &adoptions_settings(path),
        &book(&["adoption"], 20),
        &instruments(),
    ) {
        Err(AdoptionsStartError::Refused { kind, row }) => (kind, row),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_fault_names_no_quantity_and_no_account() {
    let error = start(&format!("{HEADER}h-1,ACME,123456,10,\nh-2,ACME,nonsense,10,\n")).unwrap_err();
    let text = error.to_string();
    assert!(
        !text.contains("123456") && !text.contains("nonsense") && !text.contains("A1"),
        "{text}"
    );
}
