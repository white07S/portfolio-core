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

/// Every kind of fault, so that none is left out of the checks of its text.
const KINDS: [Kind; 19] = [
    Kind::Missing,
    Kind::Unreadable,
    Kind::TooLarge,
    Kind::Changing,
    Kind::Incomplete,
    Kind::Malformed,
    Kind::TooManyRows,
    Kind::BadEvidence,
    Kind::BadInstrument,
    Kind::UnknownInstrument,
    Kind::BadQuantity,
    Kind::BadCost,
    Kind::BadOwner,
    Kind::BadOpenedAt,
    Kind::MixedHolding,
    Kind::ScatteredHolding,
    Kind::TooManyLots,
    Kind::TooManyInstruments,
    Kind::NotAdoptable,
];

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
    start_in(content, &book(&["adoption"], 20))
}

fn start_in(
    content: &str,
    portfolio: &portfolio_engine::Settings,
) -> Result<Vec<Adoption>, AdoptionsStartError> {
    let file = Written::new(content);
    let mut source = AdoptionsSource::start(&adoptions_settings(file.path()), portfolio, &instruments())?;
    Ok(ready(&mut source).iter().map(adoption_of).collect())
}

fn refused_in(content: &str, portfolio: &portfolio_engine::Settings) -> (Kind, Option<u64>) {
    match start_in(content, portfolio) {
        Err(AdoptionsStartError::Refused { kind, row }) => (kind, row),
        other => panic!("{other:?}"),
    }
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
        .flat_map(|adoption| adoption.lots().map(|lot| lot.quantity.to_string()))
        .collect();
    assert_eq!(quantities, (1..=15).map(|n| n.to_string()).collect::<Vec<_>>());
    let costs: Vec<_> = adoptions
        .iter()
        .flat_map(|adoption| adoption.lots().map(|lot| lot.cost.to_decimal().to_string()))
        .collect();
    assert_eq!(costs, (1..=15).map(|n| (100 + n).to_string()).collect::<Vec<_>>());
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
    assert!(adoptions[1].lots().next().unwrap().quantity.is_sign_negative());
    let lots: Vec<_> = adoptions
        .iter()
        .flat_map(|adoption| adoption.lots().map(|lot| (lot.quantity, lot.cost.to_decimal())))
        .map(|(quantity, cost)| (quantity.to_string(), cost.to_string()))
        .collect();
    assert_eq!(
        lots,
        [("5", "10.5"), ("3", "11"), ("-2", "20")].map(|(q, c)| (q.to_string(), c.to_string()))
    );
}

#[test]
fn text_that_is_not_normalized_is_adopted_as_its_value() {
    let adoptions = start(&format!("{HEADER}h-1,ACME,5.00,10.500,\n")).unwrap();
    let lot = adoptions[0].lots().next().unwrap();
    assert_eq!(
        (lot.quantity.to_string(), lot.cost.to_decimal().to_string()),
        ("5".into(), "10.5".into())
    );
}

#[test]
fn opening_times_are_optional_and_keep_the_exact_instant_in_file_order() {
    let rows = start(
        "evidence,opened_at,instrument,quantity,cost,owner\n\
        h-1,1970-01-01T01:00:00.123456789+01:00,ACME,5,10,7\n\
        h-1,,ACME,3,11,7\n\
        h-1,2262-04-11T23:47:16.854775807Z,ACME,2,12,7\n\
        h-1,1969-12-31t23:00:00.010-01:00,ACME,1,13,7\n\
        h-1,1970-01-01T00:00:00Z,ACME,1,14,7\n\
        h-1,1970-01-01T00:00:00z,ACME,1,15,7\n\
        h-1,1970-01-01T00:00:00-00:00,ACME,1,16,7\n",
    )
    .unwrap();
    let times: Vec<_> = rows[0]
        .lots()
        .map(|lot| lot.opened_at.map(clock::Timestamp::unix_nanos))
        .collect();
    assert_eq!(
        times,
        [
            Some(123_456_789),
            None,
            Some(i64::MAX),
            Some(10_000_000),
            Some(0),
            Some(0),
            Some(0),
        ]
    );
    let old = start(&format!("{HEADER}h-1,ACME,3,11,7\n")).unwrap();
    assert_eq!(old[0].lots().next().unwrap(), rows[0].lots().nth(1).unwrap());
}

#[test]
fn an_invalid_opening_time_refuses_the_file_with_only_a_kind_and_line() {
    let header = "evidence,instrument,quantity,cost,owner,opened_at";
    assert_eq!(refused(&format!("{header},opened_at\n")), (Kind::Malformed, None));
    for cell in [
        "invalid",
        "2025-02-29T00:00:00Z",
        "2025-01-01T00:00:00",
        "2025-01-01T00:00:00.1234567891Z",
        "2262-04-11T23:47:16.854775808Z",
        "1677-09-21T00:12:43.145224191Z",
        "2016-12-31T23:59:60Z",
        "2025-01-01T00:00Z",
        "+002025-01-01T00:00:00Z",
        "2025-01-01T00:00:00+01:00:01",
        "2025-01-01T00:00:00,123Z",
        "20250101T000000Z",
        "2025-01-01T00:00:00+00",
        "2025-01-01T00:00:00+0000",
        "2025-01-01T00:00:00+2400",
        "2025-01-01T00:00:00+24:00",
        "2025-01-01T00:00:00Z[UTC]",
    ] {
        let file = format!("{header}\nh-1,ACME,3,11,7,\nh-1,ACME,2,12,7,\"{cell}\"\n");
        assert_eq!(refused(&file), (Kind::BadOpenedAt, Some(3)), "{cell}");
    }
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

    // More lots than the book's position holds, at the line of the holding.
    assert!(matches!(
        start(&book(&["adoption"], 4)),
        Err(AdoptionsStartError::Refused {
            kind: Kind::TooManyLots,
            row: Some(2)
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
    assert_eq!(
        refused_in(&format!("{HEADER}{many}"), &book(&["adoption"], 64)),
        (Kind::TooManyRows, None)
    );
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

/// `count` lots of one holding of `instrument`, written in the quantities from `first`.
fn holding(evidence: &str, instrument: &str, owner: &str, first: usize, count: usize) -> String {
    (first..first + count)
        .map(|n| format!("{evidence},{instrument},{n},{},{owner}\n", 100 + n))
        .collect()
}

#[test]
fn a_lot_the_book_refuses_refuses_the_file_whole_not_the_parts_before_it() {
    // Ninth of fifteen: off the lot grid, and finer than a quantity holds.
    for bad in ["9.5", "0.0000000000000000000000000001"] {
        let mut rows = lots(15);
        rows = rows.replace("holding-1,ACME,9,", &format!("holding-1,ACME,{bad},"));
        assert_eq!(
            refused(&format!("{HEADER}{rows}")),
            (Kind::NotAdoptable, Some(2)),
            "{bad}"
        );
    }
    assert_eq!(start(&format!("{HEADER}{}", lots(15))).unwrap().len(), 3);
}

#[test]
fn the_lots_of_one_instrument_are_counted_over_all_its_holdings() {
    let content = format!(
        "{HEADER}{}{}",
        holding("a", "ACME", "", 1, 5),
        holding("b", "ACME", "", 1, 8)
    );
    // 5 and 8 lots, each within 8, are 13 lots of one position; the second holding is at line 7.
    assert_eq!(
        refused_in(&content, &book(&["adoption"], 8)),
        (Kind::TooManyLots, Some(7))
    );
    assert_eq!(start_in(&content, &book(&["adoption"], 13)).unwrap().len(), 3);
    // Another instrument has a position of its own.
    let apart = format!(
        "{HEADER}{}{}",
        holding("a", "ACME", "", 1, 5),
        holding("b", "OTHER", "", 1, 8)
    );
    assert_eq!(start_in(&apart, &book(&["adoption"], 8)).unwrap().len(), 3);
}

#[test]
fn holdings_of_one_instrument_must_agree_in_sign_and_owner() {
    let first = holding("a", "ACME", "", 1, 1);
    for (other, name) in [
        ("b,ACME,-1,10,\n", "sign"),
        ("b,ACME,1,10,7\n", "owner"),
        ("b,ACME,1,10,\n", "none: the same"),
    ] {
        let result = start(&format!("{HEADER}{first}{other}"));
        if name.starts_with("none") {
            assert_eq!(result.unwrap().len(), 2);
        } else {
            assert!(
                matches!(
                    result,
                    Err(AdoptionsStartError::Refused {
                        kind: Kind::NotAdoptable,
                        row: Some(3)
                    })
                ),
                "{name}"
            );
        }
    }
}

#[test]
fn more_instruments_than_the_books_positions_are_refused() {
    let content = format!(
        "{HEADER}{}{}",
        holding("a", "ACME", "", 1, 1),
        holding("b", "OTHER", "", 1, 1)
    );
    assert_eq!(
        refused_in(&content, &with_limits(&["adoption"], 1, 4)),
        (Kind::TooManyInstruments, Some(3))
    );
    assert_eq!(
        start_in(&content, &with_limits(&["adoption"], 2, 4))
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn holdings_of_seven_eight_and_fourteen_lots_are_cut_at_seven() {
    for (count, parts) in [(7, vec![7]), (8, vec![7, 1]), (14, vec![7, 7])] {
        let shape: Vec<_> = start(&format!("{HEADER}{}", lots(count)))
            .unwrap()
            .iter()
            .map(|adoption| adoption.lots().len())
            .collect();
        assert_eq!(shape, parts, "{count} lots");
    }
}

#[test]
fn a_file_with_a_header_only_adopts_nothing() {
    assert!(start(HEADER).unwrap().is_empty());
}

#[test]
fn an_evidence_id_must_fit_every_part_name_and_the_tenth_is_one_digit_longer() {
    let run = |evidence: &str, lots: usize| {
        let file = Written::new(&format!("{HEADER}{}", holding(evidence, "ACME", "", 1, lots)));
        let mut settings = adoptions_settings(file.path());
        settings.max_rows = 100;
        AdoptionsSource::start(&settings, &with_lots(&["adoption"], 64), &instruments()).map(|_| ())
    };
    // Parts 1 to 9 take one digit; the 64th lot is in the tenth part.
    assert!(run(&"e".repeat(61), 64).is_ok());
    assert!(matches!(
        run(&"e".repeat(62), 64),
        Err(AdoptionsStartError::Refused {
            kind: Kind::BadEvidence,
            row: Some(2)
        })
    ));
    // Nine parts of 62 characters fit.
    assert!(run(&"e".repeat(62), 63).is_ok());
}

#[test]
fn an_owner_is_written_in_plain_digits() {
    for owner in ["+7", "007", "-7"] {
        assert_eq!(
            refused(&format!("{HEADER}h-1,ACME,1,10,{owner}\n")),
            (Kind::BadOwner, Some(2)),
            "{owner:?}"
        );
    }
    assert_eq!(
        start(&format!("{HEADER}h-1,ACME,1,10,0\n")).unwrap()[0].owner(),
        Some(ids::StrategyTag(0))
    );
}

#[test]
fn a_file_over_the_size_limit_and_a_zero_max_rows_are_refused() {
    let big = format!("{HEADER}{}\n", "x".repeat(40_000));
    assert_eq!(refused(&big), (Kind::TooLarge, None));
    let file = Written::new(HEADER);
    let mut settings = adoptions_settings(file.path());
    settings.max_rows = 0;
    assert!(matches!(
        AdoptionsSource::start(&settings, &book(&["adoption"], 20), &instruments()),
        Err(AdoptionsStartError::ZeroRows)
    ));
}

#[test]
fn formatting_the_source_shows_a_count_and_no_lot_or_account() {
    let file = Written::new(&format!("{HEADER}h-1,ACME,123456,98765,7\n"));
    let source = AdoptionsSource::start(
        &adoptions_settings(file.path()),
        &book(&["adoption"], 20),
        &instruments(),
    )
    .unwrap();
    let text = format!("{source:?}");
    assert!(text.contains("waiting: 1"), "{text}");
    for private in ["123456", "98765", "ACME", "A1", "V1"] {
        assert!(!text.contains(private), "{private} in {text}");
    }
}

#[test]
fn no_fault_or_start_error_names_a_quantity_an_account_or_a_path_in_display_or_debug() {
    let mut errors = vec![
        AdoptionsStartError::ZeroRows,
        AdoptionsStartError::NoBook,
        AdoptionsStartError::NotBound,
    ];
    for kind in KINDS {
        assert_plain(&kind.to_string());
        assert_plain(&format!("{kind:?}"));
        errors.push(AdoptionsStartError::Refused { kind, row: None });
        errors.push(AdoptionsStartError::Refused { kind, row: Some(3) });
    }
    for error in &errors {
        assert_plain(&error.to_string());
        assert_plain(&format!("{error:?}"));
    }
    // The line is in the text, and a file with none says nothing of one.
    assert!(
        AdoptionsStartError::Refused {
            kind: Kind::BadCost,
            row: Some(3)
        }
        .to_string()
        .ends_with("(line 3)")
    );
    assert!(
        !AdoptionsStartError::Refused {
            kind: Kind::Missing,
            row: None
        }
        .to_string()
        .contains("line")
    );
    // A real refusal of a file with an amount and an account in it.
    let error = start(&format!("{HEADER}h-1,ACME,123456,10,\nh-2,ACME,nonsense,10,\n")).unwrap_err();
    assert_plain(&error.to_string());
    assert_plain(&format!("{error:?}"));
}

#[test]
fn read_adoptions_gives_what_the_source_would_send() {
    let content = format!("{HEADER}holding-1,ACME,10,101.5,\nholding-1,ACME,5,103,\n");
    let file = Written::new(&content);
    let portfolio = book(&["adoption"], 20);
    let read = accounting_file::read_adoptions(&adoptions_settings(file.path()), &portfolio, &instruments());
    assert_eq!(read.unwrap(), start(&content).unwrap());
    // A file the book would not take whole gives nothing.
    let read =
        accounting_file::read_adoptions(&adoptions_settings(file.path()), &book(&[], 20), &instruments());
    assert_eq!(read.unwrap_err(), AdoptionsStartError::NotBound);
}
