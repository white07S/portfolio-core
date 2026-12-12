//! The report of a run, read from its journal alone: the manifest, and each turn's input, facts
//! and commands. Nothing is run again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use clock::Timestamp;
use contracts::OrderSide;
use ids::{ClientOrderId, ExecutionId, InstrumentId};
use journal::{Codec, CodecError, Frame, Journal, Limits, RecordSeq, StoreError};
use money::arithmetic::{exact_add, exact_mul, exact_sub};
use money::{Currency, MoneyError, Price};
use node::{CommandData, DurableTurn, Fact, Input, OutputData, RestoreError, VenueFact, decode_turn};
use orders::{CommandOutcome, OrderEvent, Status};
use portfolio::FeeStatus;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::holdings::{Holdings, Open};
use crate::reference::References;
use crate::run::{ManifestError, recorded_manifest};
use crate::setup::{NodeSetup, Setting, SetupError};

/// The version of `summary.json` and of the columns of the CSV files.
pub const SUMMARY_SCHEMA_VERSION: u32 = 1;

const ORDERS: [&str; 15] = [
    "client_order_id",
    "command_id",
    "venue",
    "account",
    "instrument",
    "side",
    "limit",
    "quantity",
    "filled",
    "first_status",
    "first_turn",
    "last_status",
    "last_turn",
    "refusal_code",
    "changes",
];
const FILLS: [&str; 11] = [
    "execution_id",
    "client_order_id",
    "instrument",
    "side",
    "quantity",
    "price",
    "notional",
    "currency",
    "fee",
    "turn",
    "time",
];
const BOOK: [&str; 9] = [
    "turn",
    "time",
    "currency",
    "instrument",
    "position",
    "cash",
    "reference_price",
    "valuation_basis",
    "equity",
];

/// Why a journal was not reported on, or a report not written.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error("the journal failed")]
    Store(#[from] StoreError),
    #[error("cannot decode the journal's manifest")]
    Manifest(#[source] CodecError),
    #[error("cannot decode a turn of the journal")]
    Decode(#[from] RestoreError),
    #[error("a figure cannot be computed exactly")]
    Money(#[from] MoneyError),
    #[error("the journal records a change of an order whose terms it does not record")]
    Missing,
    #[error("cannot name a value of the journal")]
    Name(#[from] serde_json::Error),
    #[error("cannot write the report")]
    Io(#[from] std::io::Error),
    #[error("cannot write the report")]
    Csv(#[from] csv::Error),
}

/// The report of one journal; [`Report::write`] makes the files.
#[derive(Debug)]
pub struct Report {
    orders: Vec<OrderRow>,
    fills: Vec<FillRow>,
    book: Vec<BookRow>,
    summary: Summary,
}

#[derive(Debug, Serialize)]
struct OrderRow {
    client_order_id: String,
    command_id: Option<String>,
    venue: String,
    account: String,
    instrument: String,
    side: String,
    limit: Option<String>,
    quantity: String,
    filled: String,
    first_status: &'static str,
    first_turn: u64,
    last_status: &'static str,
    last_turn: u64,
    refusal_code: Option<String>,
    changes: String,
    /// The venue's code, when it is the venue that rejected the order.
    #[serde(skip)]
    venue_rejection: Option<String>,
}

#[derive(Debug, Serialize)]
struct FillRow {
    execution_id: String,
    client_order_id: String,
    instrument: String,
    side: String,
    quantity: String,
    price: String,
    notional: String,
    currency: String,
    fee: Option<String>,
    turn: u64,
    time: i64,
}

#[derive(Debug, Serialize)]
struct BookRow {
    turn: u64,
    time: i64,
    currency: String,
    instrument: Option<String>,
    position: Option<String>,
    cash: String,
    reference_price: Option<String>,
    valuation_basis: Option<String>,
    equity: Option<String>,
}

/// `summary.json`. Every amount is an exact decimal as a string.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Summary {
    schema_version: u32,
    turns: u64,
    /// Orders by their last status.
    orders: BTreeMap<String, u64>,
    /// The node's refusals by code, whether or not an order came of what was refused.
    refusals: BTreeMap<String, u64>,
    /// Orders the venue rejected, by its code.
    venue_rejections: BTreeMap<String, u64>,
    currencies: Vec<CurrencySummary>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Sides {
    buy: String,
    sell: String,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct CurrencySummary {
    currency: String,
    opening_cash: String,
    ending_cash: String,
    filled_quantity: Sides,
    filled_notional: Sides,
    /// Notional bought and sold together.
    turnover: String,
    fees: String,
    realized_profit: String,
    unrealized_profit: Option<String>,
    ending_equity: Option<String>,
    /// The time of the reference price that values the open position; null when flat. With
    /// several open positions, the oldest of their valuations, null if one has none; see
    /// `positions`.
    valued_at: Option<i64>,
    valuation_basis: Option<String>,
    max_drawdown: String,
    /// Each open position with its own valuation; left out when one instrument was booked in
    /// the currency and at most one position is open, so a run of one instrument writes what it
    /// always wrote.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    positions: Vec<PositionSummary>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct PositionSummary {
    instrument: String,
    quantity: String,
    /// Null when the instrument never had an eligible reference price.
    unrealized_profit: Option<String>,
    valued_at: Option<i64>,
    valuation_basis: Option<String>,
}

fn text(amount: Decimal) -> String {
    amount.normalize().to_string()
}

fn count(counts: &mut BTreeMap<String, u64>, key: &str) {
    let count = counts.entry(key.to_owned()).or_default();
    *count = count.saturating_add(1);
}

/// The name `value` is persisted under.
fn name<T: Serialize>(value: &T) -> Result<String, ReportError> {
    let value = serde_json::to_value(value)?;
    Ok(value.as_str().map_or_else(|| value.to_string(), str::to_owned))
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::WaitingForApproval => "waiting_for_approval",
        Status::PendingNew => "pending_new",
        Status::Working => "working",
        Status::PartiallyFilled => "partially_filled",
        Status::Filled => "filled",
        Status::Cancelled => "cancelled",
        Status::Rejected => "rejected",
        Status::NeverSent => "never_sent",
    }
}

/// The reference price of an instrument and when it was usable.
#[derive(Clone, Copy)]
struct Mark {
    price: Price,
    at: Timestamp,
}

#[derive(Default, Clone, Copy)]
struct Drawdown {
    peak: Decimal,
    worst: Decimal,
}

impl Drawdown {
    fn mark(&mut self, equity: Decimal) -> Result<(), MoneyError> {
        self.peak = self.peak.max(equity);
        self.worst = self.worst.max(exact_sub(self.peak, equity)?);
        Ok(())
    }
}

/// What was bought and sold, in that order.
#[derive(Default, Clone, Copy)]
struct Traded {
    quantity: [Decimal; 2],
    notional: [Decimal; 2],
}

/// The instruments that had a fill booked, or were adopted, in each currency.
type Booked = BTreeMap<String, BTreeSet<InstrumentId>>;

impl Traded {
    fn add(&mut self, side: OrderSide, quantity: Decimal, notional: Decimal) -> Result<(), MoneyError> {
        let side = usize::from(side == OrderSide::Sell);
        for (totals, amount) in [(&mut self.quantity, quantity), (&mut self.notional, notional)] {
            if let Some(total) = totals.get_mut(side) {
                *total = exact_add(*total, amount)?;
            }
        }
        Ok(())
    }
}

/// What an order was placed with, from its place command or its approval request.
struct Terms {
    command_id: Option<String>,
    venue: String,
    account: String,
    instrument: String,
    side: String,
    limit: Option<String>,
    quantity: String,
}

/// What has been read from the turns so far.
struct Collected {
    references: References,
    opening: Vec<(Currency, Decimal)>,
    holdings: Holdings,
    drawdowns: BTreeMap<String, Drawdown>,
    marks: BTreeMap<InstrumentId, Mark>,
    turns: u64,
    terms: BTreeMap<ClientOrderId, Terms>,
    orders: Vec<OrderRow>,
    order_rows: BTreeMap<ClientOrderId, usize>,
    fills: Vec<FillRow>,
    traded: BTreeMap<String, Traded>,
    booked: Booked,
    fill_rows: BTreeMap<ExecutionId, usize>,
    fees: BTreeMap<ExecutionId, Decimal>,
    refusals: BTreeMap<String, u64>,
    book: Vec<BookRow>,
}

/// The venue's code, if `input` is its rejection of the order `id`.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only these two inputs say the venue rejected an order"
)]
fn rejection(input: &Input, id: ClientOrderId) -> Result<Option<String>, ReportError> {
    let Input::Venue(fact) = input else {
        return Ok(None);
    };
    let code = match fact {
        VenueFact::Order {
            client_order_id,
            event: OrderEvent::Rejected { code },
            ..
        }
        | VenueFact::CommandDelivery {
            client_order_id,
            outcome: CommandOutcome::Refused { code },
            ..
        } if *client_order_id == id => code,
        _ => return Ok(None),
    };
    name(code).map(Some)
}

impl Collected {
    fn new(setup: &NodeSetup) -> Result<Self, ReportError> {
        let (_, book) = setup.book()?;
        let cash = book
            .opening_cash
            .iter()
            .map(portfolio_engine::CashSettings::balance)
            .collect::<Result<Vec<_>, _>>()
            .setting("portfolio.books")?;
        let opening: Vec<_> = cash.iter().map(|cash| (cash.currency(), cash.amount())).collect();
        let drawdowns = opening
            .iter()
            .map(|(currency, cash)| {
                let drawdown = Drawdown {
                    peak: *cash,
                    worst: Decimal::ZERO,
                };
                (currency.code().to_string(), drawdown)
            })
            .collect();
        Ok(Self {
            references: References::new(&setup.data()?),
            opening,
            holdings: Holdings::opening(cash),
            drawdowns,
            marks: BTreeMap::new(),
            turns: 0,
            terms: BTreeMap::new(),
            orders: Vec::new(),
            order_rows: BTreeMap::new(),
            fills: Vec::new(),
            traded: BTreeMap::new(),
            booked: BTreeMap::new(),
            fill_rows: BTreeMap::new(),
            fees: BTreeMap::new(),
            refusals: BTreeMap::new(),
            book: Vec::new(),
        })
    }

    /// Reads the terms the turn records, which its order changes may precede.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only these two records hold an order's terms"
    )]
    fn terms(&mut self, stored: &DurableTurn<CommandData>) -> Result<(), ReportError> {
        for record in stored.outputs() {
            match record.payload() {
                OutputData::Command(CommandData::Place {
                    command_id,
                    client_order_id,
                    scope,
                    instrument,
                    side,
                    quantity,
                    limit_price,
                    ..
                }) => {
                    let terms = Terms {
                        command_id: Some(command_id.as_str().to_owned()),
                        venue: scope.venue().as_str().to_owned(),
                        account: scope.account().as_str().to_owned(),
                        instrument: instrument.as_str().to_owned(),
                        side: name(side)?,
                        limit: limit_price.map(|limit| text(limit.to_decimal())),
                        quantity: text(quantity.to_decimal()),
                    };
                    self.terms.insert(*client_order_id, terms);
                }
                OutputData::Fact(Fact::Approval(approval)) => {
                    let Some(order) = approval.order else {
                        continue;
                    };
                    if self.terms.contains_key(&order.client_order_id) {
                        continue;
                    }
                    let terms = Terms {
                        command_id: None,
                        venue: order.account.venue().as_str().to_owned(),
                        account: order.account.account().as_str().to_owned(),
                        instrument: order.instrument.as_str().to_owned(),
                        side: name(&order.side)?,
                        limit: Some(text(order.limit.to_decimal())),
                        quantity: text(order.quantity.to_decimal()),
                    };
                    self.terms.insert(order.client_order_id, terms);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Reads one turn: its input and what it recorded.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "the report reads these facts; any other, new ones included, is not in it"
    )]
    fn turn(&mut self, stored: &DurableTurn<CommandData>) -> Result<(), ReportError> {
        let turn = stored.input().turn_id().seq().get();
        let now = stored.input().now();
        let input = &stored.input().payload().0;
        self.turns = self.turns.saturating_add(1);
        self.terms(stored)?;
        let revision = self.holdings.revision;
        let mut changed = Vec::new();
        let mut refused = Vec::new();
        for record in stored.outputs() {
            let OutputData::Fact(fact) = record.payload() else {
                continue;
            };
            match fact {
                Fact::Data(data) => self.references.read(input, data),
                Fact::Rejected(error) => {
                    let code = error.code.wire_name();
                    count(&mut self.refusals, code);
                    if let Some(id) = error.correlation.client_order_id {
                        refused.push((id, code));
                    }
                }
                Fact::Order(change) => {
                    let id = change.client_order_id;
                    let reject = match change.status {
                        Status::Rejected => rejection(input, id)?,
                        _ => None,
                    };
                    let filled = text(change.filled.to_decimal());
                    self.order(turn, id, change.status, filled, reject)?;
                    changed.push(id);
                }
                Fact::Portfolio(fill) => {
                    self.holdings.filled(fill)?;
                    let notional = exact_mul(fill.filled.to_decimal(), fill.price.to_decimal())?;
                    let currency = fill.cash.currency().code().to_string();
                    self.booked
                        .entry(currency.clone())
                        .or_default()
                        .insert(fill.instrument);
                    self.traded.entry(currency.clone()).or_default().add(
                        fill.side,
                        fill.filled.to_decimal(),
                        notional,
                    )?;
                    self.fill_rows.insert(fill.execution_id, self.fills.len());
                    self.fills.push(FillRow {
                        execution_id: fill.execution_id.as_str().to_owned(),
                        client_order_id: fill.client_order_id.as_str().to_owned(),
                        instrument: fill.instrument.as_str().to_owned(),
                        side: name(&fill.side)?,
                        quantity: text(fill.filled.to_decimal()),
                        price: text(fill.price.to_decimal()),
                        notional: text(notional),
                        currency,
                        fee: None,
                        turn,
                        time: now.unix_nanos(),
                    });
                }
                Fact::Fee(fee) => {
                    self.holdings.fee(fee);
                    if fee.status == FeeStatus::Applied {
                        let total = self.fees.entry(fee.execution).or_default();
                        *total = exact_add(*total, fee.amount.amount())?;
                    }
                }
                Fact::Movement(movement) => self.holdings.moved(movement),
                Fact::Conversion(conversion) => self.holdings.converted(conversion),
                Fact::Adoption(adoption) => {
                    self.holdings.adopted(adoption);
                    // An adopted instrument is booked as a traded one is, so that a summary
                    // that spans it names its positions.
                    self.booked
                        .entry(adoption.cost_basis.currency().code().to_string())
                        .or_default()
                        .insert(adoption.instrument);
                }
                _ => {}
            }
        }
        // Why an order was closed unsent or rejected; a refusal that left it open is only counted.
        for (id, code) in refused {
            if changed.contains(&id)
                && let Some(row) = self.order_rows.get(&id).and_then(|row| self.orders.get_mut(*row))
                && [status_name(Status::NeverSent), status_name(Status::Rejected)].contains(&row.last_status)
            {
                row.refusal_code.get_or_insert_with(|| code.to_owned());
            }
        }
        self.value(turn, now, revision != self.holdings.revision)
    }

    fn order(
        &mut self,
        turn: u64,
        id: ClientOrderId,
        status: Status,
        filled: String,
        reject: Option<String>,
    ) -> Result<(), ReportError> {
        let status = status_name(status);
        let terms = self.terms.get(&id).ok_or(ReportError::Missing)?;
        let index = *self.order_rows.entry(id).or_insert(self.orders.len());
        if index == self.orders.len() {
            self.orders.push(OrderRow {
                client_order_id: id.as_str().to_owned(),
                command_id: None,
                venue: terms.venue.clone(),
                account: terms.account.clone(),
                instrument: terms.instrument.clone(),
                side: terms.side.clone(),
                limit: terms.limit.clone(),
                quantity: terms.quantity.clone(),
                filled: String::new(),
                first_status: status,
                first_turn: turn,
                last_status: status,
                last_turn: turn,
                refusal_code: None,
                changes: String::new(),
                venue_rejection: None,
            });
        }
        let row = self.orders.get_mut(index).ok_or(ReportError::Missing)?;
        row.command_id.clone_from(&terms.command_id);
        row.filled = filled;
        if reject.is_some() {
            row.refusal_code.clone_from(&reject);
            row.venue_rejection = reject;
        }
        row.last_status = status;
        row.last_turn = turn;
        if !row.changes.is_empty() {
            row.changes.push(';');
        }
        row.changes.push_str(&format!("{turn}:{status}"));
        Ok(())
    }

    /// The open positions held in `currency`, by instrument.
    fn open(&self, currency: Currency) -> Result<Vec<Open>, ReportError> {
        Ok(self.holdings.open(currency).collect::<Result<_, _>>()?)
    }

    /// Marks the book at the prices usable now, and writes its rows if the turn changed it.
    fn value(&mut self, turn: u64, now: Timestamp, changed: bool) -> Result<(), ReportError> {
        for instrument in self.references.instruments() {
            if let Some(price) = self.references.price(instrument) {
                self.marks.insert(*instrument, Mark { price, at: now });
            }
        }
        for cash in self.holdings.cash() {
            let open = self.open(cash.currency())?;
            let priced: Vec<_> = open
                .iter()
                .map(|open| (*open, self.references.price(&open.instrument)))
                .collect();
            let equity = Holdings::equity(cash.amount(), &priced)?;
            let currency = cash.currency().code().to_string();
            if let Some(equity) = equity {
                self.drawdowns.entry(currency.clone()).or_default().mark(equity)?;
            }
            if !changed {
                continue;
            }
            // A row for each open position; cash and equity are the currency's, so they repeat.
            let row = |position: Option<(Open, Option<Price>)>| BookRow {
                turn,
                time: now.unix_nanos(),
                currency: currency.clone(),
                instrument: position.map(|(open, _)| open.instrument.as_str().to_owned()),
                position: position.map(|(open, _)| text(open.quantity)),
                cash: text(cash.amount()),
                reference_price: position
                    .and_then(|(_, price)| price)
                    .map(|price| text(price.to_decimal())),
                valuation_basis: position
                    .and_then(|(open, _)| self.references.basis(&open.instrument))
                    .map(str::to_owned),
                equity: equity.map(text),
            };
            if priced.is_empty() {
                self.book.push(row(None));
            } else {
                let rows: Vec<_> = priced.iter().map(|position| row(Some(*position))).collect();
                self.book.extend(rows);
            }
        }
        Ok(())
    }

    /// The report, with the totals of the book the last turn left.
    fn finish(mut self) -> Result<Report, ReportError> {
        for (execution, fee) in &self.fees {
            if let Some(row) = self
                .fill_rows
                .get(execution)
                .and_then(|row| self.fills.get_mut(*row))
            {
                row.fee = Some(text(*fee));
            }
        }
        let currencies = self
            .holdings
            .cash()
            .iter()
            .map(|cash| self.currency(cash.currency(), cash.amount()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut orders = BTreeMap::new();
        let mut venue_rejections = BTreeMap::new();
        for row in &self.orders {
            count(&mut orders, row.last_status);
            if let Some(code) = &row.venue_rejection {
                count(&mut venue_rejections, code);
            }
        }
        Ok(Report {
            summary: Summary {
                schema_version: SUMMARY_SCHEMA_VERSION,
                turns: self.turns,
                orders,
                refusals: self.refusals,
                venue_rejections,
                currencies,
            },
            orders: self.orders,
            fills: self.fills,
            book: self.book,
        })
    }

    fn currency(&self, held: Currency, cash: Decimal) -> Result<CurrencySummary, ReportError> {
        let currency = held.code().to_string();
        let traded = self.traded.get(&currency).copied().unwrap_or_default();
        let sides = |[buy, sell]: [Decimal; 2]| Sides {
            buy: text(buy),
            sell: text(sell),
        };
        let [bought, sold] = traded.notional;
        let open = self.open(held)?;
        let marked: Vec<_> = open
            .iter()
            .map(|open| (*open, self.marks.get(&open.instrument).copied()))
            .collect();
        let prices: Vec<_> = marked
            .iter()
            .map(|(open, mark)| (*open, mark.map(|mark| mark.price)))
            .collect();
        let equity = Holdings::equity(cash, &prices)?;
        let mut positions = Vec::new();
        for (open, mark) in &marked {
            positions.push(PositionSummary {
                instrument: open.instrument.as_str().to_owned(),
                quantity: text(open.quantity),
                unrealized_profit: mark
                    .map(|mark| {
                        exact_sub(
                            exact_mul(open.quantity, mark.price.to_decimal())?,
                            open.cost_basis,
                        )
                    })
                    .transpose()?
                    .map(text),
                valued_at: mark.map(|mark| mark.at.unix_nanos()),
                valuation_basis: self.references.basis(&open.instrument).map(str::to_owned),
            });
        }
        let mut unrealized = Some(Decimal::ZERO);
        for (open, mark) in &marked {
            unrealized = match (unrealized, mark) {
                (Some(total), Some(mark)) => Some(exact_add(
                    total,
                    exact_sub(
                        exact_mul(open.quantity, mark.price.to_decimal())?,
                        open.cost_basis,
                    )?,
                )?),
                _ => None,
            };
        }
        // Several positions are valued at different times and on different bases: the figure
        // here is the oldest valuation, and the basis only when they agree.
        let valued_at = marked
            .iter()
            .map(|(_, mark)| mark.map(|mark| mark.at.unix_nanos()))
            .try_fold(None, |oldest: Option<i64>, at| {
                at.map(|at| Some(oldest.map_or(at, |oldest| oldest.min(at))))
            })
            .flatten();
        let mut bases = positions.iter().map(|position| position.valuation_basis.as_ref());
        let valuation_basis = bases
            .next()
            .flatten()
            .filter(|first| bases.all(|basis| basis == Some(*first)))
            .cloned();
        // A figure that names no instrument is only honest when one instrument was traded.
        let several = self.booked.get(&currency).is_some_and(|booked| booked.len() > 1);
        let positions = if several || positions.len() > 1 {
            positions
        } else {
            Vec::new()
        };
        let mut drawdown = self.drawdowns.get(&currency).copied().unwrap_or_default();
        if let Some(equity) = equity {
            drawdown.mark(equity)?;
        }
        let opening = self
            .opening
            .iter()
            .find(|(opened, _)| *opened == held)
            .map_or(Decimal::ZERO, |(_, cash)| *cash);
        Ok(CurrencySummary {
            currency,
            opening_cash: text(opening),
            ending_cash: text(cash),
            filled_quantity: sides(traded.quantity),
            filled_notional: sides(traded.notional),
            turnover: text(exact_add(bought, sold)?),
            fees: text(self.holdings.fees(held)),
            realized_profit: text(self.holdings.realized(held)?),
            unrealized_profit: unrealized.map(text),
            ending_equity: equity.map(text),
            valued_at,
            valuation_basis,
            max_drawdown: text(drawdown.worst),
            positions,
        })
    }
}

/// Reports on a run's journal, from its first turn to its committed end. The journal is only
/// read, and nothing is run again: no strategy or engine is composed. `limits` are the journal's.
///
/// # Errors
/// A journal that cannot be read or decoded, a manifest whose settings cannot be read, or a
/// figure that cannot be computed exactly.
pub async fn report<J: Journal>(journal: &mut J, limits: Limits) -> Result<Report, ReportError> {
    let recorded = recorded_manifest(journal, limits)
        .await
        .map_err(|error| match error {
            ManifestError::Store(error) => ReportError::Store(error),
            ManifestError::Decode(error) => ReportError::Manifest(error),
        })?;
    let mut collected = Collected::new(&NodeSetup::from_manifest(&recorded))?;

    let codec = Codec::new(limits);
    let mut bytes = vec![0; limits.turn_bytes()];
    let mut scratch = vec![0; limits.turn_bytes()];
    let mut frames = [Frame::default(); 32];
    let mut after = RecordSeq::BEFORE_FIRST;
    loop {
        let page = journal.read(after, &mut bytes, &mut frames).await?;
        let mut rest = bytes.as_slice();
        for frame in frames.iter().take(page.turns) {
            let (document, tail) = rest.split_at_checked(frame.len).ok_or(StoreError::Corrupt)?;
            rest = tail;
            collected.turn(&decode_turn(codec, document, &mut scratch)?)?;
            after = frame.end;
        }
        if page.turns == 0 {
            break;
        }
    }
    collected.finish()
}

fn table<T: Serialize>(path: &Path, header: &[&str], rows: &[T]) -> Result<(), ReportError> {
    let mut writer = csv::WriterBuilder::new().has_headers(false).from_path(path)?;
    writer.write_record(header)?;
    for row in rows {
        writer.serialize(row)?;
    }
    Ok(writer.flush()?)
}

impl Report {
    /// Writes `orders.csv`, `fills.csv`, `book.csv` and `summary.json` into `directory`, which
    /// is created if it is not there. Files of these names are replaced.
    ///
    /// # Errors
    /// A directory or file that cannot be written.
    pub fn write(&self, directory: &Path) -> Result<(), ReportError> {
        std::fs::create_dir_all(directory)?;
        table(&directory.join("orders.csv"), &ORDERS, &self.orders)?;
        table(&directory.join("fills.csv"), &FILLS, &self.fills)?;
        table(&directory.join("book.csv"), &BOOK, &self.book)?;
        let mut summary = serde_json::to_vec_pretty(&self.summary)?;
        summary.push(b'\n');
        Ok(std::fs::write(directory.join("summary.json"), summary)?)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test fails by panicking")]

    use super::Summary;

    /// `summary.schema.json` is the published schema; this keeps it that of what is written.
    #[test]
    fn the_published_schema_is_that_of_the_summary() {
        let generated = serde_json::to_string_pretty(&schemars::schema_for!(Summary)).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/summary.schema.json");
        if std::env::var_os("UPDATE_SCHEMA").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), generated);
    }

    /// The summaries committed as expected output are valid under the committed schema.
    #[test]
    fn the_committed_summaries_are_valid_under_the_committed_schema() {
        let root = env!("CARGO_MANIFEST_DIR");
        let read = |path: String| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };
        let validator = jsonschema::validator_for(&read(format!("{root}/summary.schema.json"))).unwrap();
        for summary in [
            "tests/golden/report/summary.json",
            "../example-strategies/examples/ticks/expected/summary.json",
            "../example-strategies/examples/bars/expected/summary.json",
        ] {
            let document = read(format!("{root}/{summary}"));
            let errors: Vec<_> = validator.iter_errors(&document).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{summary}: {errors:?}");
        }
    }
}
