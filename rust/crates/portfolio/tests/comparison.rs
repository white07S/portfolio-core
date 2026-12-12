#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert failures"
)]

//! The bounded comparison cursor and the allocating `reconcile_with` that collects it.

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use money::Currency;
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use portfolio::{
    Balance, Book, Comparison, Difference, Finding, ForeignPolicy, Limits, Progress, Reconciliation, Report,
    ReportedPosition, Snapshot, SnapshotError, Unattributed,
};
use rust_decimal::Decimal;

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
fn spec() -> InstrumentSpec {
    InstrumentSpec::new(dec("0.01"), dec("0.01"), Decimal::ZERO, usd(), PriceSign::Any).unwrap()
}
fn execution(id: &str, instrument: &str, price: &str) -> Execution {
    Execution {
        scope: scope(),
        instrument: InstrumentId::new(instrument).unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: spec().quantity(dec("1")).unwrap(),
            price: spec().price(dec(price)).unwrap(),
            executed_at: Timestamp::from_unix_nanos(0),
        },
        currency: usd(),
    }
}
fn reported(instrument: &str, quantity: &str, currency: Currency) -> ReportedPosition {
    ReportedPosition {
        instrument: InstrumentId::new(instrument).unwrap(),
        quantity: dec(quantity),
        currency,
    }
}

const LIMITS: Limits = Limits {
    positions: 8,
    lots_per_position: 8,
    currencies: 4,
    accounting_identities: 4,
    waiting_fees: 2,
};

/// A book holding A and B, and a report that differs from it in every way the comparison
/// knows: quantities, currencies, venue-only rows, a conflicting, a foreign, an excluded and
/// a pre-adopted execution.
fn fixture() -> (Book, ExecutionLedger, Snapshot) {
    let mut ledger = ExecutionLedger::new(100, Duration::from_secs(60)).unwrap();
    ledger.restore(Timestamp::from_unix_nanos(0), []).unwrap();
    let mut book = Book::new(
        scope(),
        LIMITS,
        vec![Balance::new(dec("1000"), usd()), Balance::new(dec("5"), eur())],
    )
    .unwrap();
    for (id, instrument) in [("ea", "A"), ("eb", "B")] {
        let execution = execution(id, instrument, "100");
        let mut order = Order::new(&PlaceOrder::new(
            CommandId::new(format!("place-{id}")).unwrap(),
            execution.client_order_id,
            scope(),
            InstrumentId::new(instrument).unwrap(),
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
            panic!("new execution expected")
        };
        new.apply(&mut order, &mut book).unwrap();
    }
    let snapshot = Snapshot::new(
        scope(),
        vec![
            reported("A", "2", usd()),
            reported("B", "1", eur()),
            reported("C", "3", usd()),
            reported("D", "4", usd()),
        ],
        vec![
            Balance::new(dec("801"), usd()),
            Balance::new(dec("7"), Currency::new("GBP", 2).unwrap()),
        ],
        vec![
            execution("ea", "A", "101"),
            execution("eb", "B", "100"),
            execution("foreign", "A", "100"),
            execution("excluded", "A", "100"),
            execution("adopted", "A", "100"),
        ],
    )
    .unwrap();
    (book, ledger, snapshot)
}

fn policy(id: &ExecutionId) -> ForeignPolicy {
    match id.as_str() {
        "excluded" => ForeignPolicy::Excluded,
        "adopted" => ForeignPolicy::PreAdopted,
        _ => ForeignPolicy::Foreign,
    }
}

/// Owned form of what the cursor visited, in the shape `reconcile_with` returns.
fn collect(book: &Book, ledger: &ExecutionLedger, snapshot: &Snapshot, rows: usize) -> Reconciliation {
    let (mut differences, mut foreign_executions, mut excluded, mut pre_adopted, mut unattributed) =
        (vec![], vec![], vec![], vec![], vec![]);
    let mut cursor = Comparison::new();
    while cursor
        .advance(book, ledger, snapshot, rows, policy, |finding| match finding {
            Finding::Position {
                instrument,
                book,
                venue,
            } => differences.push(Difference::Position {
                instrument,
                book,
                venue,
            }),
            Finding::Cash {
                currency,
                book,
                venue,
            } => differences.push(Difference::Cash {
                currency,
                book,
                venue,
            }),
            Finding::PositionCurrency {
                instrument,
                book,
                venue,
            } => differences.push(Difference::PositionCurrency {
                instrument,
                book,
                venue,
            }),
            Finding::CashCurrency { book, venue } => {
                differences.push(Difference::CashCurrency { book, venue })
            }
            Finding::ConflictingExecution { book, venue } => {
                differences.push(Difference::ConflictingExecution {
                    book: Box::new(book.clone()),
                    venue: Box::new(venue.clone()),
                })
            }
            Finding::Foreign(e) => foreign_executions.push(e.clone()),
            Finding::Excluded(e) => excluded.push(e.clone()),
            Finding::PreAdopted(e) => pre_adopted.push(e.clone()),
            Finding::Unattributed(row, policy) => unattributed.push((*row, policy)),
        })
        .unwrap()
        == Progress::More
    {}
    assert!(cursor.is_done());
    Reconciliation::Compared {
        differences,
        foreign_executions,
        excluded,
        pre_adopted,
        unattributed,
    }
}

#[test]
fn every_row_budget_gives_what_reconcile_with_returns() {
    let (book, ledger, snapshot) = fixture();
    let expected = book
        .reconcile_with(&ledger, Report::Complete(&snapshot), policy)
        .unwrap();
    let Reconciliation::Compared { differences, .. } = &expected else {
        panic!("a complete report is compared")
    };
    // Position, currency, venue-only and cash differences of both sides, and a conflict.
    assert_eq!(differences.len(), 8);
    for rows in 1..=14 {
        assert_eq!(
            collect(&book, &ledger, &snapshot, rows),
            expected,
            "rows per turn: {rows}"
        );
    }
}

#[test]
fn a_turn_visits_no_more_rows_than_its_budget() {
    let (book, ledger, snapshot) = fixture();
    let mut cursor = Comparison::new();
    let mut turns = 0;
    loop {
        let mut findings = 0;
        let progress = cursor
            .advance(&book, &ledger, &snapshot, 2, policy, |_| findings += 1)
            .unwrap();
        // One row yields at most two findings.
        assert!(findings <= 4);
        turns += 1;
        if progress == Progress::Done {
            break;
        }
    }
    // 2 + 4 book/venue positions, 2 book cash rows, 3 comparisons for the 2 reported cash rows
    // (one matches the first balance, one is held by neither) and 5 executions: 16 steps, two a
    // turn, and one turn more to see that nothing is left.
    assert_eq!(turns, 9);
    // A finished cursor visits nothing more.
    let mut more = 0;
    assert_eq!(
        cursor.advance(&book, &ledger, &snapshot, 100, policy, |_| more += 1),
        Ok(Progress::Done)
    );
    assert_eq!(more, 0);
}

#[test]
fn a_foreign_scope_is_refused() {
    let (book, ledger, _) = fixture();
    let other = Snapshot::new(
        Scope::new("example-venue", "ACC-0002").unwrap(),
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    assert_eq!(
        Comparison::new().advance(&book, &ledger, &other, 1, policy, |_| {}),
        Err(SnapshotError::ScopeMismatch)
    );
}

#[test]
fn comparing_allocates_nothing() {
    let (book, ledger, snapshot) = fixture();
    let mut findings = 0_usize;
    let allocated = allocation_counter::measure(|| {
        let mut cursor = Comparison::new();
        while cursor
            .advance(&book, &ledger, &snapshot, 3, policy, |_| findings += 1)
            .unwrap()
            == Progress::More
        {}
    });
    assert_eq!(allocated.count_total, 0);
    assert!(findings > 0);
}

#[test]
fn a_copied_cursor_resumes_with_the_same_findings() {
    let (book, ledger, snapshot) = fixture();
    let rest = |mut cursor: Comparison| {
        let mut findings = Vec::new();
        while cursor
            .advance(&book, &ledger, &snapshot, 2, policy, |f| {
                findings.push(format!("{f:?}"))
            })
            .unwrap()
            == Progress::More
        {}
        findings
    };
    let mut cursor = Comparison::new();
    // Stop part-way, inside the stages walked by index and by key.
    for turns in 1..=6 {
        cursor
            .advance(&book, &ledger, &snapshot, 2, policy, |_| {})
            .unwrap();
        let saved = cursor;
        assert_eq!(saved, cursor);
        assert_eq!(rest(saved), rest(cursor), "after {turns} turns");
    }
}

#[test]
fn a_wide_cash_report_gives_the_same_findings_on_every_budget() {
    let (book, ledger, _) = fixture();
    let mut cash = vec![Balance::new(dec("1000"), usd()), Balance::new(dec("5"), eur())];
    for n in 0..200 {
        let code = format!("X{n:03}");
        cash.push(Balance::new(dec("1"), Currency::new(&code, 2).unwrap()));
    }
    let snapshot = Snapshot::new(scope(), vec![], cash, vec![]).unwrap();
    let expected = book
        .reconcile_with(&ledger, Report::Complete(&snapshot), policy)
        .unwrap();
    for rows in [1, 7, 1000] {
        assert_eq!(
            collect(&book, &ledger, &snapshot, rows),
            expected,
            "rows per turn: {rows}"
        );
    }
}

/// Turns a comparison takes with `budget` steps each, and the most findings in any of them.
fn turns_and_peak(book: &Book, snapshot: &Snapshot, budget: usize) -> (usize, usize) {
    let ledger = ExecutionLedger::new(100, Duration::from_secs(60)).unwrap();
    let mut cursor = Comparison::new();
    let (mut turns, mut peak) = (0_usize, 0_usize);
    loop {
        let mut findings = 0_usize;
        let progress = cursor
            .advance(book, &ledger, snapshot, budget, policy, |_| {
                findings = findings.saturating_add(1)
            })
            .unwrap();
        turns = turns.saturating_add(1);
        peak = peak.max(findings);
        if progress == Progress::Done {
            return (turns, peak);
        }
    }
}

fn currency(n: usize) -> Currency {
    Currency::new(&format!("X{n:03}"), 2).unwrap()
}

#[test]
fn a_call_takes_at_most_its_budget_in_steps_in_each_direction() {
    const WIDE: usize = 300;
    const BUDGET: usize = 5;
    let wide: Vec<Balance> = (0..WIDE).map(|n| Balance::new(dec("1"), currency(n))).collect();
    let limits = Limits {
        currencies: WIDE,
        ..LIMITS
    };
    let book = Book::new(scope(), limits, wide.clone()).unwrap();

    // Book much larger than the budget, one reported row held by nobody: the reverse pass
    // compares it with every balance, WIDE steps, and the forward pass looks up WIDE rows.
    let report = Snapshot::new(
        scope(),
        vec![],
        vec![Balance::new(dec("1"), currency(WIDE + 1))],
        vec![],
    )
    .unwrap();
    let steps = 2 * WIDE;
    let (turns, peak) = turns_and_peak(&book, &report, BUDGET);
    // Every turn but the last spends its whole budget; the last finishes the comparison.
    assert_eq!(turns, steps.div_euclid(BUDGET) + 1);
    // The unmatched balances and the unmatched reported row are each found once.
    assert!(peak <= 2 * BUDGET);

    // Reported rows all held by the book, the last of them found after WIDE comparisons.
    let held = Snapshot::new(scope(), vec![], wide.clone(), vec![]).unwrap();
    let reverse = WIDE * (WIDE + 1) / 2;
    let (turns, _) = turns_and_peak(&book, &held, BUDGET);
    assert_eq!(turns, (WIDE + reverse).div_euclid(BUDGET) + 1);
}

#[test]
fn cursor_and_finding_sizes_are_pinned() {
    assert_eq!(size_of::<Comparison>(), SIZE_COMPARISON);
    assert_eq!(size_of::<Finding<'static>>(), SIZE_FINDING);
    fn plain<T: Copy + Send + Sync>() {}
    plain::<Comparison>();
    plain::<Finding<'static>>();
}

const SIZE_COMPARISON: usize = 56;
const SIZE_FINDING: usize = 72;

#[test]
fn a_comparison_resumes_over_several_unattributed_rows_under_any_budget() {
    let (book, ledger, _) = fixture();
    let ids = ["a", "b", "c", "d", "e"].map(|id| ExecutionId::new(id).unwrap());
    let rows = ids.iter().rev().map(|&execution_id| Unattributed {
        execution_id,
        executed_at: Timestamp::from_unix_nanos(1),
    });
    let snapshot =
        Snapshot::with_unattributed(book.scope().to_owned(), vec![], vec![], vec![], rows.collect()).unwrap();
    for budget in 1..=4 {
        let mut cursor = Comparison::new();
        let mut seen = Vec::new();
        loop {
            let mut turn = 0;
            let progress = cursor
                .advance(&book, &ledger, &snapshot, budget, policy, |finding| {
                    if let Finding::Unattributed(row, _) = finding {
                        seen.push(row.execution_id);
                        turn += 1;
                    }
                })
                .unwrap();
            assert!(turn <= budget);
            if progress == Progress::Done {
                break;
            }
            // Each turn starts from the saved place alone.
            cursor = Comparison::restored(cursor.saved());
        }
        assert_eq!(seen, ids, "budget {budget}");
    }
}
