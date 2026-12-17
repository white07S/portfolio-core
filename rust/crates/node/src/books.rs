//! The snapshot form of the portfolio partition.

use clock::Timestamp;
use ids::{CommandId, EvidenceId, ExecutionId, InstrumentId, StrategyTag};
use money::Price;
use orders::Execution;
use portfolio::{
    AdoptionRecord, Balance, Book, CashConversion, CashMovement, Comparison, ComparisonStage, ExecutionFee,
    Limits, MovementTotals, ReportedPosition, RestoredAccounting, RestoredFee, RestoredPosition,
    RestoredWaiting, SavedComparison, Unattributed,
};
use portfolio_engine::{
    Agreement, Classification, Comparing, Defect, PortfolioState, ReportRow, ReportState, SavedReport,
    Session,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use journal::wire::{decimal, timestamp};

use crate::wire::{
    ClassificationDef, DefectDef, ExecutionDef, ReportedPositionDef, account, balance, cash_conversion,
    cash_movement, execution_fee, movement_totals, optional_strategy, optional_timestamp, price,
};
use crate::{Persist, StateRefused};

/// The portfolio partition as plain data: every book, in scope order, with the fees, cash
/// movements and conversions it remembers, their totals, each waiting fee's original deadline and its reports. A
/// form that
/// lacks any of these is refused.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioSnapshot {
    books: Vec<SavedBook>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedBook {
    #[serde(with = "account")]
    scope: orders::Scope,
    revision: u64,
    contents: SavedContents,
    reports: SavedReports,
}

/// What one book holds.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedContents {
    cash: Vec<SavedCash>,
    positions: Vec<SavedPosition>,
    /// The lots of every position, in the order of `positions`.
    lots: Vec<SavedLot>,
    /// In fee-id order.
    fees: Vec<SavedFee>,
    /// In movement-id order.
    movements: Vec<SavedMovement>,
    /// In movement-id order. The field is required.
    conversions: Vec<SavedConversion>,
    fee_totals: Vec<SavedCash>,
    movement_totals: Vec<SavedTotals>,
    /// In evidence-id order. The field is required.
    adoptions: Vec<SavedAdoption>,
}

/// The reports of one book: the one under way, the last agreement and the foreign evidence.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedReports {
    #[serde(with = "timestamp")]
    latest_effective: Timestamp,
    #[serde(deserialize_with = "Option::deserialize")]
    session: Option<SavedSession>,
    #[serde(deserialize_with = "Option::deserialize")]
    agreement: Option<SavedAgreement>,
    positions: Vec<SavedReported>,
    cash: Vec<SavedCash>,
    executions: Vec<SavedExecution>,
    /// In execution id order.
    unattributed: Vec<SavedUnattributed>,
    classifications: Vec<SavedClassification>,
    /// The frozen book; empty unless a comparison is under way.
    view: SavedContents,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedSession {
    request_id: CommandId,
    #[serde(with = "timestamp")]
    requested_at: Timestamp,
    received: u64,
    overflowed: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    defect: Option<SavedDefect>,
    #[serde(deserialize_with = "Option::deserialize")]
    comparing: Option<SavedComparing>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedDefect(#[serde(with = "DefectDef")] Defect);

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedComparing {
    #[serde(with = "timestamp")]
    cutoff: Timestamp,
    revision: u64,
    late: bool,
    #[serde(with = "timestamp")]
    expired_through: Timestamp,
    differs: bool,
    differences: u32,
    excluded: u32,
    pre_adopted: u32,
    stage: SavedStage,
    index: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    after: Option<InstrumentId>,
    scanned: usize,
    held: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedStage(#[serde(with = "StageDef")] ComparisonStage);

#[derive(Serialize, Deserialize)]
#[serde(remote = "ComparisonStage", rename_all = "snake_case")]
enum StageDef {
    BookPositions,
    VenuePositions,
    BookCash,
    VenueCash,
    Executions,
    Done,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedAgreement {
    request_id: CommandId,
    #[serde(with = "timestamp")]
    requested_at: Timestamp,
    #[serde(with = "timestamp")]
    cutoff: Timestamp,
    #[serde(with = "timestamp")]
    as_of: Timestamp,
    #[serde(with = "timestamp")]
    expires: Timestamp,
    voided: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedReported(#[serde(with = "ReportedPositionDef")] ReportedPosition);

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedUnattributed {
    execution_id: ExecutionId,
    #[serde(with = "timestamp")]
    executed_at: Timestamp,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedExecution(#[serde(with = "ExecutionDef")] Execution);

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedClassification(#[serde(with = "ClassificationDef")] Classification);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedFee {
    #[serde(with = "execution_fee")]
    fee: ExecutionFee,
    /// `null` once the fee is applied. The field itself is required.
    #[serde(deserialize_with = "Option::deserialize")]
    waiting: Option<SavedWaiting>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedWaiting {
    #[serde(with = "timestamp")]
    admitted_at: Timestamp,
    #[serde(with = "timestamp")]
    deadline: Timestamp,
    overdue: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedMovement(#[serde(with = "cash_movement")] CashMovement);

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedConversion(#[serde(with = "cash_conversion")] CashConversion);

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedTotals(#[serde(with = "movement_totals")] MovementTotals);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedAdoption {
    evidence: EvidenceId,
    instrument: InstrumentId,
    #[serde(with = "optional_strategy")]
    owner: Option<StrategyTag>,
    first: usize,
    count: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct SavedCash(#[serde(with = "balance")] Balance);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPosition {
    instrument: InstrumentId,
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "balance")]
    realized: Balance,
    /// Whether a fill has been booked on the position.
    filled: bool,
    /// How many of the book's lots are this position's.
    lots: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedLot {
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "price")]
    price: Price,
    /// Required even when the opening time is unknown (`null`).
    #[serde(with = "optional_timestamp")]
    opened_at: Option<Timestamp>,
}

impl Persist for PortfolioState {
    type Data = PortfolioSnapshot;

    fn empty_data(&self) -> PortfolioSnapshot {
        PortfolioSnapshot {
            books: self
                .books()
                .map(|book| {
                    // Every book of the partition has its reports.
                    let (rows, classifications) = self.report_capacity();
                    SavedBook {
                        scope: *book.scope(),
                        revision: 0,
                        contents: SavedContents::reserve(book.limits()),
                        reports: SavedReports {
                            latest_effective: Timestamp::from_unix_nanos(i64::MIN),
                            session: None,
                            agreement: None,
                            positions: Vec::with_capacity(rows),
                            cash: Vec::with_capacity(rows),
                            executions: Vec::with_capacity(rows),
                            unattributed: Vec::with_capacity(rows),
                            classifications: Vec::with_capacity(classifications),
                            view: SavedContents::reserve(book.limits()),
                        },
                    }
                })
                .collect(),
        }
    }

    fn save(&self, data: &mut PortfolioSnapshot) {
        for (saved, book) in data.books.iter_mut().zip(self.books()) {
            saved.scope = *book.scope();
            // Every book of the partition has a revision.
            saved.revision = self.revision(book.scope()).unwrap_or_default();
            saved.contents.save(book);
            if let Some(report) = self.report(book.scope()) {
                saved.reports.save(&report);
            }
        }
    }

    fn restore(&mut self, data: &PortfolioSnapshot) -> Result<(), StateRefused> {
        // The configured books, each once and in order.
        if !self
            .books()
            .map(Book::scope)
            .eq(data.books.iter().map(|saved| &saved.scope))
        {
            return Err(StateRefused);
        }
        for saved in &data.books {
            let (cash, positions, accounting) = saved.contents.parts()?;
            self.restore_book(&saved.scope, saved.revision, cash, positions, accounting)
                .map_err(|_| StateRefused)?;
            saved.reports.restore(self, &saved.scope)?;
        }
        Ok(())
    }
}

impl SavedContents {
    fn reserve(limits: Limits) -> Self {
        Self {
            cash: Vec::with_capacity(limits.currencies),
            positions: Vec::with_capacity(limits.positions),
            // `Book` has reserved this many lots, so the product fits.
            lots: Vec::with_capacity(limits.positions.saturating_mul(limits.lots_per_position)),
            fees: Vec::with_capacity(limits.accounting_identities),
            movements: Vec::with_capacity(limits.accounting_identities),
            conversions: Vec::with_capacity(limits.accounting_identities),
            fee_totals: Vec::with_capacity(limits.currencies),
            movement_totals: Vec::with_capacity(limits.currencies),
            adoptions: Vec::with_capacity(limits.positions.saturating_mul(limits.lots_per_position)),
        }
    }

    fn clear(&mut self) {
        self.cash.clear();
        self.positions.clear();
        self.lots.clear();
        self.fees.clear();
        self.movements.clear();
        self.conversions.clear();
        self.fee_totals.clear();
        self.movement_totals.clear();
        self.adoptions.clear();
    }

    fn save(&mut self, book: &Book) {
        self.clear();
        self.cash.extend(book.cash().iter().copied().map(SavedCash));
        for (instrument, position) in book.positions() {
            self.positions.push(SavedPosition {
                instrument,
                quantity: position.quantity(),
                realized: position.realized_profit(),
                filled: position.filled(),
                lots: position.open_lots(),
            });
            self.lots
                .extend(position.lots().map(|(quantity, price, opened_at)| SavedLot {
                    quantity,
                    price,
                    opened_at,
                }));
        }
        self.fees.extend(book.saved_fees().map(|saved| SavedFee {
            fee: saved.fee,
            waiting: saved.waiting.map(|waiting| SavedWaiting {
                admitted_at: waiting.admitted_at,
                deadline: waiting.deadline,
                overdue: waiting.overdue,
            }),
        }));
        self.movements
            .extend(book.movements().copied().map(SavedMovement));
        self.conversions
            .extend(book.conversions().copied().map(SavedConversion));
        self.fee_totals
            .extend(book.applied_fees().iter().copied().map(SavedCash));
        self.movement_totals
            .extend(book.movement_totals().iter().copied().map(SavedTotals));
        self.adoptions
            .extend(book.adoptions().iter().map(|record| SavedAdoption {
                evidence: record.evidence,
                instrument: record.instrument,
                owner: record.owner,
                first: record.first,
                count: record.count,
            }));
    }

    /// What [`Book::restore`] takes.
    #[expect(clippy::type_complexity, reason = "iterators over the saved values")]
    fn parts(
        &self,
    ) -> Result<
        (
            impl Iterator<Item = Balance> + Clone,
            impl Iterator<
                Item = RestoredPosition<impl Iterator<Item = (Decimal, Price, Option<Timestamp>)> + Clone>,
            > + Clone,
            RestoredAccounting<
                impl Iterator<Item = RestoredFee> + Clone,
                impl Iterator<Item = CashMovement> + Clone,
                impl Iterator<Item = CashConversion> + Clone,
                impl Iterator<Item = Balance> + Clone,
                impl Iterator<Item = MovementTotals> + Clone,
                impl Iterator<Item = AdoptionRecord> + Clone,
            >,
        ),
        StateRefused,
    > {
        // Every lot belongs to exactly one position.
        let lots = self
            .positions
            .iter()
            .try_fold(0_usize, |sum, position| sum.checked_add(position.lots));
        if lots != Some(self.lots.len()) {
            return Err(StateRefused);
        }
        let positions = self.positions.iter().scan(0_usize, |start, position| {
            let from = *start;
            *start = from.checked_add(position.lots)?;
            Some(RestoredPosition {
                instrument: position.instrument,
                quantity: position.quantity,
                realized: position.realized,
                filled: position.filled,
                lots: self
                    .lots
                    .get(from..*start)?
                    .iter()
                    .map(|lot| (lot.quantity, lot.price, lot.opened_at)),
            })
        });
        let cash = self.cash.iter().map(|cash| cash.0);
        let accounting = RestoredAccounting {
            fees: self.fees.iter().map(|saved| RestoredFee {
                fee: saved.fee,
                waiting: saved.waiting.as_ref().map(|waiting| RestoredWaiting {
                    admitted_at: waiting.admitted_at,
                    deadline: waiting.deadline,
                    overdue: waiting.overdue,
                }),
            }),
            movements: self.movements.iter().map(|saved| saved.0),
            conversions: self.conversions.iter().map(|saved| saved.0),
            fee_totals: self.fee_totals.iter().map(|saved| saved.0),
            movement_totals: self.movement_totals.iter().map(|saved| saved.0),
            adoptions: self.adoptions.iter().map(|saved| AdoptionRecord {
                evidence: saved.evidence,
                instrument: saved.instrument,
                owner: saved.owner,
                first: saved.first,
                count: saved.count,
            }),
        };
        Ok((cash, positions, accounting))
    }
}

impl SavedReports {
    fn save(&mut self, report: &ReportState<'_>) {
        self.latest_effective = report.latest_effective;
        self.session = report.session.map(|session| SavedSession {
            request_id: session.request_id,
            requested_at: session.requested_at,
            received: session.received,
            overflowed: session.overflowed,
            defect: session.defect.map(SavedDefect),
            comparing: session.comparing.map(|comparing| {
                let cursor = comparing.cursor.saved();
                SavedComparing {
                    cutoff: comparing.cutoff,
                    revision: comparing.revision,
                    late: comparing.late,
                    expired_through: comparing.expired_through,
                    differs: comparing.differs,
                    differences: comparing.differences,
                    excluded: comparing.excluded,
                    pre_adopted: comparing.pre_adopted,
                    stage: SavedStage(cursor.stage),
                    index: cursor.index,
                    after: cursor.after,
                    scanned: cursor.scanned,
                    held: cursor.held,
                }
            }),
        });
        self.agreement = report.agreement.map(|agreement| SavedAgreement {
            request_id: agreement.request_id,
            requested_at: agreement.requested_at,
            cutoff: agreement.cutoff,
            as_of: agreement.as_of,
            expires: agreement.expires,
            voided: agreement.voided,
        });
        self.positions.clear();
        self.positions
            .extend(report.rows.positions().iter().cloned().map(SavedReported));
        self.cash.clear();
        self.cash
            .extend(report.rows.cash().iter().copied().map(SavedCash));
        self.executions.clear();
        self.executions
            .extend(report.rows.executions().iter().cloned().map(SavedExecution));
        self.unattributed.clear();
        self.unattributed
            .extend(report.rows.unattributed().iter().map(|row| SavedUnattributed {
                execution_id: row.execution_id,
                executed_at: row.executed_at,
            }));
        self.classifications.clear();
        self.classifications
            .extend(report.classifications.iter().copied().map(SavedClassification));
        match report.view {
            Some(view) => self.view.save(view),
            None => self.view.clear(),
        }
    }

    fn restore(&self, state: &mut PortfolioState, scope: &orders::Scope) -> Result<(), StateRefused> {
        let (cash, positions, accounting) = self.view.parts()?;
        let session = self.session.map(|session| Session {
            request_id: session.request_id,
            requested_at: session.requested_at,
            received: session.received,
            overflowed: session.overflowed,
            defect: session.defect.map(|defect| defect.0),
            comparing: session.comparing.map(|comparing| Comparing {
                cutoff: comparing.cutoff,
                revision: comparing.revision,
                late: comparing.late,
                expired_through: comparing.expired_through,
                differs: comparing.differs,
                differences: comparing.differences,
                excluded: comparing.excluded,
                pre_adopted: comparing.pre_adopted,
                cursor: Comparison::restored(SavedComparison {
                    stage: comparing.stage.0,
                    index: comparing.index,
                    after: comparing.after,
                    scanned: comparing.scanned,
                    held: comparing.held,
                }),
            }),
        });
        let rows = self
            .positions
            .iter()
            .map(|row| ReportRow::Position(row.0.clone()))
            .chain(self.cash.iter().map(|row| ReportRow::Cash(row.0)))
            .chain(
                self.executions
                    .iter()
                    .map(|row| ReportRow::Execution(row.0.clone())),
            )
            .chain(self.unattributed.iter().map(|row| {
                ReportRow::Unattributed(Unattributed {
                    execution_id: row.execution_id,
                    executed_at: row.executed_at,
                })
            }));
        let saved = SavedReport {
            latest_effective: self.latest_effective,
            session,
            agreement: self.agreement.map(|agreement| Agreement {
                request_id: agreement.request_id,
                requested_at: agreement.requested_at,
                cutoff: agreement.cutoff,
                as_of: agreement.as_of,
                expires: agreement.expires,
                voided: agreement.voided,
            }),
            rows,
            classifications: self.classifications.iter().map(|saved| saved.0),
        };
        state
            .restore_report(scope, saved, |view| view.restore(cash, positions, accounting))
            .map_err(|_| StateRefused)
    }
}
