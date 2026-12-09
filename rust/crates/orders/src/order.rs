//! One order's state and the single function that changes it.

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide, RejectCode};
use ids::{InstrumentId, PhaseId};
use money::{Notional, Price, Quantity, Size, notional};

use crate::command::{ModifyOrder, PlaceOrder};
use crate::ledger::{Execution, Scope};

/// The most commands with an unknown outcome one order holds.
pub const MAX_UNRESOLVED: usize = 4;

/// Where an order is in its life. `Cancelled` and `Filled` are not final in the sense that
/// matters: a fill that was already on its way still applies after a cancel (see
/// [`Order::apply`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// A new order held until it is approved ([`Order::awaiting_approval`]). Nothing was sent.
    WaitingForApproval,
    /// Placed, not yet acknowledged.
    PendingNew,
    Working,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
    /// Closed here without ever being sent: the venue cannot know it.
    NeverSent,
}

/// What you decide about an order before the venue has it. It is not an [`OrderEvent`], so
/// nothing a venue reports can claim it:
///
/// ```compile_fail,E0308
/// fn report(order: &mut orders::Order) {
///     order.apply(orders::LocalEvent::NeverSent);
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalEvent {
    /// The waiting order was approved: it is now `PendingNew` and may be sent.
    Approved,
    /// The order is certainly unsent and never will be: approval denied or expired, a waiting
    /// order cancelled, or a placement suppressed before it left. Do not use it when the
    /// placement may have been sent, or for an unsent modify or cancel of a live order, which
    /// leaves the order as it is.
    NeverSent,
}

impl LocalEvent {
    fn name(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::NeverSent => "never_sent",
        }
    }
}

/// One execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub execution_id: ExecutionId,
    pub quantity: Quantity,
    pub price: Price,
    /// When the venue executed it.
    pub executed_at: Timestamp,
}

/// A fact reported about an order, other than a fill. The order it concerns is the one it is
/// applied to. A fill reaches an order only through
/// [`NewExecution::apply`](crate::NewExecution::apply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderEvent {
    Acknowledged,
    Rejected {
        code: RejectCode,
    },
    Cancelled,
    /// The order now has this total quantity and price.
    Modified {
        quantity: Quantity,
        limit_price: Option<Price>,
    },
    /// A modify or cancel was sent and its outcome is unknown (`CommandOutcome::Unknown`).
    CommandUnknown {
        command_id: CommandId,
    },
    /// A modify or cancel was confirmed by the venue. It settles only that command; the
    /// caller correlates it with the `Modified` or `Cancelled` event it came with.
    CommandConfirmed {
        command_id: CommandId,
    },
    /// A modify or cancel was definitively refused; the order is as it was.
    CommandRefused {
        command_id: CommandId,
        code: RejectCode,
    },
}

impl OrderEvent {
    fn name(&self) -> &'static str {
        match self {
            Self::Acknowledged => "acknowledged",
            Self::Rejected { .. } => "rejected",
            Self::Cancelled => "cancelled",
            Self::Modified { .. } => "modified",
            Self::CommandUnknown { .. } => "command_unknown",
            Self::CommandConfirmed { .. } => "command_confirmed",
            Self::CommandRefused { .. } => "command_refused",
        }
    }
}

/// What [`Order::apply`] or [`Order::apply_local`] did with an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// The order changed.
    Changed,
    /// The order changed and now holds more than it was for: `excess` is the surplus. The
    /// fill is recorded in full; nothing is clamped.
    Overfilled { excess: Size },
    /// Already known (the same command again, a repeated acknowledgement or
    /// cancel, an acknowledgement that arrives after the fills). The order did not change.
    Duplicate,
    /// Contradicts the order's state. Only [`Order::contradictions`] changed; record the
    /// event and reconcile.
    Invalid(InvalidReason),
    /// A [`OrderEvent::CommandUnknown`] beyond [`MAX_UNRESOLVED`]. It was not taken and the
    /// order did not change: record it and place a hold on trading.
    HoldRequired,
}

/// Why an event cannot apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidReason {
    #[error("`{event}` cannot apply to an order that is {status:?}")]
    NotAllowedInStatus { status: Status, event: &'static str },
    #[error("the filled totals overflow")]
    Overflow,
    #[error("the execution names another order or side")]
    OtherOrder,
    #[error("the execution is for another venue or account than the order")]
    OtherScope,
    #[error("the execution is for another instrument than the order")]
    OtherInstrument,
}

/// A modify named another phase or session occurrence than the order's. Place a new order once
/// this one is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a modify cannot change the order's execution phase or session occurrence")]
pub struct PhaseChangeUnsupported;

/// Everything an [`Order`] holds, as plain values, for saved state. [`Order::to_record`] gives it
/// and [`Order::from_record`] checks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderRecord {
    pub client_order_id: ClientOrderId,
    pub scope: Scope,
    pub instrument: InstrumentId,
    pub side: OrderSide,
    pub quantity: Quantity,
    pub limit_price: Option<Price>,
    pub phase: PhaseId,
    pub status: Status,
    pub filled: Size,
    pub filled_notional: Notional,
    pub fill_count: u64,
    /// Filled from the front, oldest first.
    pub unresolved: [Option<CommandId>; MAX_UNRESOLVED],
    pub contradictions: u64,
    pub reject_code: Option<RejectCode>,
}

/// A record that no order can be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the record is not a state an order can be in")]
pub struct InvalidRecord;

/// The running totals of an order's fills.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Totals {
    filled: Size,
    notional: Notional,
    fills: u64,
}

/// One order. Built from its place command; changed only by [`Order::apply`],
/// [`Order::apply_local`] and, for fills, [`NewExecution::apply`](crate::NewExecution::apply). It holds totals and
/// fixed-size fields only, so nothing in it grows; the fills and events themselves are for the
/// caller to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    client_order_id: ClientOrderId,
    scope: Scope,
    instrument: InstrumentId,
    side: OrderSide,
    quantity: Quantity,
    limit_price: Option<Price>,
    phase: PhaseId,
    status: Status,
    totals: Totals,
    /// Filled from the front, oldest first.
    unresolved: [Option<CommandId>; MAX_UNRESOLVED],
    contradictions: u64,
    reject_code: Option<RejectCode>,
}

impl Order {
    #[must_use]
    pub fn new(place: &PlaceOrder) -> Self {
        Self {
            client_order_id: place.client_order_id,
            scope: place.scope,
            instrument: place.instrument,
            side: place.side,
            quantity: place.quantity,
            limit_price: place.limit_price,
            phase: place.phase,
            status: Status::PendingNew,
            totals: Totals::default(),
            unresolved: [None; MAX_UNRESOLVED],
            contradictions: 0,
            reject_code: None,
        }
    }

    /// An order that must be approved before it is sent. Settle it with
    /// [`Self::apply_local`]. Only a new order can wait: a modify awaiting approval leaves the
    /// live order's status as it is, so keep that wait with the command.
    #[must_use]
    pub fn awaiting_approval(place: &PlaceOrder) -> Self {
        Self {
            status: Status::WaitingForApproval,
            ..Self::new(place)
        }
    }

    /// The order as plain values.
    #[must_use]
    pub fn to_record(&self) -> OrderRecord {
        OrderRecord {
            client_order_id: self.client_order_id,
            scope: self.scope,
            instrument: self.instrument,
            side: self.side,
            quantity: self.quantity,
            limit_price: self.limit_price,
            phase: self.phase,
            status: self.status,
            filled: self.totals.filled,
            filled_notional: self.totals.notional,
            fill_count: self.totals.fills,
            unresolved: self.unresolved,
            contradictions: self.contradictions,
            reject_code: self.reject_code,
        }
    }

    /// The order a saved record describes. Takes the record at its word about what happened,
    /// but refuses one whose status, totals, reject code and unresolved commands do not agree.
    ///
    /// # Errors
    /// [`InvalidRecord`].
    pub fn from_record(record: OrderRecord) -> Result<Self, InvalidRecord> {
        let OrderRecord {
            status,
            filled,
            quantity,
            unresolved,
            ..
        } = record;
        let unfilled = filled == Size::ZERO;
        let amounts = match status {
            Status::WaitingForApproval
            | Status::NeverSent
            | Status::Rejected
            | Status::PendingNew
            | Status::Working => unfilled,
            Status::PartiallyFilled => !unfilled && filled < Size::from(quantity),
            Status::Filled => filled >= Size::from(quantity),
            Status::Cancelled => true,
        };
        let held = unresolved.iter().take_while(|slot| slot.is_some()).count();
        let packed = unresolved.iter().skip(held).all(Option::is_none);
        let distinct = unresolved.iter().enumerate().all(|(at, slot)| {
            slot.is_none() || !unresolved.iter().skip(at.saturating_add(1)).any(|s| s == slot)
        });
        let unsent = matches!(status, Status::WaitingForApproval | Status::NeverSent);
        if !amounts
            || !packed
            || !distinct
            || (unsent && held != 0)
            || unfilled != (record.fill_count == 0)
            || (unfilled && record.filled_notional != Notional::default())
            || record.reject_code.is_some() != (status == Status::Rejected)
        {
            return Err(InvalidRecord);
        }
        Ok(Self {
            client_order_id: record.client_order_id,
            scope: record.scope,
            instrument: record.instrument,
            side: record.side,
            quantity,
            limit_price: record.limit_price,
            phase: record.phase,
            status,
            totals: Totals {
                filled,
                notional: record.filled_notional,
                fills: record.fill_count,
            },
            unresolved,
            contradictions: record.contradictions,
            reject_code: record.reject_code,
        })
    }

    #[must_use]
    pub fn client_order_id(&self) -> &ClientOrderId {
        &self.client_order_id
    }
    /// The venue and account the order was placed for. No event changes it.
    #[must_use]
    pub fn scope(&self) -> Scope {
        self.scope
    }
    /// The instrument the order was placed for. No event changes it.
    #[must_use]
    pub fn instrument(&self) -> InstrumentId {
        self.instrument
    }
    #[must_use]
    pub fn side(&self) -> OrderSide {
        self.side
    }
    /// The quantity the order is for now (after any modify).
    #[must_use]
    pub fn quantity(&self) -> Quantity {
        self.quantity
    }
    #[must_use]
    pub fn limit_price(&self) -> Option<Price> {
        self.limit_price
    }
    /// The phase and session occurrence the order was placed for. No event changes it.
    #[must_use]
    pub fn phase(&self) -> PhaseId {
        self.phase
    }
    /// Refuses a modify that would move the order to another phase or session occurrence. Check
    /// it before sending the command.
    pub fn check_modify_phase(&self, modify: &ModifyOrder) -> Result<(), PhaseChangeUnsupported> {
        if modify.phase == self.phase {
            Ok(())
        } else {
            Err(PhaseChangeUnsupported)
        }
    }
    #[must_use]
    pub fn status(&self) -> Status {
        self.status
    }
    /// The sum of every applied fill, whatever the status and even above the quantity.
    #[must_use]
    pub fn filled(&self) -> Size {
        self.totals.filled
    }
    /// The sum of price times quantity over every applied fill. Divided by [`Self::filled`] it
    /// is the average price.
    #[must_use]
    pub fn filled_notional(&self) -> Notional {
        self.totals.notional
    }
    /// How many fills were applied.
    #[must_use]
    pub fn fill_count(&self) -> u64 {
        self.totals.fills
    }
    /// The surplus when more has filled than the order was for.
    #[must_use]
    pub fn overfill(&self) -> Option<Size> {
        self.filled()
            .checked_sub(Size::from(self.quantity))
            .ok()
            .filter(|excess| *excess > Size::ZERO)
    }
    /// Modify and cancel commands whose outcome is unknown and not yet resolved by a
    /// `CommandConfirmed` or `CommandRefused` event for that command, oldest first. At most
    /// [`MAX_UNRESOLVED`].
    pub fn unresolved(&self) -> impl Iterator<Item = CommandId> + '_ {
        self.unresolved.iter().copied().flatten()
    }
    /// How many events contradicted the state.
    #[must_use]
    pub fn contradictions(&self) -> u64 {
        self.contradictions
    }
    /// Why the venue rejected the order, once it is `Rejected`.
    #[must_use]
    pub fn reject_code(&self) -> Option<RejectCode> {
        self.reject_code
    }

    /// Applies an event. Fills come through
    /// [`NewExecution::apply`](crate::NewExecution::apply). Deterministic: the result depends
    /// on the order and the update.
    ///
    /// | update \\ status     | PendingNew | Working | PartiallyFilled | Filled   | Cancelled | Rejected |
    /// |---------------------|------------|---------|-----------------|----------|-----------|----------|
    /// | `Acknowledged`      | Working    | dup     | dup             | dup      | dup       | invalid  |
    /// | `Rejected`          | Rejected   | invalid | invalid         | invalid  | invalid   | dup      |
    /// | a fill              | by amount  | by amount | by amount     | overfill | stays     | refused  |
    /// | `Cancelled`         | Cancelled  | Cancelled | Cancelled     | invalid  | dup       | invalid  |
    /// | `Modified`          | invalid    | by amount | by amount     | invalid  | invalid   | invalid  |
    ///
    /// "by amount" is `PartiallyFilled` while `filled < quantity`, else `Filled`. A fill after
    /// a cancel applies (the order stays `Cancelled`). A `WaitingForApproval` or `NeverSent`
    /// order was not sent, so every event above is invalid for it, as is `CommandUnknown`, and
    /// a fill is refused. `CommandUnknown`, `CommandConfirmed`
    /// and `CommandRefused` keep the unresolved commands and never change the status;
    /// `Modified` and `Cancelled` do not settle any command, since they name none. An unknown
    /// command beyond [`MAX_UNRESOLVED`] gives [`Applied::HoldRequired`].
    pub fn apply(&mut self, event: OrderEvent) -> Applied {
        let result = self.step(&event);
        self.record(result)
    }

    /// Applies a decision taken before the venue has the order. Deterministic, like
    /// [`Self::apply`].
    ///
    /// | decision \\ status | WaitingForApproval | PendingNew | NeverSent | sent and answered |
    /// |-------------------|--------------------|------------|-----------|-------------------|
    /// | `Approved`        | PendingNew         | dup        | invalid   | dup               |
    /// | `NeverSent`       | NeverSent          | NeverSent  | dup       | invalid           |
    ///
    /// "sent and answered" is `Working`, `PartiallyFilled`, `Filled`, `Cancelled` or
    /// `Rejected`. `NeverSent` is also invalid for a `PendingNew` order that holds a command
    /// with an unknown outcome: something may have reached the venue.
    pub fn apply_local(&mut self, event: LocalEvent) -> Applied {
        let result = self.local_step(event);
        self.record(result)
    }

    fn record(&mut self, result: Result<Applied, InvalidReason>) -> Applied {
        match result {
            Ok(applied) => applied,
            Err(reason) => {
                self.contradictions = self.contradictions.saturating_add(1);
                Applied::Invalid(reason)
            }
        }
    }

    /// The totals with this execution, or why the order cannot take it. Changes nothing.
    pub(crate) fn totals_after(&self, execution: &Execution) -> Result<Totals, InvalidReason> {
        if execution.client_order_id != self.client_order_id || execution.side != self.side {
            return Err(InvalidReason::OtherOrder);
        }
        if execution.scope != self.scope {
            return Err(InvalidReason::OtherScope);
        }
        if execution.instrument != self.instrument {
            return Err(InvalidReason::OtherInstrument);
        }
        if matches!(
            self.status,
            Status::WaitingForApproval | Status::Rejected | Status::NeverSent
        ) {
            return Err(InvalidReason::NotAllowedInStatus {
                status: self.status,
                event: "filled",
            });
        }
        let Fill { price, quantity, .. } = execution.fill;
        Ok(Totals {
            filled: self
                .totals
                .filled
                .checked_add(Size::from(quantity))
                .map_err(|_| InvalidReason::Overflow)?,
            notional: self
                .totals
                .notional
                .checked_add(notional(price, quantity))
                .map_err(|_| InvalidReason::Overflow)?,
            fills: self.totals.fills.checked_add(1).ok_or(InvalidReason::Overflow)?,
        })
    }

    /// `totals` is what [`Self::totals_after`] gave for this fill.
    pub(crate) fn fill(&mut self, totals: Totals) -> Applied {
        self.totals = totals;
        if self.status != Status::Cancelled {
            self.status = self.status_by_amount();
        }
        match self.overfill() {
            Some(excess) => Applied::Overfilled { excess },
            None => Applied::Changed,
        }
    }

    fn local_step(&mut self, event: LocalEvent) -> Result<Applied, InvalidReason> {
        let status = self.status;
        let bad = || InvalidReason::NotAllowedInStatus {
            status,
            event: event.name(),
        };
        match event {
            LocalEvent::Approved => match status {
                Status::WaitingForApproval => Ok(self.move_to(Status::PendingNew)),
                Status::PendingNew
                | Status::Working
                | Status::PartiallyFilled
                | Status::Filled
                | Status::Cancelled
                | Status::Rejected => Ok(Applied::Duplicate),
                Status::NeverSent => Err(bad()),
            },
            LocalEvent::NeverSent => match status {
                Status::WaitingForApproval => Ok(self.move_to(Status::NeverSent)),
                Status::PendingNew if self.unresolved().next().is_none() => {
                    Ok(self.move_to(Status::NeverSent))
                }
                Status::NeverSent => Ok(Applied::Duplicate),
                Status::PendingNew
                | Status::Working
                | Status::PartiallyFilled
                | Status::Filled
                | Status::Cancelled
                | Status::Rejected => Err(bad()),
            },
        }
    }

    fn step(&mut self, event: &OrderEvent) -> Result<Applied, InvalidReason> {
        let status = self.status;
        let bad = || InvalidReason::NotAllowedInStatus {
            status,
            event: event.name(),
        };
        match event {
            OrderEvent::Acknowledged => match status {
                Status::PendingNew => Ok(self.move_to(Status::Working)),
                Status::Working | Status::PartiallyFilled | Status::Filled | Status::Cancelled => {
                    Ok(Applied::Duplicate)
                }
                Status::WaitingForApproval | Status::Rejected | Status::NeverSent => Err(bad()),
            },
            OrderEvent::Rejected { code } => match status {
                Status::PendingNew => {
                    self.reject_code = Some(*code);
                    Ok(self.move_to(Status::Rejected))
                }
                Status::Rejected => Ok(Applied::Duplicate),
                Status::WaitingForApproval
                | Status::Working
                | Status::PartiallyFilled
                | Status::Filled
                | Status::Cancelled
                | Status::NeverSent => Err(bad()),
            },
            OrderEvent::Cancelled => match status {
                Status::PendingNew | Status::Working | Status::PartiallyFilled => {
                    Ok(self.move_to(Status::Cancelled))
                }
                Status::Cancelled => Ok(Applied::Duplicate),
                Status::WaitingForApproval | Status::Filled | Status::Rejected | Status::NeverSent => {
                    Err(bad())
                }
            },
            OrderEvent::Modified {
                quantity,
                limit_price,
            } => match status {
                Status::Working | Status::PartiallyFilled => {
                    if (*quantity, *limit_price) == (self.quantity, self.limit_price) {
                        return Ok(Applied::Duplicate);
                    }
                    self.quantity = *quantity;
                    self.limit_price = *limit_price;
                    self.status = self.status_by_amount();
                    Ok(Applied::Changed)
                }
                Status::WaitingForApproval
                | Status::PendingNew
                | Status::Filled
                | Status::Cancelled
                | Status::Rejected
                | Status::NeverSent => Err(bad()),
            },
            OrderEvent::CommandUnknown { command_id } => {
                if matches!(status, Status::WaitingForApproval | Status::NeverSent) {
                    return Err(bad());
                }
                if self.unresolved().any(|held| held == *command_id) {
                    return Ok(Applied::Duplicate);
                }
                match self.unresolved.iter_mut().find(|slot| slot.is_none()) {
                    Some(slot) => {
                        *slot = Some(*command_id);
                        Ok(Applied::Changed)
                    }
                    None => Ok(Applied::HoldRequired),
                }
            }
            OrderEvent::CommandConfirmed { command_id } | OrderEvent::CommandRefused { command_id, .. } => {
                let mut kept = [None; MAX_UNRESOLVED];
                for (slot, held) in kept
                    .iter_mut()
                    .zip(self.unresolved().filter(|held| held != command_id))
                {
                    *slot = Some(held);
                }
                if kept == self.unresolved {
                    return Ok(Applied::Duplicate);
                }
                self.unresolved = kept;
                Ok(Applied::Changed)
            }
        }
    }

    fn move_to(&mut self, status: Status) -> Applied {
        self.status = status;
        Applied::Changed
    }

    fn status_by_amount(&self) -> Status {
        if self.filled() >= Size::from(self.quantity) {
            Status::Filled
        } else if self.filled() == Size::ZERO {
            Status::Working
        } else {
            Status::PartiallyFilled
        }
    }
}
