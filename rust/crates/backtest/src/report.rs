//! The report of a run. Its journal is the only data read: the node's setup comes from the
//! manifest, the journal is replayed turn by turn, and orders, the book and reference prices are
//! read from the replayed node. No engine rule is computed a second time here.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use clock::Timestamp;
use contracts::OrderSide;
use controls_engine::Detector;
use data_engine::FieldSetting;
use ids::{ClientOrderId, ExecutionId, InstrumentId, StrategyTag};
use journal::{BuildId, Codec, CodecError, Frame, Journal, Limits, RecordSeq, StoreError};
use market_data::SourceTag;
use money::arithmetic::{exact_add, exact_mul, exact_sub};
use money::{Currency, MoneyError, Price};
use node::{CommandData, DurableTurn, Fact, OutputData, ProductionChain, RestoreError, decode_turn};
use node_runtime::{Replay, ReplayError, ReplaySetupError};
use orders::Status;
use portfolio::{Book, FeeStatus};
use rust_decimal::Decimal;
use serde::Serialize;
use strategy_engine::Strategy;

use crate::run::{ManifestError, recorded_manifest};
use crate::setup::{NodeSetup, SetupError};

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
    #[error("cannot replay this journal with this setup and build")]
    ReplaySetup(#[from] ReplaySetupError),
    #[error("cannot decode a turn of the journal")]
    Decode(#[from] RestoreError),
    /// A turn came out differently.
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error("a figure cannot be computed exactly")]
    Money(#[from] MoneyError),
    /// More than one open position in one currency, which a run of this crate cannot make.
    #[error("the book holds more than one position in a currency")]
    Positions,
    #[error("an order or a book of the journal is not in the replayed state")]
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
    /// The time of the reference price that values the open position; null when flat.
    valued_at: Option<i64>,
    valuation_basis: Option<String>,
    max_drawdown: String,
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

/// The value of one currency of the book: cash and its one open position.
struct Valued {
    currency: Currency,
    cash: Decimal,
    open: Option<(InstrumentId, Decimal, Decimal)>,
}

impl Valued {
    /// Each currency of the book's cash, with the position held in it.
    fn of(book: &Book) -> Result<Vec<Self>, ReportError> {
        book.cash()
            .iter()
            .map(|cash| {
                let mut open = book.positions().filter(|(_, position)| {
                    !position.quantity().is_zero() && position.cost_basis().currency() == cash.currency()
                });
                let first = open.next().map(|(instrument, position)| {
                    (instrument, position.quantity(), position.cost_basis().amount())
                });
                if open.next().is_some() {
                    return Err(ReportError::Positions);
                }
                Ok(Self {
                    currency: cash.currency(),
                    cash: cash.amount(),
                    open: first,
                })
            })
            .collect()
    }

    /// Cash plus the position at `price`; unknown without a price for an open position.
    fn equity(&self, price: Option<Price>) -> Result<Option<Decimal>, MoneyError> {
        match (self.open, price) {
            (None, _) => Ok(Some(self.cash)),
            (Some((_, quantity, _)), Some(price)) => {
                exact_add(self.cash, exact_mul(quantity, price.to_decimal())?).map(Some)
            }
            (Some(_), None) => Ok(None),
        }
    }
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

/// What has been read from the turns replayed so far.
struct Collected {
    scope: orders::Scope,
    /// The configured reference field of each instrument.
    basis: BTreeMap<InstrumentId, &'static str>,
    opening: Vec<(Currency, Decimal)>,
    drawdowns: BTreeMap<String, Drawdown>,
    marks: BTreeMap<InstrumentId, Mark>,
    revision: Option<u64>,
    turns: u64,
    orders: Vec<OrderRow>,
    order_rows: BTreeMap<ClientOrderId, usize>,
    fills: Vec<FillRow>,
    traded: BTreeMap<String, Traded>,
    fill_rows: BTreeMap<ExecutionId, usize>,
    fees: BTreeMap<ExecutionId, Decimal>,
    refusals: BTreeMap<String, u64>,
    book: Vec<BookRow>,
}

type Replayed<S> = Replay<ProductionChain, node::Production<S>>;

impl Collected {
    /// Reads the outputs of a turn and the state it left.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "the report reads four facts; any other, new ones included, is not in it"
    )]
    fn turn<S: Strategy>(
        &mut self,
        replay: &Replayed<S>,
        stored: &DurableTurn<CommandData>,
    ) -> Result<(), ReportError> {
        let turn = stored.input().turn_id().seq().get();
        let now = replay.now();
        self.turns = self.turns.saturating_add(1);
        let mut changed = Vec::new();
        let mut refused = Vec::new();
        for record in stored.outputs() {
            let OutputData::Fact(fact) = record.payload() else {
                continue;
            };
            match fact {
                Fact::Rejected(error) => {
                    let code = error.code.wire_name();
                    count(&mut self.refusals, code);
                    if let Some(id) = error.correlation.client_order_id {
                        refused.push((id, code));
                    }
                }
                Fact::Order(change) => {
                    self.order(replay, turn, change.client_order_id, change.status)?;
                    changed.push(change.client_order_id);
                }
                Fact::Portfolio(fill) => {
                    let notional = exact_mul(fill.filled.to_decimal(), fill.price.to_decimal())?;
                    let currency = fill.cash.currency().code().to_string();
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
                Fact::Fee(fee) if fee.status == FeeStatus::Applied => {
                    let total = self.fees.entry(fee.execution).or_default();
                    *total = exact_add(*total, fee.amount.amount())?;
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
        self.value(replay, turn, now)
    }

    fn order<S: Strategy>(
        &mut self,
        replay: &Replayed<S>,
        turn: u64,
        id: ClientOrderId,
        status: Status,
    ) -> Result<(), ReportError> {
        let status = status_name(status);
        let (row, command_id, filled, reject) = replay.node().read(|state| {
            let views = state.get().views();
            let tracked = views.execution.get().order(&id).ok_or(ReportError::Missing)?;
            let order = tracked.order();
            let row = match self.order_rows.get(&id) {
                Some(_) => None,
                None => Some(OrderRow {
                    client_order_id: id.as_str().to_owned(),
                    command_id: None,
                    venue: order.scope().venue().as_str().to_owned(),
                    account: order.scope().account().as_str().to_owned(),
                    instrument: order.instrument().as_str().to_owned(),
                    side: name(&order.side())?,
                    limit: order.limit_price().map(|limit| text(limit.to_decimal())),
                    quantity: text(order.quantity().to_decimal()),
                    filled: String::new(),
                    first_status: status,
                    first_turn: turn,
                    last_status: status,
                    last_turn: turn,
                    refusal_code: None,
                    changes: String::new(),
                    venue_rejection: None,
                }),
            };
            let command_id = tracked
                .place()
                .map(|issued| issued.command_id.as_str().to_owned());
            let filled = text(order.filled().to_decimal());
            let reject = order.reject_code().map(|code| name(&code)).transpose()?;
            Ok::<_, ReportError>((row, command_id, filled, reject))
        })?;
        if let Some(row) = row {
            self.order_rows.insert(id, self.orders.len());
            self.orders.push(row);
        }
        let row = self
            .order_rows
            .get(&id)
            .and_then(|row| self.orders.get_mut(*row))
            .ok_or(ReportError::Missing)?;
        row.command_id = command_id.or_else(|| row.command_id.take());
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

    /// Marks the book at the prices usable now, and writes its rows if the turn changed it.
    fn value<S: Strategy>(
        &mut self,
        replay: &Replayed<S>,
        turn: u64,
        now: Timestamp,
    ) -> Result<(), ReportError> {
        let (revision, valued, usable) = replay.node().read(|state| {
            let views = state.get().views();
            let portfolio = views.portfolio.get();
            let book = portfolio.book(&self.scope).ok_or(ReportError::Missing)?;
            let data = views.data.get();
            let usable: BTreeMap<_, _> = self
                .basis
                .keys()
                .filter_map(|instrument| {
                    let price = data.reference(instrument, now).ok()?;
                    Some((*instrument, price))
                })
                .collect();
            Ok::<_, ReportError>((portfolio.revision(&self.scope), Valued::of(book)?, usable))
        })?;
        for (instrument, price) in &usable {
            self.marks.insert(
                *instrument,
                Mark {
                    price: *price,
                    at: now,
                },
            );
        }
        let changed = self.revision != revision;
        self.revision = revision;
        for value in valued {
            let instrument = value.open.map(|(instrument, ..)| instrument);
            let price = instrument.and_then(|instrument| usable.get(&instrument).copied());
            let equity = value.equity(price)?;
            let currency = value.currency.code().to_string();
            if let Some(equity) = equity {
                self.drawdowns.entry(currency.clone()).or_default().mark(equity)?;
            }
            if changed {
                self.book.push(BookRow {
                    turn,
                    time: now.unix_nanos(),
                    currency,
                    instrument: instrument.map(|instrument| instrument.as_str().to_owned()),
                    position: value.open.map(|(_, quantity, _)| text(quantity)),
                    cash: text(value.cash),
                    reference_price: price.map(|price| text(price.to_decimal())),
                    valuation_basis: instrument
                        .and_then(|instrument| self.basis.get(&instrument))
                        .map(|basis| (*basis).to_owned()),
                    equity: equity.map(text),
                });
            }
        }
        Ok(())
    }

    /// The report, with the totals of the book the last turn left.
    fn finish<S: Strategy>(mut self, replay: &Replayed<S>) -> Result<Report, ReportError> {
        for (execution, fee) in &self.fees {
            if let Some(row) = self
                .fill_rows
                .get(execution)
                .and_then(|row| self.fills.get_mut(*row))
            {
                row.fee = Some(text(*fee));
            }
        }
        let currencies = replay.node().read(|state| {
            let views = state.get().views();
            let book = views
                .portfolio
                .get()
                .book(&self.scope)
                .ok_or(ReportError::Missing)?;
            Valued::of(book)?
                .into_iter()
                .map(|value| self.currency(book, &value))
                .collect::<Result<Vec<_>, _>>()
        })?;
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

    fn currency(&self, book: &Book, value: &Valued) -> Result<CurrencySummary, ReportError> {
        let currency = value.currency.code().to_string();
        let traded = self.traded.get(&currency).copied().unwrap_or_default();
        let sides = |[buy, sell]: [Decimal; 2]| Sides {
            buy: text(buy),
            sell: text(sell),
        };
        let [bought, sold] = traded.notional;
        let mut realized = Decimal::ZERO;
        for (_, position) in book.positions() {
            if position.realized_profit().currency() == value.currency {
                realized = exact_add(realized, position.realized_profit().amount())?;
            }
        }
        let fees = book
            .applied_fees()
            .iter()
            .find(|fees| fees.currency() == value.currency)
            .map_or(Decimal::ZERO, |fees| fees.amount());

        let mark = value
            .open
            .and_then(|(instrument, ..)| self.marks.get(&instrument));
        let equity = value.equity(mark.map(|mark| mark.price))?;
        let unrealized = match (value.open, mark) {
            (None, _) => Some(Decimal::ZERO),
            (Some((_, held, basis)), Some(mark)) => {
                Some(exact_sub(exact_mul(held, mark.price.to_decimal())?, basis)?)
            }
            (Some(_), None) => None,
        };
        let mut drawdown = self.drawdowns.get(&currency).copied().unwrap_or_default();
        if let Some(equity) = equity {
            drawdown.mark(equity)?;
        }
        let opening = self
            .opening
            .iter()
            .find(|(opened, _)| *opened == value.currency)
            .map_or(Decimal::ZERO, |(_, cash)| *cash);
        Ok(CurrencySummary {
            currency,
            opening_cash: text(opening),
            ending_cash: text(value.cash),
            filled_quantity: sides(traded.quantity),
            filled_notional: sides(traded.notional),
            turnover: text(exact_add(bought, sold)?),
            fees: text(fees),
            realized_profit: text(realized),
            unrealized_profit: unrealized.map(text),
            ending_equity: equity.map(text),
            valued_at: mark.map(|mark| mark.at.unix_nanos()),
            valuation_basis: value
                .open
                .and_then(|(instrument, ..)| self.basis.get(&instrument))
                .map(|basis| (*basis).to_owned()),
            max_drawdown: text(drawdown.worst),
        })
    }
}

/// What the program that ran a backtest supplies to report on it: its code and how it reads and
/// writes its journals. Nothing of the run itself, which is read from the journal.
pub struct RunProgram<'a, S> {
    /// The run's strategies, made anew.
    pub strategies: Vec<(StrategyTag, S)>,
    pub detectors: &'a [Arc<dyn Detector>],
    /// The journal's limits.
    pub limits: Limits,
    /// [`node_runtime::Config::source`].
    pub source: SourceTag,
    /// Names the strategy implementations and their version.
    pub strategy_id: BuildId,
    pub build_id: BuildId,
}

/// Reports on a run's journal, from its first turn to its committed end. The journal is only
/// read. It is replayed on a node of the setup its manifest recorded, with the code `program`
/// supplies, and every turn must come out as recorded.
///
/// # Errors
/// A journal of other strategies or another build, a turn that comes out differently, or a figure that
/// cannot be computed exactly.
pub async fn report<S: Strategy, J: Journal>(
    journal: &mut J,
    program: RunProgram<'_, S>,
) -> Result<Report, ReportError> {
    let recorded = recorded_manifest(journal, program.limits)
        .await
        .map_err(|error| match error {
            ManifestError::Store(error) => ReportError::Store(error),
            ManifestError::Decode(error) => ReportError::Manifest(error),
        })?;
    let setup = NodeSetup::from_manifest(&recorded);
    let expected = setup.manifest(
        recorded.stream_id(),
        recorded.manifest_id(),
        program.strategy_id,
        program.build_id,
    );
    let (node, chain) = setup.compose(program.strategies, program.detectors)?;
    let mut replay = Replay::try_new(node, chain, &recorded, &expected, program.source)?;

    let (scope, _) = setup.book()?;
    let basis = setup
        .data()?
        .references
        .iter()
        .map(|reference| {
            let field = match reference.field {
                FieldSetting::Midpoint => "midpoint",
                FieldSetting::TradePrice => "trade_price",
                FieldSetting::BarClose => "bar_close",
            };
            (reference.instrument, field)
        })
        .collect();
    let (opening, revision) = replay.node().read(|state| {
        let views = state.get().views();
        let portfolio = views.portfolio.get();
        let book = portfolio.book(&scope).ok_or(ReportError::Missing)?;
        let opening: Vec<_> = book
            .cash()
            .iter()
            .map(|cash| (cash.currency(), cash.amount()))
            .collect();
        Ok::<_, ReportError>((opening, portfolio.revision(&scope)))
    })?;
    let mut collected = Collected {
        scope,
        basis,
        drawdowns: opening
            .iter()
            .map(|(currency, cash)| {
                let drawdown = Drawdown {
                    peak: *cash,
                    worst: Decimal::ZERO,
                };
                (currency.code().to_string(), drawdown)
            })
            .collect(),
        opening,
        marks: BTreeMap::new(),
        revision,
        turns: 0,
        orders: Vec::new(),
        order_rows: BTreeMap::new(),
        fills: Vec::new(),
        traded: BTreeMap::new(),
        fill_rows: BTreeMap::new(),
        fees: BTreeMap::new(),
        refusals: BTreeMap::new(),
        book: Vec::new(),
    };

    let codec = Codec::new(program.limits);
    let mut bytes = vec![0; program.limits.turn_bytes()];
    let mut scratch = vec![0; program.limits.turn_bytes()];
    let mut frames = [Frame::default(); 32];
    let mut after = RecordSeq::BEFORE_FIRST;
    loop {
        let page = journal.read(after, &mut bytes, &mut frames).await?;
        let mut rest = bytes.as_slice();
        for frame in frames.iter().take(page.turns) {
            let (document, tail) = rest.split_at_checked(frame.len).ok_or(StoreError::Corrupt)?;
            rest = tail;
            let stored = decode_turn(codec, document, &mut scratch)?;
            replay.turn(&stored)?;
            collected.turn(&replay, &stored)?;
            after = frame.end;
        }
        if page.turns == 0 {
            break;
        }
    }
    collected.finish(&replay)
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
}
