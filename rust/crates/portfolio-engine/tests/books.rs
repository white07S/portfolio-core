//! The partition and its one fill path, without a node.

#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]

use std::time::Duration;

use cache::State;
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use money::Currency;
use orders::{Admission, Applied, Execution, ExecutionLedger, Fill, FillRefused, Order, PlaceOrder, Scope};
use portfolio::{ApplyError, Capacity};
use portfolio_engine::{
    Alert, BookingError, ConversionChange, FeeChange, FillError, MovementChange, Output, PortfolioChange,
    PortfolioState, Refused, ReportFinding, ReportSummary, Settings, SettingsError, fill,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};

fn settings() -> Value {
    json!({
        "books": [
            {
                "venue": "XNYS", "account": "ACC-0002", "opening_cash": [],
                "limits": {"positions": 1, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": []
            },
            {
                "venue": "XNAS", "account": "ACC-0001",
                "opening_cash": [{"currency": "USD", "scale": 2, "amount": "1000"}],
                "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
            "accounting_sources": []
            }
        ],
        "accounting_capacity": 8,
        "waiting_fee_capacity": 4,
        "fee_execution_grace": 100,
        "report_max_age": 1000000000,
        "capacity": {"report_rows": 8, "comparison_step": 8, "foreign_evidence": 4}
    })
}

fn state() -> PortfolioState {
    PortfolioState::try_new(&parse(settings())).unwrap()
}

fn parse(value: Value) -> Settings {
    serde_json::from_value(value).unwrap()
}

fn account() -> Scope {
    Scope::new("XNAS", "ACC-0001").unwrap()
}

fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        Decimal::ONE,
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap()
}

fn execution(id: &str, scope: Scope, instrument: &str, side: OrderSide) -> Execution {
    Execution {
        scope,
        instrument: InstrumentId::new(instrument).unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: spec().quantity(Decimal::TWO).unwrap(),
            price: spec().price(Decimal::TEN).unwrap(),
            executed_at: Timestamp::from_unix_nanos(1),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

/// The order that `execution` fills.
fn order(execution: &Execution) -> Order {
    Order::new(&PlaceOrder::new(
        CommandId::new("command-1").unwrap(),
        execution.client_order_id,
        execution.scope,
        execution.instrument,
        execution.side,
        spec().quantity(Decimal::from(100)).unwrap(),
        None,
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        1_000,
    ))
}

fn ledger() -> ExecutionLedger {
    ExecutionLedger::new(8, Duration::from_secs(60)).unwrap()
}

#[derive(Debug, PartialEq, thiserror::Error)]
#[error("full")]
struct Full;

/// The last fact, or a refusal of every fact.
#[derive(Default)]
struct Facts {
    last: Option<PortfolioChange>,
    full: bool,
}

impl Output for Facts {
    type Error = Full;

    fn booked(&mut self, change: PortfolioChange) -> Result<(), Full> {
        if self.full {
            return Err(Full);
        }
        self.last = Some(change);
        Ok(())
    }

    fn fee(&mut self, _: FeeChange) -> Result<(), Full> {
        Ok(())
    }

    fn movement(&mut self, _: MovementChange) -> Result<(), Full> {
        Ok(())
    }
    fn conversion(&mut self, _: ConversionChange) -> Result<(), Full> {
        Ok(())
    }

    fn adopted(&mut self, _: portfolio_engine::AdoptionChange) -> Result<(), Full> {
        Ok(())
    }

    fn refused(&mut self, _: Refused) -> Result<(), Full> {
        Ok(())
    }

    fn alert(&mut self, _: Scope, _: Alert) -> Result<(), Full> {
        Ok(())
    }

    fn fee_timer(&mut self, _: u32, _: Option<Timestamp>) -> Result<(), Full> {
        Ok(())
    }

    fn report_finding(&mut self, _: ReportFinding) -> Result<(), Full> {
        Ok(())
    }

    fn reported(&mut self, _: ReportSummary) -> Result<(), Full> {
        Ok(())
    }

    fn report_pending(&mut self, _: CommandId, _: Scope) -> Result<(), Full> {
        Ok(())
    }

    fn report_timer(&mut self, _: u32, _: Timestamp) -> Result<(), Full> {
        Ok(())
    }
}

fn apply(
    state: &mut PortfolioState,
    ledger: &mut ExecutionLedger,
    order: &mut Order,
    execution: Execution,
    facts: &mut Facts,
) -> Result<Applied, FillError<Full>> {
    let admitted = ledger.admit(execution, Timestamp::from_unix_nanos(2)).unwrap();
    let Admission::New(new) = admitted else {
        panic_duplicate()
    };
    fill(state, new, order, Timestamp::from_unix_nanos(2), facts)
}

#[allow(clippy::panic, reason = "test helper")]
fn panic_duplicate() -> ! {
    panic!("the execution was already booked")
}

#[test]
fn a_fill_changes_the_book_of_its_account_and_reports_the_books_values() {
    let (mut state, mut ledger, mut facts) = (state(), ledger(), Facts::default());
    let first = execution("exec-1", account(), "ACME", OrderSide::Buy);
    let mut order = order(&first);
    assert_eq!(
        apply(&mut state, &mut ledger, &mut order, first, &mut facts).unwrap(),
        Applied::Changed
    );

    let book = state.book(&account()).unwrap();
    let change = facts.last.unwrap();
    assert_eq!(change.scope, account());
    assert_eq!(change.execution_id, ExecutionId::new("exec-1").unwrap());
    assert_eq!(change.client_order_id, ClientOrderId::new("order-1").unwrap());
    assert_eq!(change.side, OrderSide::Buy);
    assert_eq!(change.filled.to_decimal(), Decimal::TWO);
    assert_eq!(change.price.to_decimal(), Decimal::TEN);
    assert_eq!(change.quantity, Decimal::TWO);
    assert_eq!(change.cash.amount(), Decimal::from(980));
    assert_eq!(book.cash(), [change.cash]);
    assert_eq!(change.realized.amount(), Decimal::ZERO);
    assert_eq!((change.revision, state.revision(&account())), (1, Some(1)));

    // The other account is untouched.
    let other = Scope::new("XNYS", "ACC-0002").unwrap();
    assert_eq!(state.revision(&other), Some(0));
    assert_eq!(state.book(&other).unwrap().positions().len(), 0);
    let scopes: Vec<_> = state.books().map(|book| *book.scope()).collect();
    assert_eq!(scopes, [account(), other]);
}

#[test]
fn a_refused_booking_changes_nothing_and_reports_nothing() {
    let (mut state, mut ledger, mut facts) = (state(), ledger(), Facts::default());
    let unknown = Scope::new("XNAS", "ACC-0009").unwrap();
    let one_position = Scope::new("XNYS", "ACC-0002").unwrap();
    let held = execution("exec-1", one_position, "FIRST", OrderSide::Buy);
    apply(&mut state, &mut ledger, &mut order(&held), held, &mut facts).unwrap();

    for (execution, error) in [
        (
            execution("exec-2", unknown, "ACME", OrderSide::Buy),
            BookingError::UnknownBook,
        ),
        (
            execution("exec-3", one_position, "SECOND", OrderSide::Buy),
            BookingError::Book(ApplyError::CapacityReached(Capacity::Positions)),
        ),
    ] {
        let mut order = order(&execution);
        let before = (order.clone(), ledger.len(), state.revision(&one_position));
        facts.last = None;
        let refused = apply(&mut state, &mut ledger, &mut order, execution, &mut facts);
        assert_eq!(refused, Err(FillError::Refused(FillRefused::Book(error))));
        assert_eq!(
            (order.clone(), ledger.len(), state.revision(&one_position)),
            before
        );
        assert_eq!(state.book(&one_position).unwrap().positions().len(), 1);
        assert_eq!(facts.last, None);
    }
}

#[test]
fn a_refused_fact_is_an_error() {
    let (mut state, mut ledger) = (state(), ledger());
    let mut facts = Facts {
        full: true,
        ..Facts::default()
    };
    let first = execution("exec-1", account(), "ACME", OrderSide::Buy);
    let refused = apply(&mut state, &mut ledger, &mut order(&first), first, &mut facts);
    assert!(matches!(refused, Err(FillError::Output(Full))));
}

#[test]
fn settings_are_checked_at_startup() {
    let refused = |edit: &dyn Fn(&mut Value)| {
        let mut value = settings();
        edit(&mut value);
        PortfolioState::try_new(&parse(value)).unwrap_err()
    };
    assert_eq!(refused(&|v| v["books"] = json!([])), SettingsError::NoBooks);
    assert_eq!(
        refused(&|v| {
            v["books"][1]["venue"] = json!("XNYS");
            v["books"][1]["account"] = json!("ACC-0002");
        }),
        SettingsError::DuplicateBook { book: 1 }
    );
    for amount in ["one", "1e3", ""] {
        assert!(matches!(
            refused(&|v| v["books"][1]["opening_cash"][0]["amount"] = json!(amount)),
            SettingsError::Cash { book: 1, .. }
        ));
    }
    assert!(matches!(
        refused(&|v| v["books"][0]["limits"]["positions"] = json!(0)),
        SettingsError::Book {
            book: 0,
            source: ApplyError::ZeroCapacity
        }
    ));
    assert!(matches!(
        refused(&|v| v["waiting_fee_capacity"] = json!(9)),
        SettingsError::Book {
            source: ApplyError::WaitingFeesExceedIdentities,
            ..
        }
    ));
    assert_eq!(
        refused(&|v| v["fee_execution_grace"] = json!(0)),
        SettingsError::ZeroGrace
    );
    for sources in [
        json!([{"source": 1, "kinds": []}]),
        json!([{"source": 1, "kinds": ["fee", "fee"]}]),
        json!([{"source": 1, "kinds": ["fee"]}, {"source": 1, "kinds": ["deposit"]}]),
    ] {
        assert_eq!(
            refused(&|v| v["books"][1]["accounting_sources"] = sources.clone()),
            SettingsError::Sources { book: 1 }
        );
    }
    // A source that confirms executions reports nothing else for that book.
    let mixed = refused(&|v| {
        v["books"][1]["accounting_sources"] = json!([{"source": 7, "kinds": ["fee", "confirmation"]}]);
    });
    assert_eq!(mixed, SettingsError::ConfirmationNotAlone { book: 1, tag: 7 });
    assert!(mixed.to_string().contains("books[1]") && mixed.to_string().contains("source 7"));
    let mut separate = settings();
    separate["books"][1]["accounting_sources"] =
        json!([{"source": 7, "kinds": ["fee"]}, {"source": 8, "kinds": ["confirmation"]}]);
    assert!(PortfolioState::try_new(&parse(separate)).is_ok());
    // Opening cash is explicit, and unknown keys are refused.
    let mut missing = settings();
    missing["books"][0]
        .as_object_mut()
        .unwrap()
        .remove("opening_cash");
    assert!(serde_json::from_value::<Settings>(missing).is_err());
    let mut unknown = settings();
    unknown["books"][0]["history"] = json!([]);
    assert!(serde_json::from_value::<Settings>(unknown).is_err());
}

#[test]
fn booking_and_copying_do_not_allocate_and_a_copy_removes_what_the_source_lacks() {
    let empty = state();
    let (mut booked, mut copy) = (state(), state());
    let (mut ledger, mut facts) = (ledger(), Facts::default());
    let fills = [
        execution("exec-1", account(), "ACME", OrderSide::Buy),
        execution("exec-2", account(), "OTHER", OrderSide::Buy),
    ]
    .map(|execution| (order(&execution), execution));
    let counted = allocation_counter::measure(|| {
        for (mut order, execution) in fills {
            apply(&mut booked, &mut ledger, &mut order, execution, &mut facts).unwrap();
        }
        copy.copy_from(&booked);
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(copy, booked);
    assert_ne!(copy, empty);
    assert_eq!(copy.revision(&account()), Some(2));

    let counted = allocation_counter::measure(|| copy.copy_from(&empty));
    assert_eq!(counted.count_total, 0);
    assert_eq!(copy, empty);
}

#[test]
fn the_fact_has_a_fixed_size() {
    const fn copy<T: Copy>() {}
    copy::<PortfolioChange>();
    assert_eq!(size_of::<PortfolioChange>(), 312);
}
