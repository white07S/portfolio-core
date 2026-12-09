//! The simulated venue's state machine and its fill rules.

use clock::Timestamp;
use contracts::{ClientOrderId, ExecutionId, OrderSide, RejectCode};
use ids::{EvidenceId, ExecutionPhase, FeeId, InvalidId, PhaseId, SessionId};
use instruments::InstrumentError;
use market_data::{Bar, Quote};
use money::{MoneyError, Price, Quantity, Rounding, round_to_step};
use orders::{CancelOrder, Command, CommandOutcome, Execution, Fill, ModifyOrder, OrderEvent, PlaceOrder};

use portfolio::{ApplyError, Balance, ExecutionFee};
use rust_decimal::Decimal;

use crate::{Config, FeeTiming};

/// One thing the venue reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Order {
        client_order_id: ClientOrderId,
        event: OrderEvent,
    },
    Execution(Execution),
    /// A charge for an execution, reported under [`crate::FeeSchedule`]. It is the input the
    /// portfolio's book takes, with the id of the execution it names.
    Fee(ExecutionFee),
}

/// A report and the simulated time at which it becomes visible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timed {
    pub at: Timestamp,
    pub report: Report,
}

/// The answer to one command: its outcome, and the reports it caused, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub outcome: CommandOutcome,
    pub reports: Vec<Timed>,
}

/// The simulator could not do its arithmetic: a broken invariant, never a market condition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SimError {
    #[error(transparent)]
    Money(#[from] MoneyError),
    #[error("an execution id does not fit: {0}")]
    ExecutionId(#[from] InvalidId),
    #[error("the execution counter overflowed")]
    ExecutionCounter,
    #[error("a fee amount does not fit")]
    FeeAmount,
    #[error(transparent)]
    Fee(#[from] ApplyError),
}

#[derive(Debug, Clone, Copy)]
enum Life {
    /// Working, with this much left.
    Open(Quantity),
    Filled,
    Cancelled,
}

#[derive(Debug)]
struct Entry {
    id: ClientOrderId,
    side: OrderSide,
    /// The order's total quantity, filled part included.
    quantity: Quantity,
    limit: Price,
    phase: PhaseId,
    deadline_ms: i64,
    /// Bars that opened before this are not eligible for the order.
    placed_at: Timestamp,
    life: Life,
    /// What the order has filled so far, and the fee already charged for it.
    filled: Decimal,
    filled_notional: Decimal,
    charged: Decimal,
}

/// One side of the last quote, with what is left of its shown size.
#[derive(Debug, Clone, Copy)]
struct Level {
    price: Price,
    left: Option<Quantity>,
}

#[derive(Debug, Default)]
struct Touch {
    bid: Option<Level>,
    ask: Option<Level>,
}

/// The simulated venue for one instrument. Every method takes the simulated time `now` and
/// returns what became visible; the venue reads no clock and keeps no I/O.
///
/// Orders that match share what the market shows: a quote's size on a side is used up by the
/// orders that fill against it, and a bar's volume budget (`participation`) is shared by the
/// orders that fill on it, oldest order first.
#[derive(Debug)]
pub struct SimVenue {
    config: Config,
    orders: Vec<Entry>,
    touch: Touch,
    executions: u64,
    session: Option<SessionId>,
}

impl SimVenue {
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            orders: Vec::new(),
            touch: Touch::default(),
            executions: 0,
            session: None,
        }
    }

    /// The venue and account named on every execution.
    #[must_use]
    pub fn scope(&self) -> orders::Scope {
        self.config.scope
    }

    /// Names the session the venue takes new orders for, or `None` for any. A place for another
    /// session is refused with `NotPermitted`; orders already working are not touched. The
    /// simulator has no calendar: the caller says which session is open.
    pub fn set_session(&mut self, session: Option<SessionId>) {
        self.session = session;
    }

    /// Takes one command at `now`. A refusal is definitive and leaves nothing working.
    pub fn on_command(&mut self, now: Timestamp, command: Command) -> Result<Reply, SimError> {
        let mut reports = Vec::new();
        self.expire(now, &mut reports);
        let outcome = if command.is_expired(now.unix_millis()) {
            refused(RejectCode::TooLate)
        } else {
            match command {
                Command::Place(place) => self.place(now, place, &mut reports)?,
                Command::Modify(modify) => self.modify(now, modify, &mut reports)?,
                Command::Cancel(cancel) => self.cancel(now, &cancel, &mut reports),
            }
        };
        Ok(Reply {
            outcome,
            reports: oldest_first(reports),
        })
    }

    /// A quote replaces the last one and fills the working continuous orders it makes
    /// marketable, at its price. Other instruments' quotes are ignored.
    pub fn on_quote(&mut self, now: Timestamp, quote: &Quote) -> Result<Vec<Timed>, SimError> {
        let mut out = Vec::new();
        self.expire(now, &mut out);
        if quote.header.instrument != self.config.instrument {
            return Ok(out);
        }
        let level = |side: Option<(Price, Quantity)>| {
            side.map(|(price, size)| Level {
                price,
                left: Some(size),
            })
        };
        self.touch = Touch {
            bid: level(quote.bid),
            ask: level(quote.ask),
        };
        for entry in &mut self.orders {
            fill_from_touch(
                &self.config,
                &mut self.executions,
                &mut self.touch,
                entry,
                now,
                &mut out,
            )?;
        }
        Ok(oldest_first(out))
    }

    /// A closed bar. `closes` names the session this bar is the closing bar of, if it is one:
    /// the simulator has no calendar and learns it from the driver.
    ///
    /// A continuous order is eligible when the bar opened at or after the order was placed. A
    /// closing-auction order of the closing session fills at the bar's close when the close
    /// satisfies its limit, in full. Other instruments' bars are ignored.
    pub fn on_bar(
        &mut self,
        now: Timestamp,
        bar: &Bar,
        closes: Option<SessionId>,
    ) -> Result<Vec<Timed>, SimError> {
        let mut out = Vec::new();
        self.expire(now, &mut out);
        if bar.header.instrument != self.config.instrument {
            return Ok(out);
        }
        let mut budget = bar_budget(&self.config, bar)?;
        for entry in &mut self.orders {
            let Life::Open(left) = entry.life else { continue };
            let (qty, price) = match entry.phase.phase {
                ExecutionPhase::Continuous => {
                    let Some(price) = bar_price(entry, bar) else {
                        continue;
                    };
                    let Some(qty) = take(&mut budget, left)? else {
                        continue;
                    };
                    (qty, price)
                }
                ExecutionPhase::ClosingAuction => {
                    if closes != Some(entry.phase.session) || !satisfies(entry, bar.close) {
                        continue;
                    }
                    (left, bar.close)
                }
            };
            fill(
                &self.config,
                &mut self.executions,
                entry,
                now,
                qty,
                price,
                &mut out,
            )?;
        }
        Ok(oldest_first(out))
    }

    /// Lets time pass: working orders whose deadline has come are cancelled.
    pub fn poll(&mut self, now: Timestamp) -> Vec<Timed> {
        let mut out = Vec::new();
        self.expire(now, &mut out);
        out
    }

    fn expire(&mut self, now: Timestamp, out: &mut Vec<Timed>) {
        for entry in &mut self.orders {
            if matches!(entry.life, Life::Open(_)) && now.unix_millis() >= entry.deadline_ms {
                entry.life = Life::Cancelled;
                out.push(order_report(now, entry.id, OrderEvent::Cancelled));
            }
        }
    }

    fn place(
        &mut self,
        now: Timestamp,
        place: PlaceOrder,
        out: &mut Vec<Timed>,
    ) -> Result<CommandOutcome, SimError> {
        if self.orders.iter().any(|e| e.id == place.client_order_id) {
            return Ok(refused(RejectCode::Other));
        }
        if self.session.is_some_and(|open| open != place.phase.session) {
            return Ok(refused(RejectCode::NotPermitted));
        }
        let Some(limit) = place.limit_price else {
            // Only limit orders: a market order has no price to hold the fill rules to.
            return Ok(refused(RejectCode::NotPermitted));
        };
        if let Err(code) = check_grid(&self.config, limit, place.quantity) {
            return Ok(refused(code));
        }
        out.push(order_report(now, place.client_order_id, OrderEvent::Acknowledged));
        self.orders.push(Entry {
            id: place.client_order_id,
            side: place.side,
            quantity: place.quantity,
            limit,
            phase: place.phase,
            deadline_ms: place.deadline_ms,
            placed_at: now,
            life: Life::Open(place.quantity),
            filled: Decimal::ZERO,
            filled_notional: Decimal::ZERO,
            charged: Decimal::ZERO,
        });
        if let Some(entry) = self.orders.last_mut() {
            fill_from_touch(
                &self.config,
                &mut self.executions,
                &mut self.touch,
                entry,
                now,
                out,
            )?;
        }
        Ok(CommandOutcome::Success)
    }

    fn modify(
        &mut self,
        now: Timestamp,
        modify: ModifyOrder,
        out: &mut Vec<Timed>,
    ) -> Result<CommandOutcome, SimError> {
        let Some(entry) = self.orders.iter_mut().find(|e| e.id == modify.client_order_id) else {
            return Ok(refused(RejectCode::UnknownOrder));
        };
        let Life::Open(left) = entry.life else {
            return Ok(refused(RejectCode::TooLate));
        };
        if modify.phase != entry.phase {
            return Ok(refused(RejectCode::NotPermitted));
        }
        let quantity = modify.quantity.unwrap_or(entry.quantity);
        let limit = modify.limit_price.unwrap_or(entry.limit);
        if let Err(code) = check_grid(&self.config, limit, quantity) {
            return Ok(refused(code));
        }
        // What is left is the new total less what already filled; nothing left is a refusal.
        let filled = entry
            .quantity
            .to_decimal()
            .checked_sub(left.to_decimal())
            .ok_or(MoneyError::Overflow)?;
        let new_left = quantity
            .to_decimal()
            .checked_sub(filled)
            .ok_or(MoneyError::Overflow)?;
        let Ok(new_left) = Quantity::from_decimal(new_left) else {
            return Ok(refused(RejectCode::InvalidQuantity));
        };
        entry.quantity = quantity;
        entry.limit = limit;
        entry.deadline_ms = modify.deadline_ms;
        entry.life = Life::Open(new_left);
        let id = entry.id;
        out.push(order_report(
            now,
            id,
            OrderEvent::Modified {
                quantity,
                limit_price: Some(limit),
            },
        ));
        out.push(order_report(
            now,
            id,
            OrderEvent::CommandConfirmed {
                command_id: modify.command_id,
            },
        ));
        if let Some(entry) = self.orders.iter_mut().find(|e| e.id == id) {
            fill_from_touch(
                &self.config,
                &mut self.executions,
                &mut self.touch,
                entry,
                now,
                out,
            )?;
        }
        Ok(CommandOutcome::Success)
    }

    fn cancel(&mut self, now: Timestamp, cancel: &CancelOrder, out: &mut Vec<Timed>) -> CommandOutcome {
        let Some(entry) = self.orders.iter_mut().find(|e| e.id == cancel.client_order_id) else {
            return refused(RejectCode::UnknownOrder);
        };
        if !matches!(entry.life, Life::Open(_)) {
            return refused(RejectCode::TooLate);
        }
        entry.life = Life::Cancelled;
        out.push(order_report(now, entry.id, OrderEvent::Cancelled));
        out.push(order_report(
            now,
            entry.id,
            OrderEvent::CommandConfirmed {
                command_id: cancel.command_id,
            },
        ));
        CommandOutcome::Success
    }
}

/// The instrument's own grids, as the risk checks use them, so a node's rounding bug shows.
fn check_grid(config: &Config, limit: Price, quantity: Quantity) -> Result<(), RejectCode> {
    config.spec.check_order(limit, quantity).map_err(|e| match e {
        InstrumentError::OffTick | InstrumentError::NonPositivePrice => RejectCode::InvalidPrice,
        InstrumentError::OffLot | InstrumentError::BelowMinNotional => RejectCode::InvalidQuantity,
        InstrumentError::Value(_) | InstrumentError::InvalidSpec | InstrumentError::InvalidTickTable => {
            RejectCode::Other
        }
    })
}

fn refused(code: RejectCode) -> CommandOutcome {
    CommandOutcome::Refused { code }
}

/// Orders reports by time. The sort is stable, so reports at one time keep the order they were
/// made in (an execution before its fee); a fee that leads its fill comes first.
fn oldest_first(mut reports: Vec<Timed>) -> Vec<Timed> {
    reports.sort_by_key(|timed| timed.at);
    reports
}

fn order_report(at: Timestamp, client_order_id: ClientOrderId, event: OrderEvent) -> Timed {
    Timed {
        at,
        report: Report::Order {
            client_order_id,
            event,
        },
    }
}

/// Takes up to `want` from what `budget` has left and returns what was taken, or `None` when
/// nothing is left.
fn take(budget: &mut Option<Quantity>, want: Quantity) -> Result<Option<Quantity>, MoneyError> {
    let Some(have) = *budget else { return Ok(None) };
    if want >= have {
        *budget = None;
        Ok(Some(have))
    } else {
        *budget = Some(have.checked_sub(want)?);
        Ok(Some(want))
    }
}

/// A buy is satisfied at `price` at or below its limit, a sell at or above.
fn satisfies(entry: &Entry, price: Price) -> bool {
    match entry.side {
        OrderSide::Buy => price <= entry.limit,
        OrderSide::Sell => price >= entry.limit,
    }
}

/// Fills a continuous order against the last quote: at the touch price, never at its own
/// limit, for at most what the touch still shows.
fn fill_from_touch(
    config: &Config,
    counter: &mut u64,
    touch: &mut Touch,
    entry: &mut Entry,
    now: Timestamp,
    out: &mut Vec<Timed>,
) -> Result<(), SimError> {
    let Life::Open(left) = entry.life else {
        return Ok(());
    };
    if entry.phase.phase != ExecutionPhase::Continuous {
        return Ok(());
    }
    let level = match entry.side {
        OrderSide::Buy => touch.ask.as_mut(),
        OrderSide::Sell => touch.bid.as_mut(),
    };
    let Some(level) = level else { return Ok(()) };
    if !satisfies(entry, level.price) {
        return Ok(());
    }
    if let Some(qty) = take(&mut level.left, left)? {
        fill(config, counter, entry, now, qty, level.price, out)?;
    }
    Ok(())
}

/// Where a continuous order trades on a bar, if the bar reaches its limit: the open when the
/// open already satisfies it, otherwise the limit. The order of prices inside a bar is not
/// claimed.
fn bar_price(entry: &Entry, bar: &Bar) -> Option<Price> {
    if bar.open_time < entry.placed_at {
        return None;
    }
    let reaches = match entry.side {
        OrderSide::Buy => bar.low <= entry.limit,
        OrderSide::Sell => bar.high >= entry.limit,
    };
    if !reaches {
        return None;
    }
    Some(if satisfies(entry, bar.open) {
        bar.open
    } else {
        entry.limit
    })
}

/// What the orders together may fill on a bar: the participation share of its volume, rounded
/// down to the lot.
fn bar_budget(config: &Config, bar: &Bar) -> Result<Option<Quantity>, MoneyError> {
    let share = bar
        .volume
        .to_decimal()
        .checked_mul(config.participation)
        .ok_or(MoneyError::Overflow)?;
    let share = round_to_step(share, config.spec.lot(), Rounding::Down)?;
    if share.is_zero() {
        Ok(None)
    } else {
        Quantity::from_decimal(share).map(Some)
    }
}

fn fill(
    config: &Config,
    counter: &mut u64,
    entry: &mut Entry,
    now: Timestamp,
    qty: Quantity,
    price: Price,
    out: &mut Vec<Timed>,
) -> Result<(), SimError> {
    let Life::Open(left) = entry.life else {
        return Ok(());
    };
    entry.life = if qty >= left {
        Life::Filled
    } else {
        Life::Open(left.checked_sub(qty)?)
    };
    *counter = counter.checked_add(1).ok_or(SimError::ExecutionCounter)?;
    let execution_id = ExecutionId::new(format!("sim-{counter}"))?;
    let fee = fee_for(config, entry, *counter, execution_id, qty, price, now)?;
    let (fee_at, fill_at) = match config.fees.timing {
        FeeTiming::WithFill => (now, now),
        FeeTiming::After(delay) => (now.plus(delay), now),
        FeeTiming::Before(lead) => (now, now.plus(lead)),
    };
    let execution = Report::Execution(Execution {
        scope: config.scope,
        instrument: config.instrument,
        client_order_id: entry.id,
        side: entry.side,
        fill: Fill {
            execution_id,
            quantity: qty,
            price,
            executed_at: now,
        },
        currency: config.spec.settlement(),
    });
    // The execution is listed before its fee, so equal times keep that order.
    out.push(Timed {
        at: fill_at,
        report: execution,
    });
    out.push(Timed {
        at: fee_at,
        report: Report::Fee(fee),
    });
    Ok(())
}

/// What this execution adds to the order's fee under the schedule. Fee ids and evidence ids
/// are numbered with the execution.
fn fee_for(
    config: &Config,
    entry: &mut Entry,
    counter: u64,
    execution: ExecutionId,
    qty: Quantity,
    price: Price,
    now: Timestamp,
) -> Result<ExecutionFee, SimError> {
    let notional: Decimal = money::notional(price, qty).to_decimal()?;
    let filled = entry
        .filled
        .checked_add(qty.to_decimal())
        .ok_or(SimError::FeeAmount)?;
    let filled_notional = entry
        .filled_notional
        .checked_add(notional)
        .ok_or(SimError::FeeAmount)?;
    let owed = config
        .fees
        .owed(filled, filled_notional)
        .ok_or(SimError::FeeAmount)?;
    let amount = owed.checked_sub(entry.charged).ok_or(SimError::FeeAmount)?;
    entry.filled = filled;
    entry.filled_notional = filled_notional;
    entry.charged = owed;
    Ok(ExecutionFee::new(
        config.scope,
        FeeId::new(format!("sim-fee-{counter}"))?,
        execution,
        Balance::new(amount, config.spec.settlement()),
        now,
        EvidenceId::new(format!("sim-{counter}"))?,
    )?)
}
