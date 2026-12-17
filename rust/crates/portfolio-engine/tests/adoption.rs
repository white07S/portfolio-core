//! Adopting the positions an account already holds: who may, when, what is refused, and how
//! the books and a venue's report agree afterwards.

#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]

use std::time::Duration;

use cache::State;
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{EvidenceId, InstrumentId, StrategyTag};
use ids::{ExecutionPhase, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use market_data::SourceTag;
use money::{Currency, Price};
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use portfolio::{AdoptedLot, Adoption, ApplyError, Balance, Capacity, ReportedPosition};
use portfolio_engine::{
    AccountingError, AccountingInput, AccountingRefusal, AdoptionChange, AdoptionTerms, Alert,
    ConversionChange, FeeChange, ForeignClass, MovementChange, Output, PortfolioChange, PortfolioState,
    Refused, ReportEnd, ReportFinding, ReportResult, ReportRow, ReportSummary, Settings, accounting, fill,
    report_begin, report_continue, report_end, report_row,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};

const BOUND: SourceTag = SourceTag::new(1);
const UNBOUND: SourceTag = SourceTag::new(2);

fn settings(step: u64) -> Value {
    json!({
        "books": [{
            "venue": "XNAS", "account": "ACC-0001",
            "opening_cash": [{"currency": "USD", "scale": 2, "amount": "1000"}],
            "limits": {"positions": 4, "lots_per_position": 2, "currencies": 2},
            "accounting_sources": [
                {"source": 1, "kinds": ["adoption", "foreign_evidence"]},
                {"source": 2, "kinds": ["fee"]}
            ]
        }],
        "accounting_capacity": 8,
        "waiting_fee_capacity": 4,
        "fee_execution_grace": 1000,
        "report_max_age": 1000,
        "capacity": {"report_rows": 6, "comparison_step": step, "foreign_evidence": 2}
    })
}

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}
fn account() -> Scope {
    Scope::new("XNAS", "ACC-0001").unwrap()
}
fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}
fn acme() -> InstrumentId {
    InstrumentId::new("ACME").unwrap()
}
fn spec() -> InstrumentSpec {
    InstrumentSpec::new(
        Decimal::ONE,
        Decimal::ONE,
        Decimal::ZERO,
        usd(),
        PriceSign::Positive,
    )
    .unwrap()
}
fn lot(quantity: i64, cost: i64) -> AdoptedLot {
    AdoptedLot {
        quantity: Decimal::from(quantity),
        cost: Price::from_decimal(Decimal::from(cost)).unwrap(),
        opened_at: None,
    }
}
fn adoption(evidence: &str, owner: Option<StrategyTag>, lots: &[AdoptedLot]) -> AccountingInput {
    AccountingInput::Adoption(
        Adoption::new(account(), acme(), EvidenceId::new(evidence).unwrap(), owner, lots).unwrap(),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("full")]
struct Full;

#[derive(Default)]
struct Seen {
    adopted: Vec<AdoptionChange>,
    refused: Vec<AccountingRefusal>,
    alerts: Vec<Alert>,
    summaries: Vec<ReportSummary>,
}

impl Output for Seen {
    type Error = Full;
    fn booked(&mut self, _: PortfolioChange) -> Result<(), Full> {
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
    fn adopted(&mut self, change: AdoptionChange) -> Result<(), Full> {
        self.adopted.push(change);
        Ok(())
    }
    fn refused(&mut self, refused: Refused) -> Result<(), Full> {
        self.refused.push(refused.reason);
        Ok(())
    }
    fn alert(&mut self, _: Scope, alert: Alert) -> Result<(), Full> {
        self.alerts.push(alert);
        Ok(())
    }
    fn fee_timer(&mut self, _: u32, _: Option<Timestamp>) -> Result<(), Full> {
        Ok(())
    }
    fn report_finding(&mut self, _: ReportFinding) -> Result<(), Full> {
        Ok(())
    }
    fn reported(&mut self, summary: ReportSummary) -> Result<(), Full> {
        self.summaries.push(summary);
        Ok(())
    }
    fn report_pending(&mut self, _: CommandId, _: Scope) -> Result<(), Full> {
        Ok(())
    }
    fn report_timer(&mut self, _: u32, _: Timestamp) -> Result<(), Full> {
        Ok(())
    }
}

struct Account {
    state: PortfolioState,
    ledger: ExecutionLedger,
    seen: Seen,
    spec: InstrumentSpec,
}

impl Account {
    fn new() -> Self {
        Self::comparing_in_steps_of(64)
    }

    fn comparing_in_steps_of(step: u64) -> Self {
        let settings: Settings = serde_json::from_value(settings(step)).unwrap();
        Self {
            state: PortfolioState::try_new(&settings).unwrap(),
            ledger: ExecutionLedger::new(8, Duration::from_secs(60)).unwrap(),
            seen: Seen::default(),
            spec: spec(),
        }
    }

    fn take(
        &mut self,
        input: &AccountingInput,
        source: SourceTag,
        opening: bool,
        owner_registered: bool,
    ) -> Result<(), AccountingError<Full>> {
        let terms = AdoptionTerms {
            opening,
            spec: Some(&self.spec),
            owner_registered,
        };
        accounting(
            &mut self.state,
            input,
            source,
            at(10),
            &self.ledger,
            terms,
            &mut self.seen,
        )
    }

    /// From the bound source, in the opening, with no owner.
    fn adopt(&mut self, input: &AccountingInput) -> Result<(), AccountingError<Full>> {
        self.take(input, BOUND, true, false)
    }

    fn refusals(&mut self) -> Vec<AccountingRefusal> {
        std::mem::take(&mut self.seen.refused)
    }

    fn held(&self) -> Decimal {
        self.state
            .book(&account())
            .unwrap()
            .position(&acme())
            .map_or(Decimal::ZERO, portfolio::Position::quantity)
    }

    /// A complete report ended at `now`, observed at `cutoff`.
    fn report(&mut self, rows: &[ReportRow], cutoff: i64, now: i64) -> ReportResult {
        self.report_during(rows, cutoff, now, |_| ())
    }

    /// As [`Self::report`], with `between` run once the report has ended and before its
    /// comparison is carried on: with small steps, while it is under way.
    fn report_during(
        &mut self,
        rows: &[ReportRow],
        cutoff: i64,
        now: i64,
        between: impl FnOnce(&mut Self),
    ) -> ReportResult {
        let reported = self.seen.summaries.len();
        let id = CommandId::new(format!("report-{cutoff}")).unwrap();
        report_begin(&mut self.state, id, account(), at(cutoff), &mut self.seen).unwrap();
        for row in rows {
            report_row(&mut self.state, id, account(), row.clone(), &mut self.seen).unwrap();
        }
        let marker = ReportEnd {
            rows: u64::try_from(rows.len()).unwrap(),
            cutoff: at(cutoff),
            positions_complete: true,
            cash_complete: true,
            executions_complete: true,
        };
        report_end(
            &mut self.state,
            id,
            account(),
            marker,
            at(now),
            &self.ledger,
            &mut self.seen,
        )
        .unwrap();
        between(self);
        for _ in 0..64 {
            if self.seen.summaries.len() > reported {
                break;
            }
            report_continue(
                &mut self.state,
                id,
                account(),
                at(now),
                &self.ledger,
                &mut self.seen,
            )
            .unwrap();
        }
        self.seen.summaries.last().unwrap().result
    }
}

fn cash(amount: i64) -> ReportRow {
    ReportRow::Cash(Balance::new(Decimal::from(amount), usd()))
}
fn position(quantity: i64) -> ReportRow {
    ReportRow::Position(ReportedPosition {
        instrument: acme(),
        quantity: Decimal::from(quantity),
        currency: usd(),
    })
}

#[test]
fn an_adoption_sets_the_position_without_cash_or_profit_and_publishes_one_fact() {
    let mut account = Account::new();
    account
        .adopt(&adoption("holding-1", None, &[lot(3, 10), lot(2, 12)]))
        .unwrap();
    let book = account.state.book(&self::account()).unwrap();
    let held = book.position(&acme()).unwrap();
    assert_eq!(held.quantity(), Decimal::from(5));
    assert_eq!(held.realized_profit().amount(), Decimal::ZERO);
    assert_eq!(book.cash(), [Balance::new(Decimal::from(1000), usd())]);
    assert_eq!(account.state.revision(&self::account()), Some(1));
    let [fact] = account.seen.adopted.as_slice() else {
        panic!("one fact")
    };
    assert_eq!(
        (fact.quantity, fact.lots, fact.revision),
        (Decimal::from(5), 2, 1)
    );
    assert_eq!(fact.cost_basis.amount(), Decimal::from(54));
}

#[test]
fn only_a_source_bound_for_adoption_may_report_one() {
    let mut account = Account::new();
    account
        .take(&adoption("holding-1", None, &[lot(1, 10)]), UNBOUND, true, false)
        .unwrap();
    assert_eq!(account.refusals(), [AccountingRefusal::EvidenceMissing]);
    assert_eq!(account.held(), Decimal::ZERO);
}

#[test]
fn an_adoption_outside_the_opening_is_refused_with_a_code_of_its_own() {
    let mut account = Account::new();
    account
        .take(&adoption("holding-1", None, &[lot(1, 10)]), BOUND, false, false)
        .unwrap();
    assert_eq!(account.refusals(), [AccountingRefusal::OutsideOpening]);
    assert_eq!(account.held(), Decimal::ZERO);
    assert_eq!(account.state.revision(&self::account()), Some(0));
    assert!(account.seen.alerts.is_empty());
}

#[test]
fn an_owner_must_be_registered_and_nothing_changes_without() {
    let mut account = Account::new();
    let owned = adoption("holding-1", Some(StrategyTag(3)), &[lot(1, 10)]);
    account.take(&owned, BOUND, true, false).unwrap();
    assert_eq!(account.refusals(), [AccountingRefusal::UnknownOwner]);
    assert_eq!(account.held(), Decimal::ZERO);
    account.take(&owned, BOUND, true, true).unwrap();
    assert_eq!(account.held(), Decimal::ONE);
    assert_eq!(account.seen.adopted[0].owner, Some(StrategyTag(3)));
}

#[test]
fn an_instrument_the_set_does_not_have_is_refused() {
    let mut account = Account::new();
    let terms = AdoptionTerms {
        opening: true,
        spec: None,
        owner_registered: false,
    };
    accounting(
        &mut account.state,
        &adoption("holding-1", None, &[lot(1, 10)]),
        BOUND,
        at(10),
        &account.ledger,
        terms,
        &mut account.seen,
    )
    .unwrap();
    assert_eq!(account.refusals(), [AccountingRefusal::UnknownInstrument]);
}

#[test]
fn invalid_lots_are_refused() {
    let mut account = Account::new();
    for lots in [vec![lot(0, 10)], vec![lot(1, 10), lot(-1, 10)]] {
        account.adopt(&adoption("holding-1", None, &lots)).unwrap();
        assert_eq!(account.refusals(), [AccountingRefusal::InvalidAdoption]);
    }
}

#[test]
fn further_adoptions_of_an_instrument_append_until_the_lot_limit() {
    let mut account = Account::new();
    account
        .adopt(&adoption("holding-1", None, &[lot(2, 10)]))
        .unwrap();
    account
        .adopt(&adoption("holding-2", None, &[lot(1, 11)]))
        .unwrap();
    assert!(account.refusals().is_empty());
    assert_eq!(account.held(), Decimal::from(3));
    assert_eq!(account.seen.adopted.len(), 2);
    assert_eq!(account.seen.adopted[1].lots, 2);
    // Two lots are held and two are allowed.
    let result = account.adopt(&adoption("holding-3", None, &[lot(1, 12)]));
    assert!(matches!(
        result,
        Err(AccountingError::Book(ApplyError::CapacityReached(Capacity::Lots)))
    ));
    assert_eq!(account.held(), Decimal::from(3));
}

#[test]
fn an_identical_redelivery_is_a_duplicate_and_another_content_a_conflict() {
    let mut account = Account::new();
    let held = adoption("holding-1", None, &[lot(2, 10)]);
    account.adopt(&held).unwrap();
    account.adopt(&held).unwrap();
    assert_eq!(account.refusals(), [AccountingRefusal::Duplicate]);
    assert_eq!(account.state.revision(&self::account()), Some(1));
    assert!(account.seen.alerts.is_empty());
    account
        .adopt(&adoption("holding-1", None, &[lot(3, 10)]))
        .unwrap();
    assert_eq!(account.refusals(), [AccountingRefusal::Conflict]);
    assert_eq!(account.seen.alerts, [Alert::Conflict]);
    assert_eq!(account.held(), Decimal::TWO);
}

#[test]
fn more_lots_than_the_book_holds_fail_the_turn_with_the_capacity_code() {
    let mut account = Account::new();
    let result = account.adopt(&adoption(
        "holding-1",
        None,
        &[lot(1, 10), lot(1, 11), lot(1, 12)],
    ));
    assert!(matches!(
        result,
        Err(AccountingError::Book(ApplyError::CapacityReached(Capacity::Lots)))
    ));
    assert_eq!(account.held(), Decimal::ZERO);
    assert_eq!(account.state.revision(&self::account()), Some(0));
}

#[test]
fn a_report_that_equals_the_adopted_position_agrees_and_one_that_differs_does_not() {
    let mut account = Account::new();
    account
        .adopt(&adoption("holding-1", None, &[lot(3, 10)]))
        .unwrap();
    assert_eq!(
        account.report(&[position(3), cash(1000)], 20, 21),
        ReportResult::Agreed
    );
    assert!(account.state.reconciled_since(&self::account(), at(0)));
    assert_eq!(
        account.report(&[position(2), cash(1000)], 30, 31),
        ReportResult::Differs
    );
    assert!(!account.state.reconciled_since(&self::account(), at(25)));
}

#[test]
fn an_execution_from_before_the_adoption_is_foreign_unless_classified_as_pre_adopted() {
    let mut account = Account::new();
    account
        .adopt(&adoption("holding-1", None, &[lot(3, 10)]))
        .unwrap();
    let old = Execution {
        scope: self::account(),
        instrument: acme(),
        client_order_id: ClientOrderId::new("order-0").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new("exec-old").unwrap(),
            quantity: spec().quantity(Decimal::from(3)).unwrap(),
            price: spec().price(Decimal::TEN).unwrap(),
            executed_at: at(1),
        },
        currency: usd(),
    };
    let rows = [position(3), cash(1000), ReportRow::Execution(old)];
    assert_eq!(account.report(&rows, 20, 21), ReportResult::Differs);
    let classified = AccountingInput::Classification(portfolio_engine::Classification {
        scope: self::account(),
        execution: ExecutionId::new("exec-old").unwrap(),
        class: ForeignClass::PreAdopted,
        evidence: EvidenceId::new("classified-1").unwrap(),
    });
    account.adopt(&classified).unwrap();
    assert_eq!(account.report(&rows, 30, 31), ReportResult::Agreed);
    assert_eq!(account.seen.summaries.last().unwrap().pre_adopted, 1);
}

#[test]
fn an_adoption_makes_an_earlier_agreement_out_of_date() {
    let mut account = Account::new();
    assert_eq!(account.report(&[cash(1000)], 20, 21), ReportResult::Agreed);
    account
        .adopt(&adoption("holding-1", None, &[lot(3, 10)]))
        .unwrap();
    assert!(!account.state.reconciled_since(&self::account(), at(0)));
}

#[test]
fn an_adoption_while_a_comparison_is_under_way_ends_it_unaligned() {
    let mut account = Account::comparing_in_steps_of(1);
    let result = account.report_during(&[position(3), cash(1000)], 20, 21, |account| {
        account
            .adopt(&adoption("holding-1", None, &[lot(3, 10)]))
            .unwrap();
    });
    assert_eq!(result, ReportResult::Unaligned);
    assert!(!account.state.reconciled_since(&self::account(), at(0)));
}

#[test]
fn an_instrument_a_fill_has_been_booked_on_is_refused_as_held() {
    let mut account = Account::new();
    let execution = Execution {
        scope: self::account(),
        instrument: acme(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new("exec-1").unwrap(),
            quantity: spec().quantity(Decimal::from(2)).unwrap(),
            price: spec().price(Decimal::TEN).unwrap(),
            executed_at: at(1),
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
    let mut ledger = ExecutionLedger::new(8, Duration::from_secs(60)).unwrap();
    ledger.restore(at(0), []).unwrap();
    let Admission::New(new) = ledger.admit(execution, at(1)).unwrap() else {
        unreachable!("the execution is new")
    };
    fill(&mut account.state, new, &mut order, at(1), &mut account.seen).unwrap();
    let revision = account.state.revision(&self::account());
    account
        .adopt(&adoption("holding-1", None, &[lot(1, 10)]))
        .unwrap();
    assert_eq!(account.refusals(), [AccountingRefusal::PositionHeld]);
    assert_eq!(account.held(), Decimal::from(2));
    assert_eq!(account.state.revision(&self::account()), revision);
    assert!(account.seen.adopted.is_empty());
}
