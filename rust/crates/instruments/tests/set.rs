#![expect(
    clippy::expect_used,
    reason = "test helpers fail the test on invalid fixtures"
)]

use ids::InstrumentId;
use instruments::{DuplicateInstrument, Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::Currency;
use rust_decimal::Decimal;

fn instrument(id: &str, tick: Decimal) -> Instrument {
    Instrument {
        id: InstrumentId::new(id).expect("test id"),
        spec: InstrumentSpec::new(
            tick,
            Decimal::ONE,
            Decimal::ZERO,
            Currency::new("USD", 2).expect("currency"),
            PriceSign::Positive,
        )
        .expect("test spec"),
        tick_table: TickTable::flat(tick).expect("test table"),
    }
}

#[test]
fn lookup_borrows_the_complete_entry_regardless_of_input_order() {
    let entries = vec![
        instrument("C", Decimal::ONE),
        instrument("A", Decimal::new(1, 2)),
        instrument("B", Decimal::new(5, 2)),
    ];
    let set = InstrumentSet::new(entries.clone()).expect("unique ids");
    assert_eq!(set.len(), 3);
    assert!(!set.is_empty());
    for expected in entries {
        let found = set.get(&expected.id).expect("present");
        assert_eq!(found, &expected);
        assert!(std::ptr::eq(found, set.get(&expected.id).expect("present")));
    }
    for missing in ["0", "AA", "Z"] {
        assert!(set.get(&InstrumentId::new(missing).expect("id")).is_none());
    }
}

#[test]
fn repeated_ids_are_refused_even_when_the_rules_agree() {
    for tick in [Decimal::ONE, Decimal::new(1, 2)] {
        let set = InstrumentSet::new(vec![
            instrument("B", Decimal::ONE),
            instrument("A", Decimal::ONE),
            instrument("B", tick),
        ]);
        assert_eq!(
            set.expect_err("duplicate"),
            DuplicateInstrument {
                id: InstrumentId::new("B").expect("id"),
            }
        );
    }
}

#[test]
fn an_empty_set_has_no_instruments() {
    let set = InstrumentSet::new(vec![]).expect("empty set");
    assert!(set.is_empty());
    assert_eq!(set.len(), 0);
    assert!(set.get(&InstrumentId::new("EXAMPLE").expect("id")).is_none());
}
