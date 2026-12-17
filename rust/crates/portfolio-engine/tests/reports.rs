//! The report lifecycle of one account: staging, alignment with the book, late inputs, expiry,
//! differences and recorded evidence about unknown executions.

#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]

use std::time::Duration;

use cache::State;
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{EvidenceId, ExecutionPhase, FeeId, InstrumentId, MovementId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use market_data::SourceTag;
use money::Currency;
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use portfolio::{Balance, CashConversion, CashMovement, ExecutionFee, MovementKind, Unattributed};
use portfolio_engine::{
    AccountingInput, AccountingRefusal, AdoptionChange, AdoptionTerms, Alert, Classification,
    ConversionChange, Defect, Difference, FeeChange, ForeignClass, MovementChange, Output, PortfolioChange,
    PortfolioState, Refused, ReportEnd, ReportFault, ReportFinding, ReportResult, ReportRow, ReportSummary,
    ReportedPosition, Settings, SettingsError, accounting, fee_timer, fill, report_begin, report_continue,
    report_end, report_row, report_timer,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};

const SOURCE: SourceTag = SourceTag::new(1);

fn settings(step: usize) -> Value {
    let book = |account: &str, kinds: &[&str]| {
        json!({
            "venue": "XNAS", "account": account,
            "opening_cash": [
                {"currency": "USD", "scale": 2, "amount": "1000"},
                {"currency": "EUR", "scale": 2, "amount": "0"}
            ],
            "limits": {"positions": 4, "lots_per_position": 4, "currencies": 2},
            "accounting_sources": [{"source": 1, "kinds": kinds}]
        })
    };
    json!({
        "books": [
            book("ACC-0001", &["fee", "deposit", "foreign_evidence", "conversion"]),
            book("ACC-0002", &["fee", "deposit", "foreign_evidence"])
        ],
        "accounting_capacity": 8,
        "waiting_fee_capacity": 4,
        "fee_execution_grace": 1000,
        "report_max_age": 1000,
        "capacity": {"report_rows": 6, "comparison_step": step, "foreign_evidence": 2}
    })
}

fn parse(value: Value) -> Settings {
    serde_json::from_value(value).unwrap()
}

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn account() -> Scope {
    Scope::new("XNAS", "ACC-0001").unwrap()
}

fn other() -> Scope {
    Scope::new("XNAS", "ACC-0002").unwrap()
}

fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

fn cash(amount: i64) -> ReportRow {
    ReportRow::Cash(Balance::new(Decimal::from(amount), usd()))
}

fn instrument(name: &str) -> InstrumentId {
    InstrumentId::new(name).unwrap()
}

fn position(name: &str, quantity: i64) -> ReportRow {
    ReportRow::Position(ReportedPosition {
        instrument: instrument(name),
        quantity: Decimal::from(quantity),
        currency: usd(),
    })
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

/// One lot of `ACME` bought at 10.
fn execution(id: &str, scope: Scope, executed_at: i64) -> Execution {
    Execution {
        scope,
        instrument: instrument("ACME"),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: spec().quantity(Decimal::ONE).unwrap(),
            price: spec().price(Decimal::TEN).unwrap(),
            executed_at: at(executed_at),
        },
        currency: usd(),
    }
}

fn fee(id: &str, execution: &str, amount: i64, effective_at: i64) -> AccountingInput {
    AccountingInput::Fee(
        ExecutionFee::new(
            account(),
            FeeId::new(id).unwrap(),
            ExecutionId::new(execution).unwrap(),
            Balance::new(Decimal::from(amount), usd()),
            at(effective_at),
            EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap(),
    )
}

fn deposit(id: &str, amount: i64, effective_at: i64) -> AccountingInput {
    AccountingInput::Movement(
        CashMovement::new(
            account(),
            MovementId::new(id).unwrap(),
            MovementKind::Deposit,
            Balance::new(Decimal::from(amount), usd()),
            at(effective_at),
            EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap(),
    )
}

fn conversion(scope: Scope, id: &str, bought: (i64, &str), effective_at: i64) -> AccountingInput {
    let (amount, code) = bought;
    AccountingInput::Conversion(
        CashConversion::new(
            scope,
            MovementId::new(id).unwrap(),
            Balance::new(Decimal::from(-amount), usd()),
            Balance::new(Decimal::from(amount), Currency::new(code, 2).unwrap()),
            at(effective_at),
            EvidenceId::new("statement-1").unwrap(),
        )
        .unwrap(),
    )
}

fn evidence(execution: &str, class: ForeignClass) -> AccountingInput {
    AccountingInput::Classification(Classification {
        scope: account(),
        execution: ExecutionId::new(execution).unwrap(),
        class,
        evidence: EvidenceId::new("record-1").unwrap(),
    })
}

fn request(number: u32) -> CommandId {
    CommandId::new(format!("report-{number}")).unwrap()
}

/// Everything the engine emitted, in room reserved up front.
#[derive(Debug)]
struct Seen {
    summaries: Vec<ReportSummary>,
    findings: Vec<Difference>,
    alerts: Vec<(Scope, Alert)>,
    refused: Vec<AccountingRefusal>,
    conversions: Vec<ConversionChange>,
    pending: u32,
    timer: Option<(u32, Timestamp)>,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            summaries: Vec::with_capacity(32),
            findings: Vec::with_capacity(32),
            alerts: Vec::with_capacity(32),
            refused: Vec::with_capacity(32),
            conversions: Vec::with_capacity(32),
            pending: 0,
            timer: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("full")]
struct Full;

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
    fn conversion(&mut self, change: ConversionChange) -> Result<(), Full> {
        self.conversions.push(change);
        Ok(())
    }
    fn adopted(&mut self, _: AdoptionChange) -> Result<(), Full> {
        Ok(())
    }
    fn refused(&mut self, refused: Refused) -> Result<(), Full> {
        self.refused.push(refused.reason);
        Ok(())
    }
    fn alert(&mut self, scope: Scope, alert: Alert) -> Result<(), Full> {
        self.alerts.push((scope, alert));
        Ok(())
    }
    fn fee_timer(&mut self, _: u32, _: Option<Timestamp>) -> Result<(), Full> {
        Ok(())
    }
    fn report_finding(&mut self, finding: ReportFinding) -> Result<(), Full> {
        self.findings.push(finding.difference);
        Ok(())
    }
    fn reported(&mut self, summary: ReportSummary) -> Result<(), Full> {
        self.summaries.push(summary);
        Ok(())
    }
    fn report_pending(&mut self, _: CommandId, _: Scope) -> Result<(), Full> {
        self.pending += 1;
        Ok(())
    }
    fn report_timer(&mut self, book: u32, deadline: Timestamp) -> Result<(), Full> {
        self.timer = Some((book, deadline));
        Ok(())
    }
}

/// The partition, the execution ledger and the order whose fills are booked.
struct Account {
    state: PortfolioState,
    ledger: ExecutionLedger,
    order: Order,
    seen: Seen,
    number: u32,
}

impl Account {
    fn new() -> Self {
        Self::stepping(64)
    }

    fn stepping(step: usize) -> Self {
        let order = Order::new(&PlaceOrder::new(
            CommandId::new("command-1").unwrap(),
            ClientOrderId::new("order-1").unwrap(),
            account(),
            instrument("ACME"),
            OrderSide::Buy,
            spec().quantity(Decimal::from(100)).unwrap(),
            None,
            PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            1_000,
        ));
        Self {
            state: PortfolioState::try_new(&parse(settings(step))).unwrap(),
            ledger: ExecutionLedger::new(8, Duration::from_secs(60)).unwrap(),
            order,
            seen: Seen::default(),
            number: 0,
        }
    }

    fn fill(&mut self, id: &str, executed_at: i64, now: i64) {
        let admitted = self
            .ledger
            .admit(execution(id, account(), executed_at), at(now))
            .unwrap();
        let Admission::New(new) = admitted else {
            unreachable!("a duplicate")
        };
        fill(&mut self.state, new, &mut self.order, at(now), &mut self.seen).unwrap();
    }

    fn input(&mut self, input: &AccountingInput, now: i64) {
        accounting(
            &mut self.state,
            input,
            SOURCE,
            at(now),
            &self.ledger,
            AdoptionTerms::default(),
            &mut self.seen,
        )
        .unwrap();
    }

    fn begin(&mut self, scope: Scope, now: i64) -> CommandId {
        self.number += 1;
        let id = request(self.number);
        report_begin(&mut self.state, id, scope, at(now), &mut self.seen).unwrap();
        id
    }

    fn rows(&mut self, id: CommandId, scope: Scope, rows: &[ReportRow]) {
        for row in rows {
            report_row(&mut self.state, id, scope, row.clone(), &mut self.seen).unwrap();
        }
    }

    fn end(&mut self, id: CommandId, scope: Scope, marker: ReportEnd, now: i64) {
        report_end(
            &mut self.state,
            id,
            scope,
            marker,
            at(now),
            &self.ledger,
            &mut self.seen,
        )
        .unwrap();
    }

    fn resume(&mut self, id: CommandId, now: i64) {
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

    /// A complete report asked for, answered and ended at `now`, observed at `cutoff`.
    fn report(&mut self, rows: &[ReportRow], cutoff: i64, now: i64) -> ReportResult {
        let id = self.begin(account(), cutoff);
        self.rows(id, account(), rows);
        self.end(id, account(), marker(rows.len(), cutoff), now);
        self.result()
    }

    fn result(&self) -> ReportResult {
        self.seen.summaries.last().unwrap().result
    }

    fn reconciled(&self) -> bool {
        self.state.reconciled_since(&account(), at(0))
    }
}

fn marker(rows: usize, cutoff: i64) -> ReportEnd {
    ReportEnd {
        rows: u64::try_from(rows).unwrap(),
        cutoff: at(cutoff),
        positions_complete: true,
        cash_complete: true,
        executions_complete: true,
    }
}

/// The book after one fill of `ACME` at 10.
fn held() -> [ReportRow; 2] {
    [position("ACME", 1), cash(990)]
}

#[test]
fn left_out_requires_each_contract_once_even_when_quantities_are_equal() {
    let first = portfolio::LeftOut {
        conid: 3003,
        currency: usd(),
        quantity: Decimal::from(1_000_000),
    };
    let second = portfolio::LeftOut { conid: 2002, ..first };
    let mut config = parse(settings(64));
    config.books[0].left_out = vec![first, second];
    let mut subject = Account::new();
    subject.state = PortfolioState::try_new(&config).unwrap();
    let a = ReportRow::LeftOut(first);
    let b = ReportRow::LeftOut(second);
    assert_eq!(
        subject.report(&[a.clone(), b, cash(1_000)], 10, 11),
        ReportResult::Agreed
    );
    assert!(subject.reconciled());
    assert_eq!(
        subject.report(&[a.clone(), a, cash(1_000)], 20, 21),
        ReportResult::Differs
    );
    assert!(!subject.reconciled());
    assert_eq!(subject.seen.findings, [Difference::LeftOutMismatch]);
    assert_eq!(
        subject.seen.alerts,
        [(account(), Alert::Report(ReportFault::LeftOutMismatch))]
    );
}

#[test]
fn a_left_out_trade_voids_agreement_even_before_the_report_ends() {
    let holding = portfolio::LeftOut {
        conid: 3003,
        currency: usd(),
        quantity: Decimal::ONE,
    };
    let mut config = parse(settings(64));
    config.books[0].left_out.push(holding);
    let mut subject = Account::new();
    subject.state = PortfolioState::try_new(&config).unwrap();
    assert_eq!(
        subject.report(&[ReportRow::LeftOut(holding), cash(1_000)], 10, 11),
        ReportResult::Agreed
    );
    let id = subject.begin(account(), 20);
    subject.rows(id, account(), &[ReportRow::LeftOutTraded, cash(1_000)]);
    assert!(!subject.reconciled());
    assert_eq!(
        subject.seen.alerts,
        [(account(), Alert::Report(ReportFault::LeftOutTraded))]
    );
    subject.end(id, account(), marker(2, 20), 21);
    assert_eq!(subject.result(), ReportResult::Differs);
    assert_eq!(
        subject.seen.findings,
        [Difference::LeftOutTraded, Difference::LeftOutMismatch]
    );
}

#[test]
fn a_left_out_trade_is_reported_once_even_with_a_duplicate_row() {
    let holding = portfolio::LeftOut {
        conid: 3003,
        currency: usd(),
        quantity: Decimal::ONE,
    };
    let mut config = parse(settings(64));
    config.books[0].left_out.push(holding);
    for trades_before_duplicate in 0..=3 {
        let mut subject = Account::new();
        subject.state = PortfolioState::try_new(&config).unwrap();
        let mut rows = vec![ReportRow::LeftOut(holding), cash(1_000)];
        rows.extend(std::iter::repeat_n(ReportRow::LeftOutTraded, 3));
        rows.insert(2 + trades_before_duplicate, cash(1_000));

        assert_eq!(
            subject.report(&rows, 10, 11),
            ReportResult::Defective(Defect::DuplicateRow)
        );
        assert_eq!(subject.seen.findings, [Difference::LeftOutTraded]);
        let trade = (account(), Alert::Report(ReportFault::LeftOutTraded));
        let duplicate = (
            account(),
            Alert::Report(ReportFault::Defective(Defect::DuplicateRow)),
        );
        let expected = if trades_before_duplicate == 0 {
            [duplicate, trade]
        } else {
            [trade, duplicate]
        };
        assert_eq!(subject.seen.alerts, expected);
    }
}

#[test]
fn a_complete_report_that_matches_the_book_agrees() {
    let mut subject = Account::new();
    subject.fill("exec-1", 5, 5);
    assert!(!subject.reconciled());
    assert_eq!(subject.report(&held(), 10, 11), ReportResult::Agreed);
    assert!(subject.state.reconciled_since(&account(), at(9)));
    // Only a cutoff after the given time answers.
    assert!(!subject.state.reconciled_since(&account(), at(10)));
    // Another account's report answers nothing for this one, and the reverse.
    assert!(!subject.state.reconciled_since(&other(), at(0)));
    assert!(subject.seen.alerts.is_empty());
    assert_eq!(subject.seen.timer, Some((0, at(1010))));
    assert_eq!(subject.seen.summaries[0].revision, 1);
}

#[test]
fn omission_means_zero_only_in_a_complete_report() {
    let mut subject = Account::new();
    subject.fill("exec-1", 5, 5);
    // Nothing listed: the position and the cash are both differences.
    assert_eq!(subject.report(&[], 10, 11), ReportResult::Differs);
    assert_eq!(subject.seen.findings.len(), 2);
    // One halt for the report.
    assert_eq!(
        subject.seen.alerts,
        [(account(), Alert::Report(ReportFault::PositionMismatch))]
    );
    assert!(!subject.reconciled());
}

#[test]
fn differences_are_found_in_both_directions() {
    let mut subject = Account::new();
    subject.fill("exec-1", 5, 5);
    let eur = Balance::new(Decimal::from(3), Currency::new("EUR", 2).unwrap());
    let rows = [position("OTHER", 2), cash(1_000), ReportRow::Cash(eur)];
    assert_eq!(subject.report(&rows, 10, 11), ReportResult::Differs);
    let found = &subject.seen.findings;
    assert_eq!(found.len(), 4, "{found:?}");
    assert!(found.contains(&Difference::Position {
        instrument: instrument("ACME"),
        book: Decimal::ONE,
        venue: Decimal::ZERO,
    }));
    assert!(found.contains(&Difference::Position {
        instrument: instrument("OTHER"),
        book: Decimal::ZERO,
        venue: Decimal::TWO,
    }));
    assert_eq!(subject.seen.summaries[0].differences, 4);
}

#[test]
fn an_incomplete_or_missing_report_concludes_nothing() {
    let rows = held();
    let complete = marker(2, 10);
    let cases = [
        ReportEnd {
            positions_complete: false,
            ..complete
        },
        ReportEnd {
            cash_complete: false,
            ..complete
        },
        ReportEnd {
            executions_complete: false,
            ..complete
        },
        ReportEnd { rows: 3, ..complete },
        // Observed before the report was asked for.
        ReportEnd {
            cutoff: at(9),
            ..complete
        },
    ];
    for marker in cases {
        let mut subject = Account::new();
        subject.fill("exec-1", 5, 5);
        let id = subject.begin(account(), 10);
        subject.rows(id, account(), &rows);
        subject.end(id, account(), marker, 11);
        assert_eq!(subject.result(), ReportResult::Incomplete, "{marker:?}");
        assert!(!subject.reconciled() && subject.seen.alerts.is_empty());
        assert_eq!(subject.seen.timer, None);
    }

    // More rows than the capacity.
    let mut subject = Account::new();
    let many: Vec<_> = (0..7).map(|n| position(&format!("I{n}"), 0)).collect();
    assert_eq!(subject.report(&many, 10, 11), ReportResult::Incomplete);

    // A second request while the first has not ended.
    let first = subject.begin(account(), 20);
    subject.begin(account(), 30);
    assert_eq!(subject.result(), ReportResult::Missing);
    assert_eq!(subject.seen.summaries.last().unwrap().request_id, first);
    // The superseded end changes nothing.
    let before = subject.seen.summaries.len();
    subject.end(first, account(), marker(0, 31), 31);
    assert_eq!(subject.seen.summaries.len(), before);
    assert!(!subject.reconciled());
}

#[test]
fn a_defective_report_halts_the_account_at_the_defective_row() {
    let foreign_scope = ReportRow::Execution(execution("exec-1", other(), 1));
    let scales = [
        cash(1_000),
        ReportRow::Position(ReportedPosition {
            instrument: instrument("ACME"),
            quantity: Decimal::ONE,
            currency: Currency::new("USD", 3).unwrap(),
        }),
    ];
    let cases = [
        (vec![cash(1), cash(2)], Defect::DuplicateRow),
        (
            vec![position("ACME", 1), position("ACME", 1)],
            Defect::DuplicateRow,
        ),
        (vec![foreign_scope], Defect::ForeignScope),
        (scales.to_vec(), Defect::Currency),
    ];
    for (rows, defect) in cases {
        let mut subject = Account::new();
        let id = subject.begin(account(), 10);
        subject.rows(id, account(), &rows);
        assert_eq!(
            subject.seen.alerts,
            [(account(), Alert::Report(ReportFault::Defective(defect)))]
        );
        subject.end(id, account(), marker(rows.len(), 10), 11);
        assert_eq!(subject.result(), ReportResult::Defective(defect));
        assert!(!subject.reconciled());
    }
}

#[test]
fn an_unknown_execution_is_foreign_until_recorded_evidence_classifies_it() {
    let rows = [
        cash(1_000),
        ReportRow::Execution(execution("exec-8", account(), 1)),
        ReportRow::Execution(execution("exec-9", account(), 1)),
    ];
    let mut subject = Account::new();
    assert_eq!(subject.report(&rows, 10, 11), ReportResult::Differs);
    assert_eq!(
        subject.seen.alerts,
        [(account(), Alert::Report(ReportFault::ForeignExecution))]
    );

    subject.input(&evidence("exec-8", ForeignClass::Excluded), 12);
    subject.input(&evidence("exec-9", ForeignClass::PreAdopted), 12);
    subject.seen.findings.clear();
    assert_eq!(subject.report(&rows, 20, 21), ReportResult::Agreed);
    let summary = subject.seen.summaries.last().unwrap();
    assert_eq!(
        (summary.excluded, summary.pre_adopted, summary.differences),
        (1, 1, 0)
    );
    assert_eq!(subject.seen.findings.len(), 2);

    // The same evidence again is a duplicate; another decision is a conflict.
    subject.seen.alerts.clear();
    subject.input(&evidence("exec-8", ForeignClass::Excluded), 22);
    subject.input(&evidence("exec-8", ForeignClass::PreAdopted), 22);
    assert_eq!(
        subject.seen.refused,
        [AccountingRefusal::Duplicate, AccountingRefusal::Conflict]
    );
    assert_eq!(subject.seen.alerts, [(account(), Alert::Conflict)]);

    // Evidence excuses the execution only, never a difference.
    let short = [cash(999), ReportRow::Execution(execution("exec-8", account(), 1))];
    assert_eq!(subject.report(&short, 30, 31), ReportResult::Differs);

    // The table is bounded and evicts nothing.
    let full = accounting(
        &mut subject.state,
        &evidence("exec-7", ForeignClass::Excluded),
        SOURCE,
        at(32),
        &subject.ledger,
        AdoptionTerms::default(),
        &mut subject.seen,
    );
    assert!(matches!(
        full,
        Err(portfolio_engine::AccountingError::EvidenceFull)
    ));
}

fn by_hand(id: &str, executed_at: i64) -> ReportRow {
    ReportRow::Unattributed(Unattributed {
        execution_id: ids::ExecutionId::new(id).unwrap(),
        executed_at: at(executed_at),
    })
}

#[test]
fn an_unattributed_execution_is_foreign_until_a_classification_names_its_id() {
    let rows = [cash(1_000), by_hand("hand-1", 1)];
    let mut subject = Account::new();
    assert_eq!(subject.report(&rows, 10, 11), ReportResult::Differs);
    assert_eq!(
        subject.seen.alerts,
        [(account(), Alert::Report(ReportFault::ForeignExecution))]
    );
    assert_eq!(
        *subject.seen.findings.last().unwrap(),
        Difference::Foreign {
            execution: ids::ExecutionId::new("hand-1").unwrap()
        }
    );
    // The same execution in a later report is judged the same way.
    subject.seen.alerts.clear();
    assert_eq!(subject.report(&rows, 20, 21), ReportResult::Differs);
    assert_eq!(subject.seen.alerts.len(), 1);

    subject.input(&evidence("hand-1", ForeignClass::Excluded), 22);
    subject.seen.findings.clear();
    assert_eq!(subject.report(&rows, 30, 31), ReportResult::Agreed);
    assert_eq!(subject.report(&rows, 40, 41), ReportResult::Agreed);
    let summary = subject.seen.summaries.last().unwrap();
    assert_eq!((summary.excluded, summary.differences), (1, 0));
    assert_eq!(
        *subject.seen.findings.last().unwrap(),
        Difference::Excluded {
            execution: ids::ExecutionId::new("hand-1").unwrap()
        }
    );
    // The account's own values still have to agree.
    assert_eq!(
        subject.report(&[cash(999), by_hand("hand-1", 1)], 50, 51),
        ReportResult::Differs
    );
}

#[test]
fn a_classified_unattributed_execution_books_nothing() {
    for class in [ForeignClass::Excluded, ForeignClass::PreAdopted] {
        let mut subject = Account::new();
        subject.fill("exec-1", 5, 5);
        subject.input(&evidence("hand-1", class), 6);
        let book = subject.state.book(&account()).unwrap().clone();
        let revision = subject.state.revision(&account());
        let mut rows = held().to_vec();
        rows.push(by_hand("hand-1", 7));
        assert_eq!(subject.report(&rows, 10, 11), ReportResult::Agreed);
        let summary = subject.seen.summaries.last().unwrap();
        let expected = match class {
            ForeignClass::Excluded => (1, 0),
            ForeignClass::PreAdopted => (0, 1),
        };
        assert_eq!((summary.excluded, summary.pre_adopted), expected);
        assert_eq!(subject.state.book(&account()).unwrap(), &book);
        assert_eq!(subject.state.revision(&account()), revision);
    }
}

#[test]
fn an_unattributed_execution_the_ledger_holds_differs_whatever_the_evidence() {
    for classified in [false, true] {
        let mut subject = Account::new();
        subject.fill("exec-1", 5, 5);
        if classified {
            subject.input(&evidence("exec-1", ForeignClass::Excluded), 6);
        }
        let mut rows = held().to_vec();
        rows.push(by_hand("exec-1", 5));
        assert_eq!(subject.report(&rows, 10, 11), ReportResult::Differs);
        assert_eq!(
            subject.seen.alerts,
            [(account(), Alert::Report(ReportFault::ForeignExecution))]
        );
    }
}

#[test]
fn an_unattributed_execution_is_a_row_of_its_id_alone() {
    let mut subject = Account::new();
    let id = subject.begin(account(), 10);
    subject.rows(
        id,
        account(),
        &[cash(1_000), by_hand("hand-1", 1), by_hand("hand-1", 2)],
    );
    assert_eq!(
        subject.seen.alerts,
        [(
            account(),
            Alert::Report(ReportFault::Defective(Defect::DuplicateRow))
        )]
    );
}

#[test]
fn a_conflicting_execution_id_is_a_difference() {
    let mut subject = Account::new();
    subject.fill("exec-1", 5, 5);
    let mut changed = execution("exec-1", account(), 5);
    changed.fill.price = spec().price(Decimal::from(11)).unwrap();
    let rows = [position("ACME", 1), cash(990), ReportRow::Execution(changed)];
    assert_eq!(subject.report(&rows, 10, 11), ReportResult::Differs);
    assert_eq!(
        subject.seen.findings,
        [Difference::ConflictingExecution {
            execution: ExecutionId::new("exec-1").unwrap()
        }]
    );
}

#[test]
fn a_book_with_a_fact_after_the_cutoff_is_unaligned() {
    let mut subject = Account::new();
    let id = subject.begin(account(), 10);
    subject.fill("exec-1", 11, 11);
    subject.rows(id, account(), &[cash(1_000)]);
    subject.end(id, account(), marker(1, 10), 12);
    assert_eq!(subject.result(), ReportResult::Unaligned);
    assert!(subject.seen.alerts.is_empty() && subject.seen.findings.is_empty());
    assert!(!subject.reconciled());
}

/// The report grace of a waiting fee: the history is short of the cutoff until the execution
/// and the fee are booked, and that alone neither halts the account nor releases a halt.
#[test]
fn a_waiting_fee_by_the_cutoff_leaves_the_report_unaligned_until_it_is_booked() {
    let mut subject = Account::new();
    subject.input(&fee("fee-1", "exec-1", 3, 5), 6);
    // The venue has booked both; the cash it reports is 987 and the book's is 1000.
    let rows = [position("ACME", 1), cash(987)];
    // Neither the position nor the unbooked fill's cost is the fee's doing.
    assert_eq!(subject.report(&rows, 10, 11), ReportResult::Unaligned);
    assert_eq!(subject.seen.findings.len(), 2);
    subject.seen.alerts.clear();
    subject.seen.findings.clear();

    assert_eq!(subject.report(&[cash(997)], 20, 21), ReportResult::Unaligned);
    assert!(subject.seen.alerts.is_empty() && subject.seen.findings.is_empty());
    assert!(!subject.reconciled());
    assert_eq!(subject.seen.timer, None);

    // An overdue fee is no different here: its own halt governs.
    fee_timer(&mut subject.state, 0, at(1_006), &mut subject.seen).unwrap();
    assert_eq!(subject.seen.alerts, [(account(), Alert::FeeOverdue)]);
    subject.seen.alerts.clear();
    assert_eq!(
        subject.report(&[cash(997)], 1_007, 1_008),
        ReportResult::Unaligned
    );
    assert!(subject.seen.alerts.is_empty() && !subject.reconciled());

    subject.fill("exec-1", 5, 1_009);
    // The fill cost 10 and the fee 3: the book now has the 987 the venue reports.
    assert_eq!(subject.report(&rows, 1_010, 1_011), ReportResult::Agreed);
    assert!(subject.reconciled());
}

#[test]
fn a_waiting_fee_excuses_a_cash_difference_up_to_its_amount_and_no_further() {
    // The fees waiting on a book of 1000, and venue cash within and beyond what they explain.
    let cases: [(&[i64], &[i64], &[i64]); 2] = [
        (&[3], &[1_000, 999, 997], &[1_001, 996, 0]),
        // Two fees explain up to their sum.
        (&[3, 4], &[997, 993], &[992]),
    ];
    for (fees, within, beyond) in cases {
        for (venue, explained) in within
            .iter()
            .map(|&venue| (venue, true))
            .chain(beyond.iter().map(|&venue| (venue, false)))
        {
            let mut subject = Account::new();
            for (number, &amount) in fees.iter().enumerate() {
                let (id, execution_id) = (format!("fee-{number}"), format!("exec-{number}"));
                subject.input(&fee(&id, &execution_id, amount, 5), 6);
            }
            assert_eq!(subject.report(&[cash(venue)], 10, 11), ReportResult::Unaligned);
            let expected: &[(Scope, Alert)] = if explained {
                &[]
            } else {
                &[(account(), Alert::Report(ReportFault::CashMismatch))]
            };
            assert_eq!(subject.seen.alerts, expected, "{fees:?} against {venue}");
            assert_eq!(subject.seen.findings.len(), expected.len());
        }
    }
}

#[test]
fn a_waiting_fee_after_the_cutoff_does_not_hold_up_a_report() {
    let mut subject = Account::new();
    subject.input(&fee("fee-1", "exec-1", 3, 12), 13);
    assert_eq!(subject.report(&[cash(1_000)], 10, 14), ReportResult::Agreed);
}

#[test]
fn a_late_input_makes_an_agreement_out_of_date() {
    // Each is effective before the cutoff of 10 and arrives after the agreement.
    let late: [fn(&mut Account); 5] = [
        |subject| subject.input(&fee("fee-1", "exec-1", 1, 9), 20),
        |subject| subject.input(&fee("fee-2", "exec-9", 1, 10), 20),
        |subject| subject.input(&deposit("move-1", 5, 9), 20),
        |subject| subject.fill("exec-2", 10, 20),
        |subject| subject.input(&conversion(account(), "fx-1", (5, "EUR"), 9), 20),
    ];
    // The same, effective after the cutoff: the agreement as of the cutoff stands.
    let later: [fn(&mut Account); 5] = [
        |subject| subject.input(&fee("fee-1", "exec-1", 1, 11), 20),
        |subject| subject.input(&fee("fee-2", "exec-9", 1, 11), 20),
        |subject| subject.input(&deposit("move-1", 5, 11), 20),
        |subject| subject.fill("exec-2", 11, 20),
        |subject| subject.input(&conversion(account(), "fx-1", (5, "EUR"), 11), 20),
    ];
    for (inputs, stands) in [(late, false), (later, true)] {
        for (index, input) in inputs.into_iter().enumerate() {
            let mut subject = Account::new();
            subject.fill("exec-1", 5, 5);
            assert_eq!(subject.report(&held(), 10, 11), ReportResult::Agreed);
            input(&mut subject);
            assert_eq!(subject.reconciled(), stands, "case {index}");
        }
    }
}

#[test]
fn a_conversion_is_published_once_at_the_books_revision_and_a_conflict_halts() {
    let mut subject = Account::new();
    subject.input(&conversion(account(), "fx-1", (100, "EUR"), 5), 10);
    let [change] = subject.seen.conversions[..] else {
        unreachable!("{:?}", subject.seen)
    };
    assert_eq!(
        (change.sold.cash, change.sold.converted),
        (Decimal::from(900), Decimal::from(-100))
    );
    assert_eq!(
        (change.bought.cash, change.bought.converted),
        (Decimal::from(100), Decimal::from(100))
    );
    assert_eq!(change.revision, 1);
    assert_eq!(subject.state.revision(&account()), Some(1));

    subject.input(&conversion(account(), "fx-1", (100, "EUR"), 5), 11);
    assert!(subject.seen.alerts.is_empty());
    subject.input(&conversion(account(), "fx-1", (101, "EUR"), 5), 12);
    assert_eq!(
        subject.seen.refused,
        [AccountingRefusal::Duplicate, AccountingRefusal::Conflict]
    );
    assert_eq!(subject.seen.alerts, [(account(), Alert::Conflict)]);
    assert_eq!(subject.seen.conversions.len(), 1);
    assert_eq!(subject.state.revision(&account()), Some(1));
}

#[test]
fn a_conversion_needs_a_source_bound_for_it_and_cash_in_both_currencies() {
    let mut subject = Account::new();
    // The source of the other account is bound for deposits, not for conversions.
    subject.input(&conversion(other(), "fx-1", (100, "EUR"), 5), 10);
    subject.input(&conversion(account(), "fx-1", (100, "GBP"), 5), 10);
    assert_eq!(
        subject.seen.refused,
        [
            AccountingRefusal::EvidenceMissing,
            AccountingRefusal::CurrencyNotHeld
        ]
    );
    assert!(subject.seen.conversions.is_empty() && subject.seen.alerts.is_empty());
    for scope in [account(), other()] {
        assert_eq!(subject.state.revision(&scope), Some(0));
    }
}

#[test]
fn a_late_input_during_a_comparison_leaves_it_unaligned() {
    let mut subject = Account::stepping(1);
    subject.fill("exec-1", 5, 5);
    let id = subject.begin(account(), 10);
    subject.rows(id, account(), &held());
    subject.end(id, account(), marker(2, 10), 11);
    assert_eq!(subject.seen.pending, 1);
    subject.input(&deposit("move-1", 5, 9), 12);
    subject.resume(id, 13);
    assert_eq!(subject.result(), ReportResult::Unaligned);
    assert!(subject.seen.alerts.is_empty() && !subject.reconciled());
}

/// The ledger of [`Account`] keeps executions for this long.
const RETENTION: i64 = 60_000_000_000;

/// Another account's execution moves the ledger's time on, dropping what is past retention.
fn age_ledger(subject: &mut Account) {
    let now = 2 * RETENTION;
    let _ = subject
        .ledger
        .admit(execution("exec-other", other(), now), at(now))
        .unwrap();
}

/// A comparison, one step a turn, of a report that lists `exec-1` as filled at 5 in `listed`,
/// with the ledger aged after its first turn.
fn compared_while_the_ledger_ages(subject: &mut Account, listed: ReportRow) -> ReportResult {
    let rows = [position("ACME", 1), cash(990), listed];
    let id = subject.begin(account(), 10);
    subject.rows(id, account(), &rows);
    subject.end(id, account(), marker(rows.len(), 10), 11);
    assert!(subject.seen.summaries.is_empty());
    age_ledger(subject);
    while subject.seen.summaries.is_empty() {
        subject.resume(id, 13);
    }
    subject.result()
}

fn own() -> ReportRow {
    ReportRow::Execution(execution("exec-1", account(), 5))
}

#[test]
fn an_unattributed_row_dropped_from_the_ledger_during_a_comparison_is_not_excused() {
    let mut subject = Account::stepping(1);
    subject.fill("exec-1", 5, 5);
    subject.input(&evidence("exec-1", ForeignClass::Excluded), 6);
    assert_eq!(
        compared_while_the_ledger_ages(&mut subject, by_hand("exec-1", 5)),
        ReportResult::Unaligned
    );
    assert!(subject.seen.findings.is_empty() && !subject.reconciled());
}

#[test]
fn an_execution_dropped_during_a_comparison_leaves_it_unaligned_not_foreign() {
    let mut subject = Account::stepping(1);
    subject.fill("exec-1", 5, 5);
    assert_eq!(
        compared_while_the_ledger_ages(&mut subject, own()),
        ReportResult::Unaligned
    );
    assert!(subject.seen.findings.is_empty() && subject.seen.alerts.is_empty());
    assert!(!subject.reconciled());
}

#[test]
fn an_execution_dropped_before_a_comparison_stays_foreign() {
    let mut subject = Account::stepping(1);
    subject.fill("exec-1", 5, 5);
    age_ledger(&mut subject);
    assert_eq!(
        compared_while_the_ledger_ages(&mut subject, own()),
        ReportResult::Differs
    );
    assert_eq!(
        subject.seen.alerts,
        [(account(), Alert::Report(ReportFault::ForeignExecution))]
    );
}

#[test]
fn a_comparison_in_steps_is_over_the_book_of_the_cutoff() {
    let mut subject = Account::stepping(1);
    subject.fill("exec-1", 5, 5);
    let id = subject.begin(account(), 10);
    subject.rows(id, account(), &held());
    subject.end(id, account(), marker(2, 10), 11);
    // A fact after the cutoff changes the book, not the frozen view.
    subject.fill("exec-2", 12, 12);
    let mut turns = 0;
    while subject.seen.summaries.is_empty() {
        subject.resume(id, 13);
        turns += 1;
        assert!(turns < 32);
    }
    assert!(turns > 1);
    assert_eq!(subject.result(), ReportResult::Agreed);
    assert_eq!(subject.seen.summaries[0].revision, 1);
    assert!(subject.reconciled());
}

#[test]
fn an_agreement_expires_at_the_maximum_age_from_its_cutoff() {
    // Too old when it ends.
    let mut subject = Account::new();
    assert_eq!(subject.report(&[cash(1_000)], 10, 1_010), ReportResult::Stale);
    assert!(!subject.reconciled() && subject.seen.alerts.is_empty());

    // A cutoff ahead of this node's clock does not stretch it.
    assert_eq!(subject.report(&[cash(1_000)], 2_000, 1_500), ReportResult::Agreed);
    assert_eq!(subject.seen.timer, Some((0, at(2_500))));
    // A firing before the expiry, as of a rearmed timer, asks for the expiry again.
    subject.seen.timer = None;
    report_timer(&mut subject.state, 0, at(2_499), &mut subject.seen).unwrap();
    assert_eq!(subject.seen.timer, Some((0, at(2_500))));
    assert!(subject.reconciled() && subject.seen.alerts.is_empty());
    report_timer(&mut subject.state, 0, at(2_500), &mut subject.seen).unwrap();
    assert!(!subject.reconciled());
    assert_eq!(
        subject.seen.alerts,
        [(account(), Alert::Report(ReportFault::Stale))]
    );
    // Once.
    report_timer(&mut subject.state, 0, at(9_000), &mut subject.seen).unwrap();
    assert_eq!(subject.seen.alerts.len(), 1);
}

#[test]
fn a_differing_report_makes_the_earlier_agreement_out_of_date() {
    let mut subject = Account::new();
    assert_eq!(subject.report(&[cash(1_000)], 10, 11), ReportResult::Agreed);
    assert_eq!(subject.report(&[cash(999)], 20, 21), ReportResult::Differs);
    assert!(!subject.reconciled());
}

#[test]
fn staging_comparing_and_copying_allocate_nothing() {
    let mut subject = Account::stepping(1);
    subject.fill("exec-1", 5, 5);
    subject.input(&evidence("exec-8", ForeignClass::Excluded), 6);
    let rows = [
        position("ACME", 1),
        position("OTHER", 0),
        cash(990),
        ReportRow::Execution(execution("exec-8", account(), 1)),
    ];
    let mut copy = PortfolioState::try_new(&parse(settings(1))).unwrap();
    let id = request(7);
    let marker = marker(rows.len(), 10);
    let Account {
        state, ledger, seen, ..
    } = &mut subject;
    let counted = allocation_counter::measure(|| {
        report_begin(state, id, account(), at(10), seen).unwrap();
        for row in &rows {
            report_row(state, id, account(), row.clone(), seen).unwrap();
        }
        report_end(state, id, account(), marker, at(11), ledger, seen).unwrap();
        copy.copy_from(state);
        while seen.summaries.is_empty() {
            report_continue(state, id, account(), at(12), ledger, seen).unwrap();
        }
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(subject.result(), ReportResult::Agreed);

    // The copy, taken during the comparison, finishes as the original did.
    assert_ne!(copy, subject.state);
    let mut seen = Seen::default();
    while seen.summaries.is_empty() {
        report_continue(&mut copy, id, account(), at(12), &subject.ledger, &mut seen).unwrap();
    }
    assert_eq!(copy, subject.state);
}

#[test]
fn the_report_values_stay_small() {
    assert!(
        size_of::<ReportSummary>() <= 192,
        "{}",
        size_of::<ReportSummary>()
    );
    assert!(
        size_of::<ReportFinding>() <= 256,
        "{}",
        size_of::<ReportFinding>()
    );
    assert!(size_of::<ReportRow>() <= 256, "{}", size_of::<ReportRow>());
}

#[test]
fn report_settings_must_be_positive() {
    let refused = |edit: &dyn Fn(&mut Value)| {
        let mut value = settings(1);
        edit(&mut value);
        PortfolioState::try_new(&parse(value)).unwrap_err()
    };
    assert_eq!(
        refused(&|v| v["report_max_age"] = json!(0)),
        SettingsError::ZeroReportAge
    );
    for field in ["report_rows", "comparison_step", "foreign_evidence"] {
        assert_eq!(
            refused(&|v| v["capacity"][field] = json!(0)),
            SettingsError::ZeroReportCapacity
        );
    }
}
