//! The simulated venue's state machine and its fill rules.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide, RejectCode};
use ids::{EvidenceId, ExecutionPhase, FeeId, InstrumentId, InvalidId, PhaseId, SessionId};
use instruments::InstrumentError;
use market_data::{Bar, Quote};
use money::{MoneyError, Price, Quantity, Rounding, round_to_step};
use orders::{CancelOrder, Command, CommandOutcome, Execution, Fill, ModifyOrder, OrderEvent, PlaceOrder};

use portfolio::{ApplyError, Balance, ExecutionFee};
use rust_decimal::Decimal;

use crate::config::Market;
use crate::{Action, Config, FeeTiming, Script};

mod queries;

pub use queries::Answered;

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
    /// The link to the venue dropped (`connected` false) or came back.
    Session {
        connected: bool,
    },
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
    #[error("an order is held for an instrument the venue does not trade")]
    UnknownInstrument,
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
    instrument: InstrumentId,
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
    /// Faults armed for this order's coming fills.
    quirks: Quirks,
}

/// What a script has armed for an order's fills; each is spent as it is used.
#[derive(Debug, Default)]
struct Quirks {
    /// Sizes the next fills are cut into.
    split: VecDeque<Quantity>,
    /// The next execution is repeated this much later, and whether the copy conflicts.
    echo: Option<(Duration, bool)>,
    /// The next execution is held back this much behind its fee.
    fee_lead: Option<Duration>,
}

impl Quirks {
    /// Arms what `action` asks for the order's fills, if it is one of those.
    fn arm(&mut self, action: &Action) {
        match action {
            Action::PartialFills(sizes) => self.split = sizes.iter().copied().collect(),
            Action::Duplicate(after) => self.echo = Some((*after, false)),
            Action::Conflict(after) => self.echo = Some((*after, true)),
            Action::FeeBeforeFill(lead) => self.fee_lead = Some(*lead),
            Action::Reject(_)
            | Action::Unknown { .. }
            | Action::Delay(_)
            | Action::Late(_)
            | Action::Disconnect(_)
            | Action::CancelRace => {}
        }
    }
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

/// A command that reached the venue, and what the venue did with it.
#[derive(Debug)]
struct Received {
    command_id: CommandId,
    client_order_id: ClientOrderId,
    kind: Kind,
    /// `None` when it was taken.
    refused: Option<RejectCode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Place,
    Modify,
    Cancel,
}

/// The simulated venue for one or more instruments. Every method takes the simulated time `now` and
/// returns what became visible; the venue reads no clock and keeps no I/O.
///
/// Orders that match share what their instrument's market shows: a quote's size on a side is
/// used up by the orders that fill against it, and a bar's volume budget (`participation`) is
/// shared by the orders that fill on it, oldest order first. Instruments do not share either.
#[derive(Debug)]
pub struct SimVenue {
    config: Config,
    orders: Vec<Entry>,
    /// The last quote of each instrument that has had one.
    touches: BTreeMap<InstrumentId, Touch>,
    /// Every execution made, oldest first; a report is answered from these.
    executions: Vec<Execution>,
    session: Option<SessionId>,
    script: Script,
    commands: u64,
    places: u64,
    /// Every command that reached the venue; a query is answered from these.
    received: Vec<Received>,
    /// Commands answered `Unknown`.
    unknowns: Vec<CommandId>,
    /// Commands still on their way, and when each arrives.
    late: Vec<(Timestamp, Command)>,
    /// While the link is down: when it comes back.
    down_until: Option<Timestamp>,
    /// What the link being down kept from being reported.
    lost: Vec<Timed>,
    /// Reports handed out that are not visible yet; a dropped link takes them back.
    in_flight: Vec<Timed>,
}

impl SimVenue {
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            orders: Vec::new(),
            touches: BTreeMap::new(),
            executions: Vec::new(),
            session: None,
            script: Script::new(),
            commands: 0,
            places: 0,
            received: Vec::new(),
            unknowns: Vec::new(),
            late: Vec::new(),
            down_until: None,
            lost: Vec::new(),
            in_flight: Vec::new(),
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

    /// Adds faults to the script; see [`Script`]. Entries match commands taken from now on, and
    /// command numbers count every command the venue has taken.
    pub fn script(&mut self, script: Script) {
        self.script.extend(script);
    }

    /// Whether a command that was answered `Unknown` took effect; `None` if it was not.
    #[must_use]
    pub fn applied(&self, command: &CommandId) -> Option<bool> {
        self.unknowns.contains(command).then(|| {
            self.received
                .iter()
                .any(|seen| seen.command_id == *command && seen.refused.is_none())
        })
    }

    /// When the link comes back, while it is down.
    #[must_use]
    pub fn down_until(&self) -> Option<Timestamp> {
        self.down_until
    }

    /// What a dropped link kept from being reported, in the order it happened.
    #[must_use]
    pub fn lost(&self) -> &[Timed] {
        &self.lost
    }

    /// Takes one command at `now`. A refusal is definitive and leaves nothing working.
    pub fn on_command(&mut self, now: Timestamp, command: Command) -> Result<Reply, SimError> {
        let mut reports = Vec::new();
        self.expire(now, &mut reports)?;
        self.commands = self.commands.saturating_add(1);
        let place = matches!(command, Command::Place(_)).then(|| {
            self.places = self.places.saturating_add(1);
            self.places
        });
        let action = self.script.take(self.commands, place, &command);
        let command_id = *command.command_id();
        let mut caused = Vec::new();
        let outcome = match &action {
            Some(Action::Reject(code)) => {
                self.note(&command, Some(*code));
                refused(*code)
            }
            Some(Action::Unknown { applied: false }) => {
                self.unknowns.push(command_id);
                CommandOutcome::Unknown
            }
            Some(Action::Late(by)) => {
                self.unknowns.push(command_id);
                self.late.push((now.plus(*by), command));
                CommandOutcome::Unknown
            }
            _ => {
                let outcome = self.receive(now, command, action.as_ref(), &mut caused)?;
                if matches!(action, Some(Action::Unknown { .. })) {
                    self.unknowns.push(command_id);
                    CommandOutcome::Unknown
                } else {
                    outcome
                }
            }
        };
        if let Some(Action::Delay(by)) = action {
            for timed in &mut caused {
                timed.at = timed.at.plus(by);
            }
        }
        reports.append(&mut caused);
        if let Some(Action::Disconnect(by)) = action {
            let back = now.plus(by);
            self.down_until = Some(back);
            self.drop_in_flight(now, back);
            reports = self.deliver(now, reports);
            reports.push(session_report(now, false));
            reports.push(session_report(now.plus(by), true));
            reports = oldest_first(reports);
        } else {
            reports = self.deliver(now, reports);
        }
        Ok(Reply { outcome, reports })
    }

    /// A quote replaces the last one and fills the working continuous orders of its
    /// instrument it makes marketable, at its price. A quote of an instrument the venue does not
    /// trade is ignored.
    pub fn on_quote(&mut self, now: Timestamp, quote: &Quote) -> Result<Vec<Timed>, SimError> {
        let mut out = Vec::new();
        self.expire(now, &mut out)?;
        if self.config.market(&quote.header.instrument).is_none() {
            return Ok(self.deliver(now, out));
        }
        let level = |side: Option<(Price, Quantity)>| {
            side.map(|(price, size)| Level {
                price,
                left: Some(size),
            })
        };
        let touch = self.touches.entry(quote.header.instrument).or_default();
        *touch = Touch {
            bid: level(quote.bid),
            ask: level(quote.ask),
        };
        for entry in self
            .orders
            .iter_mut()
            .filter(|e| e.instrument == quote.header.instrument)
        {
            fill_from_touch(&self.config, &mut self.executions, touch, entry, now, &mut out)?;
        }
        Ok(self.deliver(now, out))
    }

    /// A closed bar. `closes` names the session this bar is the closing bar of, if it is one:
    /// the simulator has no calendar and learns it from the driver.
    ///
    /// A continuous order is eligible when the bar opened at or after the order was placed. A
    /// closing-auction order of the closing session fills at the bar's close when the close
    /// satisfies its limit, in full. A bar of an instrument the venue does not trade is
    /// ignored.
    pub fn on_bar(
        &mut self,
        now: Timestamp,
        bar: &Bar,
        closes: Option<SessionId>,
    ) -> Result<Vec<Timed>, SimError> {
        let mut out = Vec::new();
        self.expire(now, &mut out)?;
        let Some(market) = self.config.market(&bar.header.instrument) else {
            return Ok(self.deliver(now, out));
        };
        let mut budget = bar_budget(market, bar)?;
        for entry in self
            .orders
            .iter_mut()
            .filter(|e| e.instrument == bar.header.instrument)
        {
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
        Ok(self.deliver(now, out))
    }

    /// The earliest time at which [`SimVenue::poll`] has something to do: a late command
    /// arrives or a working order reaches its deadline. `None` while neither is waiting.
    #[must_use]
    pub fn next_due(&self) -> Option<Timestamp> {
        let deadlines = self
            .orders
            .iter()
            .filter(|entry| matches!(entry.life, Life::Open(_)))
            .map(|entry| Timestamp::from_unix_millis(entry.deadline_ms));
        self.late.iter().map(|(at, _)| *at).chain(deadlines).min()
    }

    /// Lets time pass: commands that were on their way arrive, and working orders whose
    /// deadline has come are cancelled.
    pub fn poll(&mut self, now: Timestamp) -> Result<Vec<Timed>, SimError> {
        let mut out = Vec::new();
        self.expire(now, &mut out)?;
        Ok(self.deliver(now, out))
    }

    /// Takes a command that has reached the venue and keeps what became of it.
    fn receive(
        &mut self,
        now: Timestamp,
        command: Command,
        action: Option<&Action>,
        out: &mut Vec<Timed>,
    ) -> Result<CommandOutcome, SimError> {
        let seen = command.clone();
        let outcome = self.take_command(now, command, action, out)?;
        let code = match outcome {
            CommandOutcome::Refused { code } => Some(code),
            CommandOutcome::Success | CommandOutcome::Unknown => None,
        };
        self.note(&seen, code);
        Ok(outcome)
    }

    fn note(&mut self, command: &Command, refused: Option<RejectCode>) {
        let kind = match command {
            Command::Place(_) => Kind::Place,
            Command::Modify(_) => Kind::Modify,
            Command::Cancel(_) => Kind::Cancel,
        };
        self.received.push(Received {
            command_id: *command.command_id(),
            client_order_id: *command.client_order_id(),
            kind,
            refused,
        });
    }

    /// Runs one command; `action` may arm the order's fills or stage a cancel race.
    fn take_command(
        &mut self,
        now: Timestamp,
        command: Command,
        action: Option<&Action>,
        out: &mut Vec<Timed>,
    ) -> Result<CommandOutcome, SimError> {
        if command.is_expired(now.unix_millis()) {
            return Ok(refused(RejectCode::TooLate));
        }
        if let (Some(Action::CancelRace), Command::Cancel(cancel)) = (action, &command) {
            self.race(now, cancel, out)?;
        }
        match command {
            Command::Place(place) => {
                let mut quirks = Quirks::default();
                if let Some(action) = action {
                    quirks.arm(action);
                }
                self.place(now, place, quirks, out)
            }
            Command::Modify(modify) => {
                self.arm(&modify.client_order_id, action);
                self.modify(now, modify, out)
            }
            Command::Cancel(cancel) => {
                self.arm(&cancel.client_order_id, action);
                Ok(self.cancel(now, &cancel, out))
            }
        }
    }

    /// Adds what `action` asks for to the order's armed faults; one it does not ask for is
    /// left as it was.
    fn arm(&mut self, id: &ClientOrderId, action: Option<&Action>) {
        if let (Some(action), Some(entry)) = (action, self.orders.iter_mut().find(|e| e.id == *id)) {
            entry.quirks.arm(action);
        }
    }

    /// A working order fills in full at its limit, as a cancel for it is on its way.
    fn race(&mut self, now: Timestamp, cancel: &CancelOrder, out: &mut Vec<Timed>) -> Result<(), SimError> {
        let Some(entry) = self.orders.iter_mut().find(|e| e.id == cancel.client_order_id) else {
            return Ok(());
        };
        if let Life::Open(left) = entry.life {
            let price = entry.limit;
            fill(&self.config, &mut self.executions, entry, now, left, price, out)?;
        }
        Ok(())
    }

    /// Passes reports on, except those the link being down keeps back. Reports are ordered by
    /// the time they become visible.
    fn deliver(&mut self, now: Timestamp, reports: Vec<Timed>) -> Vec<Timed> {
        if self.down_until.is_some_and(|back| now >= back) {
            self.down_until = None;
        }
        let kept = match self.down_until {
            None => reports,
            Some(back) => {
                let (kept, lost): (Vec<_>, Vec<_>) = reports.into_iter().partition(|timed| timed.at >= back);
                self.lose(lost);
                kept
            }
        };
        self.in_flight.retain(|timed| timed.at > now);
        self.in_flight
            .extend(kept.iter().filter(|timed| timed.at > now).cloned());
        oldest_first(kept)
    }

    /// The link drops at `now` and returns at `back`: reports handed out earlier that would
    /// become visible in between are lost with it.
    fn drop_in_flight(&mut self, now: Timestamp, back: Timestamp) {
        self.in_flight.retain(|timed| timed.at > now);
        let (gone, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.in_flight)
            .into_iter()
            .partition(|timed| timed.at < back);
        self.in_flight = rest;
        self.lose(gone);
    }

    /// Keeps what the link being down lost, in the order it would have been seen.
    fn lose(&mut self, lost: Vec<Timed>) {
        self.lost.extend(lost);
        self.lost.sort_by_key(|timed| timed.at);
    }

    /// What time alone brings by `now`: arrivals of late commands, then deadlines.
    fn expire(&mut self, now: Timestamp, out: &mut Vec<Timed>) -> Result<(), SimError> {
        // Earliest arrival first; equal times keep the order they were sent in.
        self.late.sort_by_key(|(at, _)| *at);
        let due = self.late.partition_point(|(at, _)| *at <= now);
        let arrived: Vec<_> = self.late.drain(..due).collect();
        for (_, command) in arrived {
            self.receive(now, command, None, out)?;
        }
        for entry in &mut self.orders {
            if matches!(entry.life, Life::Open(_)) && now.unix_millis() >= entry.deadline_ms {
                entry.life = Life::Cancelled;
                out.push(order_report(now, entry.id, OrderEvent::Cancelled));
            }
        }
        Ok(())
    }

    fn place(
        &mut self,
        now: Timestamp,
        place: PlaceOrder,
        quirks: Quirks,
        out: &mut Vec<Timed>,
    ) -> Result<CommandOutcome, SimError> {
        // The instance is one account trading the instruments it was configured with.
        if place.scope != self.config.scope {
            return Ok(refused(RejectCode::NotPermitted));
        }
        let Some(market) = self.config.market(&place.instrument) else {
            return Ok(refused(RejectCode::UnknownInstrument));
        };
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
        if let Err(code) = check_grid(market, limit, place.quantity) {
            return Ok(refused(code));
        }
        out.push(order_report(now, place.client_order_id, OrderEvent::Acknowledged));
        self.orders.push(Entry {
            id: place.client_order_id,
            instrument: place.instrument,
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
            quirks,
        });
        if let Some(entry) = self.orders.last_mut() {
            fill_from_touch(
                &self.config,
                &mut self.executions,
                self.touches.entry(place.instrument).or_default(),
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
        let instrument = entry.instrument;
        let market = self
            .config
            .market(&instrument)
            .ok_or(SimError::UnknownInstrument)?;
        if let Err(code) = check_grid(market, limit, quantity) {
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
                self.touches.entry(instrument).or_default(),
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
fn check_grid(market: &Market, limit: Price, quantity: Quantity) -> Result<(), RejectCode> {
    market.spec.check_order(limit, quantity).map_err(|e| match e {
        InstrumentError::OffTick | InstrumentError::NonPositivePrice => RejectCode::InvalidPrice,
        InstrumentError::OffLot | InstrumentError::BelowMinNotional => RejectCode::InvalidQuantity,
        InstrumentError::Value(_) | InstrumentError::InvalidSpec | InstrumentError::InvalidTickTable => {
            RejectCode::Other
        }
    })
}

fn session_report(at: Timestamp, connected: bool) -> Timed {
    Timed {
        at,
        report: Report::Session { connected },
    }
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
    made: &mut Vec<Execution>,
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
        fill(config, made, entry, now, qty, level.price, out)?;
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
fn bar_budget(market: &Market, bar: &Bar) -> Result<Option<Quantity>, MoneyError> {
    let share = bar
        .volume
        .to_decimal()
        .checked_mul(market.participation)
        .ok_or(MoneyError::Overflow)?;
    let share = round_to_step(share, market.spec.lot(), Rounding::Down)?;
    if share.is_zero() {
        Ok(None)
    } else {
        Quantity::from_decimal(share).map(Some)
    }
}

/// Fills `qty` of the order at `price`, cut into the sizes a script armed, if any.
fn fill(
    config: &Config,
    made: &mut Vec<Execution>,
    entry: &mut Entry,
    now: Timestamp,
    qty: Quantity,
    price: Price,
    out: &mut Vec<Timed>,
) -> Result<(), SimError> {
    let mut remaining = qty;
    while let Some(size) = entry.quirks.split.pop_front() {
        if size >= remaining {
            // The sizes run past this fill: what is left of the front size waits.
            if size > remaining {
                entry.quirks.split.push_front(size.checked_sub(remaining)?);
            }
            break;
        }
        fill_once(config, made, entry, now, size, price, out)?;
        remaining = remaining.checked_sub(size)?;
    }
    fill_once(config, made, entry, now, remaining, price, out)
}

fn fill_once(
    config: &Config,
    made: &mut Vec<Execution>,
    entry: &mut Entry,
    now: Timestamp,
    qty: Quantity,
    price: Price,
    out: &mut Vec<Timed>,
) -> Result<(), SimError> {
    let Life::Open(left) = entry.life else {
        return Ok(());
    };
    let market = config
        .market(&entry.instrument)
        .ok_or(SimError::UnknownInstrument)?;
    entry.life = if qty >= left {
        Life::Filled
    } else {
        Life::Open(left.checked_sub(qty)?)
    };
    let counter = u64::try_from(made.len())
        .ok()
        .and_then(|made| made.checked_add(1))
        .ok_or(SimError::ExecutionCounter)?;
    let execution_id = ExecutionId::new(format!("sim-{counter}"))?;
    let fee = fee_for(config, entry, counter, execution_id, qty, price, now)?;
    let timing = entry
        .quirks
        .fee_lead
        .take()
        .map_or(config.fees.timing, FeeTiming::Before);
    let (fee_at, fill_at) = match timing {
        FeeTiming::WithFill => (now, now),
        FeeTiming::After(delay) => (now.plus(delay), now),
        FeeTiming::Before(lead) => (now, now.plus(lead)),
    };
    let execution = Execution {
        scope: config.scope,
        instrument: entry.instrument,
        client_order_id: entry.id,
        side: entry.side,
        fill: Fill {
            execution_id,
            quantity: qty,
            price,
            executed_at: now,
        },
        currency: market.spec.settlement(),
    };
    made.push(execution.clone());
    // The execution is listed before its fee, so equal times keep that order.
    if let Some((after, conflicting)) = entry.quirks.echo.take() {
        let mut copy = execution.clone();
        if conflicting {
            let lot = Quantity::from_decimal(market.spec.lot())?;
            copy.fill.quantity = qty.checked_add(lot)?;
        }
        out.push(Timed {
            at: fill_at.plus(after),
            report: Report::Execution(copy),
        });
    }
    out.push(Timed {
        at: fill_at,
        report: Report::Execution(execution),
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
    let settlement = config
        .market(&entry.instrument)
        .ok_or(SimError::UnknownInstrument)?
        .spec
        .settlement();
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
        Balance::new(amount, settlement),
        now,
        EvidenceId::new(format!("sim-{counter}"))?,
    )?)
}
