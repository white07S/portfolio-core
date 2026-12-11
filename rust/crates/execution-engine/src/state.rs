//! The partition: the orders, the execution ledger and the command counter, and every change to
//! them.

use std::io::Write as _;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use controls_engine::{AwaitingOrder, ClearedOrder};
use ids::{ClientOrderId, CommandId, StrategyTag, VenueId};
use orders::{
    Admission, Applied, CancelOrder, Execution, ExecutionLedger, FillRefused, LedgerError, LocalEvent, Order,
    OrderEvent, OrderRecord, Scope, Status,
};

use crate::command::{Command, Kind, place, place_of};
use crate::output::{Book, Error, FillError, Output, Reason, Refusal};
use crate::recovery::{PendingReport, ReportAgreement, ReportOrder, SendState, VenueGuarantees};
use crate::settings::{NAMESPACE_BYTES, Settings, SettingsError};
use crate::sweep::KillMark;

mod reclaim;
mod recovery;
mod report;
mod sweep;

const NANOS_PER_MILLI: i64 = 1_000_000;

/// The most accounts whose report agreement [`ExecutionState`] remembers at once.
pub const MAX_REPORT_AGREEMENTS: usize = 16;

/// The proofs an order was placed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clearance {
    /// The strategy that owns the order.
    pub strategy: StrategyTag,
    /// The generation of risk's reservation.
    pub generation: u64,
    pub rule_version: u32,
    pub reference_revision: u32,
    /// Controls' permission epoch at clearance.
    pub epoch: u64,
    /// The revision of the account's book at clearance, as
    /// [`ExecutionState::record_book_revision`] was told; zero until then.
    pub book_revision: u64,
}

/// A command that was staged for an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Issued {
    pub command_id: CommandId,
    /// Unix epoch milliseconds after which it must not be sent.
    pub deadline_ms: i64,
    /// What is known of its delivery.
    pub send: SendState,
}

/// One order of the partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tracked {
    order: Order,
    clearance: Clearance,
    place: Option<Issued>,
    cancel: Option<Issued>,
    former_cancel: Option<Issued>,
    kill: KillMark,
    /// The latest time at which the partition took a venue report, a command's result or a fill
    /// of the order, or the fill's execution time if later.
    touched_at: Timestamp,
}

impl Tracked {
    #[must_use]
    pub fn order(&self) -> &Order {
        &self.order
    }
    #[must_use]
    pub fn clearance(&self) -> Clearance {
        self.clearance
    }
    /// The place command; none was made for an order that waits for approval or closed while
    /// it did.
    #[must_use]
    pub fn place(&self) -> Option<Issued> {
        self.place
    }
    /// The one cancel not yet refused.
    #[must_use]
    pub fn cancel(&self) -> Option<Issued> {
        self.cancel
    }
    /// The last cancel that the venue refused or a later one replaced. Its results still
    /// correlate with the order.
    #[must_use]
    pub fn former_cancel(&self) -> Option<Issued> {
        self.former_cancel
    }
    #[must_use]
    pub fn kill_mark(&self) -> KillMark {
        self.kill
    }
    /// Whether the order is closed at the venue, or was never sent, with no command of unknown
    /// outcome.
    #[must_use]
    pub fn is_resolved(&self) -> bool {
        let closed = matches!(
            self.order.status(),
            Status::Filled | Status::Cancelled | Status::Rejected | Status::NeverSent
        );
        closed && self.order.unresolved().next().is_none()
    }
    fn id(&self) -> &ClientOrderId {
        self.order.client_order_id()
    }

    /// The venue answered for the order, so its place arrived.
    fn place_arrived(&mut self) {
        if let Some(place) = self.place.as_mut() {
            place.send = SendState::Delivered;
        }
    }

    /// The place or cancel that `command_id` names.
    fn issued(&self, command_id: CommandId) -> Option<Issued> {
        [self.place, self.cancel, self.former_cancel]
            .into_iter()
            .flatten()
            .find(|issued| issued.command_id == command_id)
    }

    fn is_unresolved(&self, command_id: CommandId) -> bool {
        self.order.unresolved().any(|held| held == command_id)
    }

    /// Records `send` for the cancel `command_id`.
    fn settle_cancel(&mut self, command_id: CommandId, send: SendState) {
        if let Some(cancel) = [&mut self.cancel, &mut self.former_cancel]
            .into_iter()
            .flatten()
            .find(|cancel| cancel.command_id == command_id)
        {
            cancel.send = send;
        }
    }

    /// The current cancel makes way for a later one. A former one of unknown outcome is kept
    /// in its place.
    fn retire_cancel(&mut self) {
        let retired = self.cancel.take();
        if !self
            .former_cancel
            .is_some_and(|former| self.is_unresolved(former.command_id))
        {
            self.former_cancel = retired.or(self.former_cancel);
        }
    }
}

/// One order as saved state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedOrder {
    pub order: OrderRecord,
    pub clearance: Clearance,
    pub place: Option<Issued>,
    pub cancel: Option<Issued>,
    pub former_cancel: Option<Issued>,
    pub kill: KillMark,
    /// The latest time at which the partition took a venue report, a command's result or a fill
    /// of the order, or that fill's execution time if later. A closed order's retention counts
    /// from it. The latest representable time, for a form saved without it, keeps the order for
    /// good.
    pub touched_at: Timestamp,
}

impl From<&Tracked> for SavedOrder {
    fn from(tracked: &Tracked) -> Self {
        Self {
            order: tracked.order.to_record(),
            clearance: tracked.clearance,
            place: tracked.place,
            cancel: tracked.cancel,
            former_cancel: tracked.former_cancel,
            kill: tracked.kill,
            touched_at: tracked.touched_at,
        }
    }
}

/// Saved data that breaks a rule or capacity of the partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the saved data breaks a rule or capacity of the execution partition")]
pub struct InvalidSaved;

/// The execution engine's partition: the one owner of each order's life.
///
/// Orders are changed only here: by a cleared order, a cancel, a venue's order fact, the refusal
/// of a staged command and, for fills, through the [`ExecutionLedger`]. All storage is reserved
/// by [`State::try_new`], so none of these and [`State::copy_from`] allocate.
///
/// ```compile_fail,E0616
/// fn reach(state: &mut execution_engine::ExecutionState) {
///     state.orders.clear();
/// }
/// ```
///
/// A sweep's mark is set only through [`Self::kill`] and [`Self::sweep`]:
///
/// ```compile_fail,E0616
/// fn unmark(order: &mut execution_engine::Tracked) {
///     order.kill = execution_engine::KillMark::None;
/// }
/// ```
///
/// A report's rows are staged only through [`Self::report_row`]:
///
/// ```compile_fail,E0616
/// fn reach(state: &mut execution_engine::ExecutionState) {
///     state.report_orders.clear();
/// }
/// ```
///
/// Only a cleared order places: risk's proof is not enough.
///
/// ```compile_fail,E0308
/// fn skip<O: execution_engine::Output>(
///     state: &mut execution_engine::ExecutionState,
///     passed: risk_engine::PassedOrder,
///     now: clock::Timestamp,
///     out: &mut O,
/// ) {
///     let _ = state.place(passed, now, out);
/// }
/// ```
///
/// Nor is an order that waits for approval:
///
/// ```compile_fail,E0308
/// fn skip<O: execution_engine::Output>(
///     state: &mut execution_engine::ExecutionState,
///     waiting: controls_engine::AwaitingOrder,
///     now: clock::Timestamp,
///     out: &mut O,
/// ) {
///     let _ = state.place(waiting, now, out);
/// }
/// ```
#[derive(Debug)]
pub struct ExecutionState {
    namespace: [u8; NAMESPACE_BYTES],
    namespace_len: usize,
    command_ttl: Duration,
    capacity: usize,
    /// In client order id order.
    orders: Vec<Tracked>,
    ledger: ExecutionLedger,
    /// How many command ids have been made.
    issued: u64,
    /// How long the ledger remembers an execution.
    retention: Duration,
    /// How long a closed order is kept, at least `retention`.
    order_retention: Duration,
    report_rows: usize,
    report_step: usize,
    sweep_step: usize,
    /// What each listed venue guarantees, from the settings alone.
    venues: Vec<(VenueId, VenueGuarantees)>,
    /// The orders marked [`KillMark::Due`], so that no turn counts them.
    due: u32,
    /// The last order the sweep looked at, while marked ones are still due after it.
    sweep_after: Option<ClientOrderId>,
    report: Option<PendingReport>,
    report_orders: Vec<ReportOrder>,
    report_executions: Vec<Execution>,
    /// At most [`MAX_REPORT_AGREEMENTS`], one per account.
    agreements: Vec<ReportAgreement>,
}

impl State for ExecutionState {
    type Config = Settings;
    type Error = SettingsError;

    fn try_new(settings: &Settings) -> Result<Self, SettingsError> {
        let text = settings.id_namespace.as_bytes();
        if text.is_empty() || !text.iter().all(u8::is_ascii_graphic) {
            return Err(SettingsError::Namespace);
        }
        let mut namespace = [0; NAMESPACE_BYTES];
        namespace
            .get_mut(..text.len())
            .ok_or(SettingsError::Namespace)?
            .copy_from_slice(text);
        if settings.command_ttl() < Duration::from_millis(1) {
            return Err(SettingsError::CommandTtl);
        }
        let capacity = settings.capacity.orders;
        if capacity == 0 {
            return Err(SettingsError::NoOrders);
        }
        let report_rows = settings.capacity.report_rows;
        if report_rows == 0 {
            return Err(SettingsError::NoReportRows);
        }
        let report_step = settings.capacity.report_step;
        if report_step == 0 {
            return Err(SettingsError::NoReportStep);
        }
        let sweep_step = settings.capacity.sweep_step;
        if sweep_step == 0 {
            return Err(SettingsError::NoSweepStep);
        }
        let mut venues: Vec<(VenueId, VenueGuarantees)> = Vec::new();
        venues
            .try_reserve_exact(settings.venues.len())
            .map_err(|_| SettingsError::Memory)?;
        for entry in &settings.venues {
            let venue = VenueId::new(&entry.venue).map_err(|_| SettingsError::Venue)?;
            if venues.iter().any(|(listed, _)| *listed == venue) {
                return Err(SettingsError::DuplicateVenue);
            }
            venues.push((venue, entry.behaviour.into()));
        }
        let mut orders = Vec::new();
        let mut report_orders = Vec::new();
        let mut report_executions = Vec::new();
        orders
            .try_reserve_exact(capacity)
            .and_then(|()| report_orders.try_reserve_exact(report_rows))
            .and_then(|()| report_executions.try_reserve_exact(report_rows))
            .map_err(|_| SettingsError::Memory)?;
        let mut agreements = Vec::new();
        agreements
            .try_reserve_exact(MAX_REPORT_AGREEMENTS)
            .map_err(|_| SettingsError::Memory)?;
        let retention = Duration::from_nanos(settings.ledger.retention);
        let ledger = ExecutionLedger::new(settings.ledger.capacity, retention)?;
        let order_retention = settings
            .closed_order_retention
            .map_or(retention, Duration::from_nanos);
        if order_retention < retention {
            return Err(SettingsError::ClosedOrderRetention);
        }
        Ok(Self {
            namespace,
            namespace_len: text.len(),
            command_ttl: settings.command_ttl(),
            capacity,
            orders,
            ledger,
            issued: 0,
            retention,
            order_retention,
            report_rows,
            report_step,
            sweep_step,
            venues,
            due: 0,
            sweep_after: None,
            report: None,
            report_orders,
            report_executions,
            agreements,
        })
    }

    /// `source` must have been built from the same settings.
    fn copy_from(&mut self, source: &Self) {
        debug_assert_eq!(self.capacity, source.capacity);
        self.orders.clone_from(&source.orders);
        self.ledger.copy_from(&source.ledger);
        self.issued = source.issued;
        self.due = source.due;
        self.sweep_after = source.sweep_after;
        self.report = source.report;
        self.report_orders.clone_from(&source.report_orders);
        self.report_executions.clone_from(&source.report_executions);
        self.agreements.clone_from(&source.agreements);
    }
}

impl ExecutionState {
    /// The longest a command may live. Give it to controls' clearing of an order, which bounds
    /// a place command's deadline with it.
    #[must_use]
    pub fn command_ttl(&self) -> Duration {
        self.command_ttl
    }

    /// What the settings declare for `venue`; nothing if it is not listed.
    #[must_use]
    pub fn guarantees(&self, venue: VenueId) -> VenueGuarantees {
        self.venues
            .iter()
            .find(|(listed, _)| *listed == venue)
            .map(|(_, guarantees)| *guarantees)
            .unwrap_or_default()
    }

    /// The order with this id.
    #[must_use]
    pub fn order(&self, client_order_id: &ClientOrderId) -> Option<&Tracked> {
        self.orders.get(self.find(client_order_id).ok()?)
    }

    /// Every order, in client order id order.
    pub fn orders(&self) -> impl ExactSizeIterator<Item = &Tracked> {
        self.orders.iter()
    }

    /// The most orders it holds.
    #[must_use]
    pub fn order_capacity(&self) -> usize {
        self.capacity
    }

    /// The executions already applied.
    #[must_use]
    pub fn ledger(&self) -> &ExecutionLedger {
        &self.ledger
    }

    /// How many command ids have been made. An id is never made twice.
    #[must_use]
    pub fn issued(&self) -> u64 {
        self.issued
    }

    /// Takes a cleared order: records it as `PendingNew` and stages its place command, whose
    /// deadline is the clearance's, rounded down to the millisecond.
    ///
    /// The cleared order of one that is waiting for approval, with the same terms, approves that
    /// order and stages its place. Any other client order id the partition holds is refused and
    /// changes nothing. A deadline that has passed records the order as `NeverSent`, so that its
    /// reservation can be released, and stages nothing.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn place<O: Output>(
        &mut self,
        cleared: ClearedOrder,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let proposal = cleared.proposal();
        let (id, scope) = (proposal.client_order_id, proposal.account);
        let refusal = |reason, command_id| Refusal {
            reason,
            scope: Some(scope),
            command_id,
            client_order_id: Some(id),
            execution_id: None,
        };
        let found = self.find(&id);
        if let Ok(at) = found {
            // Never kept: it only gives the terms an order records.
            let terms = place(self.command_id_after(self.issued)?, 0, &cleared);
            let waits = self.orders.get(at).is_some_and(|tracked| {
                let order = &tracked.order;
                order.status() == Status::WaitingForApproval
                    && order.to_record() == Order::awaiting_approval(&terms).to_record()
                    && tracked.clearance.generation == cleared.generation()
            });
            if !waits {
                return out
                    .refused(refusal(Reason::DuplicateConflict, None))
                    .map_err(Error::Output);
            }
        }
        let found = match found {
            Err(_) => Err(self.room_for(&id, now)?),
            held => held,
        };
        let clearance = Clearance {
            strategy: cleared.strategy(),
            generation: cleared.generation(),
            rule_version: cleared.rule_version(),
            reference_revision: cleared.reference_revision(),
            epoch: cleared.epoch(),
            book_revision: 0,
        };
        let deadline_ms = millis(cleared.command_deadline());
        let command_id = self.next_command_id()?;
        let expired = millis(now) >= deadline_ms;
        let mut order = match found {
            Ok(at) => match self.orders.get(at) {
                Some(tracked) => tracked.order.clone(),
                None => return Ok(()),
            },
            Err(_) => Order::new(&place(command_id, deadline_ms, &cleared)),
        };
        // A new or waiting order always takes these.
        if expired {
            order.apply_local(LocalEvent::NeverSent);
        } else if found.is_ok() {
            order.apply_local(LocalEvent::Approved);
        }
        let status = order.status();
        let filled = order.filled();
        let tracked = Tracked {
            order,
            clearance,
            place: Some(Issued {
                command_id,
                deadline_ms,
                send: SendState::Staged,
            }),
            cancel: None,
            former_cancel: None,
            // A waiting order that a kill covered keeps its mark.
            kill: found
                .ok()
                .and_then(|at| self.orders.get(at))
                .map_or(KillMark::None, |held| held.kill),
            touched_at: now,
        };
        match found {
            Ok(at) => {
                if let Some(slot) = self.orders.get_mut(at) {
                    *slot = tracked;
                }
            }
            Err(at) => self.orders.insert(at, tracked),
        }
        if expired {
            out.refused(refusal(Reason::CommandExpired, Some(command_id)))
                .map_err(Error::Output)?;
        } else {
            out.command(Command(Kind::Place {
                command_id,
                deadline_ms,
                clearance: cleared,
            }))
            .map_err(Error::Output)?;
        }
        out.order_changed(id, status, filled).map_err(Error::Output)
    }

    /// Records the revision of the book that the order `client_order_id` was just placed
    /// against, for a later check that the book has not changed since. An id the partition
    /// does not hold changes nothing.
    pub fn record_book_revision(&mut self, client_order_id: ClientOrderId, revision: u64) {
        if let Some(tracked) = self
            .find(&client_order_id)
            .ok()
            .and_then(|at| self.orders.get_mut(at))
        {
            tracked.clearance.book_revision = revision;
        }
    }

    /// Records an order that waits for approval: `WaitingForApproval`, with no command. Its
    /// [`Self::place`] approves it and [`Self::approval_ended`] closes it. A client order id the
    /// partition holds is refused and changes nothing.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn await_approval<O: Output>(
        &mut self,
        awaiting: AwaitingOrder,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let proposal = awaiting.proposal();
        let (id, scope) = (proposal.client_order_id, proposal.account);
        if self.find(&id).is_ok() {
            return out
                .refused(Refusal {
                    reason: Reason::DuplicateConflict,
                    scope: Some(scope),
                    command_id: None,
                    client_order_id: Some(id),
                    execution_id: None,
                })
                .map_err(Error::Output);
        }
        let at = self.room_for(&id, now)?;
        // Never kept: an order records no command id.
        let terms = place_of(self.command_id_after(self.issued)?, 0, proposal);
        let order = Order::awaiting_approval(&terms);
        let (status, filled) = (order.status(), order.filled());
        let clearance = Clearance {
            strategy: awaiting.strategy(),
            generation: awaiting.generation(),
            rule_version: awaiting.rule_version(),
            reference_revision: awaiting.reference_revision(),
            epoch: awaiting.epoch(),
            book_revision: 0,
        };
        self.orders.insert(
            at,
            Tracked {
                order,
                clearance,
                place: None,
                cancel: None,
                former_cancel: None,
                kill: KillMark::None,
                touched_at: now,
            },
        );
        out.order_changed(id, status, filled).map_err(Error::Output)
    }

    /// The approval of a waiting order ended without one: denied, expired, withdrawn or its
    /// recheck failed. The order closes as `NeverSent`, so that its reservation can be released.
    /// An order that is not waiting is left as it is.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn approval_ended<O: Output>(
        &mut self,
        client_order_id: ClientOrderId,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let Some(tracked) = self
            .find(&client_order_id)
            .ok()
            .and_then(|at| self.orders.get_mut(at))
            .filter(|tracked| tracked.order.status() == Status::WaitingForApproval)
        else {
            return Ok(());
        };
        tracked.order.apply_local(LocalEvent::NeverSent);
        tracked.touch(now);
        let (status, filled) = (tracked.order.status(), tracked.order.filled());
        out.order_changed(client_order_id, status, filled)
            .map_err(Error::Output)
    }

    /// Stages a cancel of an order that may be at the venue. `requester` is the strategy
    /// asking, which may cancel only its own orders; `None` is an authorised operator or the
    /// node, which the composition checks first.
    ///
    /// The order stays as it is until the venue confirms. A repeated request while a cancel is
    /// outstanding stages nothing. A cancel past its deadline with no unknown outcome is
    /// replaced by a new one. An order still waiting for approval closes at once as
    /// `NeverSent`.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn cancel<O: Output>(
        &mut self,
        client_order_id: ClientOrderId,
        requester: Option<StrategyTag>,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let held = self.find(&client_order_id).ok().filter(|&at| {
            self.orders.get(at).is_some_and(|tracked| {
                requester.is_none_or(|strategy| strategy == tracked.clearance.strategy)
            })
        });
        let Some(at) = held else {
            return out
                .refused(Refusal {
                    reason: Reason::UnknownOrder,
                    scope: None,
                    command_id: None,
                    client_order_id: Some(client_order_id),
                    execution_id: None,
                })
                .map_err(Error::Output);
        };
        let deadline = i64::try_from(self.command_ttl.as_nanos())
            .map_or(i64::MAX, |ttl| now.unix_nanos().saturating_add(ttl));
        let deadline_ms = millis(Timestamp::from_unix_nanos(deadline));
        // Made before the order is borrowed, and counted only if used.
        let command_id = self.command_id_after(self.issued)?;
        let Some(tracked) = self.orders.get_mut(at) else {
            return Ok(());
        };
        match tracked.order.status() {
            Status::WaitingForApproval => {
                tracked.order.apply_local(LocalEvent::NeverSent);
                tracked.touch(now);
                let (status, filled) = (tracked.order.status(), tracked.order.filled());
                out.order_changed(client_order_id, status, filled)
                    .map_err(Error::Output)
            }
            Status::PendingNew | Status::Working | Status::PartiallyFilled => {
                let outstanding = tracked.cancel.is_some_and(|cancel| {
                    millis(now) < cancel.deadline_ms
                        || matches!(cancel.send, SendState::Unknown { .. })
                        || tracked.is_unresolved(cancel.command_id)
                }) || tracked
                    .former_cancel
                    .is_some_and(|former| tracked.is_unresolved(former.command_id));
                if outstanding {
                    return Ok(());
                }
                tracked.retire_cancel();
                tracked.cancel = Some(Issued {
                    command_id,
                    deadline_ms,
                    send: SendState::Staged,
                });
                self.issued = self.issued.saturating_add(1);
                out.command(Command(Kind::Cancel(CancelOrder::new(
                    command_id,
                    client_order_id,
                    deadline_ms,
                ))))
                .map_err(Error::Output)
            }
            Status::Filled | Status::Cancelled | Status::Rejected | Status::NeverSent => out
                .refused(Refusal {
                    reason: Reason::OrderContradiction,
                    scope: Some(tracked.order.scope()),
                    command_id: None,
                    client_order_id: Some(client_order_id),
                    execution_id: None,
                })
                .map_err(Error::Output),
        }
    }

    /// Applies what the venue reports about an order, other than a fill. A report that names an
    /// unknown order or another venue account, contradicts the order's state, or gives an unknown
    /// outcome for a command id of this partition that was never made, is refused and asks for a
    /// halt of its account.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn venue_event<O: Output>(
        &mut self,
        scope: Scope,
        client_order_id: ClientOrderId,
        event: &OrderEvent,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let command_id = match event {
            OrderEvent::CommandUnknown { command_id }
            | OrderEvent::CommandConfirmed { command_id }
            | OrderEvent::CommandRefused { command_id, .. } => Some(*command_id),
            OrderEvent::Acknowledged
            | OrderEvent::Rejected { .. }
            | OrderEvent::Cancelled
            | OrderEvent::Modified { .. } => None,
        };
        let refusal = |reason| Refusal {
            reason,
            scope: Some(scope),
            command_id,
            client_order_id: Some(client_order_id),
            execution_id: None,
        };
        // Held as unresolved, an id not yet made would later be made a second time.
        let unmade = matches!(event, OrderEvent::CommandUnknown { command_id }
            if self.not_yet_made(*command_id, self.issued));
        let held = self
            .find(&client_order_id)
            .ok()
            .and_then(|at| self.orders.get_mut(at));
        let Some(tracked) = held else {
            return report(out, refusal(Reason::UnknownOrder)).map_err(Error::Output);
        };
        if tracked.order.scope() != scope || unmade {
            return report(out, refusal(Reason::OrderContradiction)).map_err(Error::Output);
        }
        // A definitive refusal of the cancel allows a later one.
        if let OrderEvent::CommandRefused { command_id, .. } = event
            && tracked
                .cancel
                .is_some_and(|cancel| cancel.command_id == *command_id)
        {
            tracked.settle_cancel(*command_id, SendState::Delivered);
            tracked.retire_cancel();
        }
        let applied = tracked.order.apply(event.clone());
        let taken = !matches!(applied, Applied::Invalid(_));
        if taken {
            tracked.touch(now);
        }
        match event {
            OrderEvent::Acknowledged
            | OrderEvent::Rejected { .. }
            | OrderEvent::Cancelled
            | OrderEvent::Modified { .. } => {
                if taken {
                    tracked.place_arrived();
                }
            }
            OrderEvent::CommandConfirmed { command_id } => {
                tracked.settle_cancel(*command_id, SendState::Delivered);
            }
            // The refusal of a cancel retired it above.
            OrderEvent::CommandUnknown { .. } | OrderEvent::CommandRefused { .. } => {}
        }
        match applied {
            Applied::Changed | Applied::Overfilled { .. } => {
                let (status, filled) = (tracked.order.status(), tracked.order.filled());
                out.order_changed(client_order_id, status, filled)
            }
            Applied::Duplicate => Ok(()),
            Applied::Invalid(_) => report(out, refusal(Reason::OrderContradiction)),
            Applied::HoldRequired => report(out, refusal(Reason::UnresolvedCommands)),
        }
        .map_err(Error::Output)?;
        match event {
            OrderEvent::CommandRefused { command_id, .. } | OrderEvent::CommandUnknown { command_id }
                if taken =>
            {
                sweep::incomplete(tracked, *command_id, out).map_err(Error::Output)
            }
            OrderEvent::Acknowledged
            | OrderEvent::Rejected { .. }
            | OrderEvent::Cancelled
            | OrderEvent::Modified { .. }
            | OrderEvent::CommandConfirmed { .. }
            | OrderEvent::CommandRefused { .. }
            | OrderEvent::CommandUnknown { .. } => Ok(()),
        }
    }

    /// A staged command was refused before it left, so it was certainly never sent: a refused
    /// place closes its order as `NeverSent` and a refused cancel is forgotten. Any other id is
    /// not this partition's and changes nothing. A command already known to have arrived, or
    /// with an unknown outcome, is a contradiction and stays as it is.
    ///
    /// Do not call it for a command that may have reached the venue.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn command_refused<O: Output>(
        &mut self,
        command_id: CommandId,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        for tracked in &mut self.orders {
            let Some(issued) = tracked.issued(command_id) else {
                continue;
            };
            let contradiction = recovery::about(tracked, command_id, Reason::OrderContradiction);
            if issued.send != SendState::Staged || tracked.is_unresolved(command_id) {
                return report(out, contradiction).map_err(Error::Output);
            }
            tracked.touch(now);
            if tracked.place.is_none_or(|place| place.command_id != command_id) {
                for cancel in [&mut tracked.cancel, &mut tracked.former_cancel] {
                    cancel.take_if(|cancel| cancel.command_id == command_id);
                }
                return sweep::incomplete(tracked, command_id, out).map_err(Error::Output);
            }
            let id = *tracked.id();
            return match tracked.order.apply_local(LocalEvent::NeverSent) {
                Applied::Changed => out.order_changed(id, tracked.order.status(), tracked.order.filled()),
                Applied::Invalid(_) => report(out, contradiction),
                Applied::Duplicate | Applied::Overfilled { .. } | Applied::HoldRequired => Ok(()),
            }
            .map_err(Error::Output);
        }
        Ok(())
    }

    /// The one fill path: [`ExecutionLedger::admit`], then, for a new execution only,
    /// `book`'s [`orders::NewExecution::apply`]. A repeated execution changes nothing and emits
    /// nothing.
    ///
    /// An unknown order, a conflicting or too old execution and a fill the order cannot take
    /// change nothing and ask for a halt of the account. A fill beyond the order's quantity is
    /// booked in full, reported and asks for the same.
    ///
    /// # Errors
    /// [`FillError`]: a full ledger or books that refuse. Discard the turn.
    pub fn fill<B: Book, O: Output>(
        &mut self,
        execution: &Execution,
        now: Timestamp,
        book: B,
        out: &mut O,
    ) -> Result<(), FillError<B::Error, O::Error>> {
        let id = execution.client_order_id;
        let refusal = |reason| Refusal {
            reason,
            scope: Some(execution.scope),
            command_id: None,
            client_order_id: Some(id),
            execution_id: Some(execution.fill.execution_id),
        };
        let held = self.find(&id).ok().and_then(|at| self.orders.get_mut(at));
        let Some(tracked) = held else {
            return report(out, refusal(Reason::UnknownOrder)).map_err(FillError::Output);
        };
        // `admit` allocates to report a conflict, so a conflict is found first. Admitting the
        // held execution itself moves the ledger's time as admitting this one would, and gives
        // `Duplicate` only if the entry is still retained.
        let other = self
            .ledger
            .get(&execution.scope, &execution.fill.execution_id)
            .filter(|held| *held != execution)
            .cloned();
        if let Some(held) = other
            && matches!(self.ledger.admit(held, now), Ok(Admission::Duplicate))
        {
            return report(out, refusal(Reason::DuplicateConflict)).map_err(FillError::Output);
        }
        let new = match self.ledger.admit(execution.clone(), now) {
            Ok(Admission::New(new)) => new,
            Ok(Admission::Duplicate) => return Ok(()),
            Err(LedgerError::Full) => return Err(FillError::LedgerFull),
            Err(LedgerError::Conflict { .. }) => {
                return report(out, refusal(Reason::DuplicateConflict)).map_err(FillError::Output);
            }
            Err(LedgerError::TooOld) => {
                return report(out, refusal(Reason::ExecutionTooOld)).map_err(FillError::Output);
            }
        };
        let applied = match book.book(new, &mut tracked.order) {
            Ok(applied) => applied,
            Err(FillRefused::Order(_)) => {
                return report(out, refusal(Reason::OrderContradiction)).map_err(FillError::Output);
            }
            Err(FillRefused::Book(error)) => return Err(FillError::Book(error)),
        };
        tracked.place_arrived();
        tracked.touch(now.max(execution.fill.executed_at));
        out.order_changed(id, tracked.order.status(), tracked.order.filled())
            .map_err(FillError::Output)?;
        if matches!(applied, Applied::Overfilled { .. }) {
            report(out, refusal(Reason::Overfill)).map_err(FillError::Output)?;
        }
        Ok(())
    }

    /// Replaces the whole partition with saved state, without allocating. `orders` are in
    /// client order id order and `executions` are what the ledger held at `observed_at`. An
    /// `issued` below the number of a saved command id of this namespace is refused.
    ///
    /// # Errors
    /// [`InvalidSaved`]; the partition is then partly filled: discard it.
    pub fn restore(
        &mut self,
        issued: u64,
        orders: impl IntoIterator<Item = SavedOrder>,
        observed_at: Timestamp,
        executions: impl IntoIterator<Item = Execution>,
    ) -> Result<(), InvalidSaved> {
        self.orders.clear();
        self.due = 0;
        self.sweep_after = None;
        self.clear_report();
        self.agreements.clear();
        for saved in orders {
            let order = Order::from_record(saved.order).map_err(|_| InvalidSaved)?;
            let cancels = [saved.cancel, saved.former_cancel]
                .into_iter()
                .flatten()
                .map(|cancel| cancel.command_id);
            let place = saved.place.map(|place| place.command_id);
            // Only an order that waits, or closed while it did, has no place command.
            let commandless = match order.status() {
                Status::WaitingForApproval => place.is_none(),
                Status::NeverSent => true,
                Status::PendingNew
                | Status::Working
                | Status::PartiallyFilled
                | Status::Filled
                | Status::Cancelled
                | Status::Rejected => place.is_some(),
            };
            // Nothing was sent for such an order, so its place can have had no result.
            let resulted = matches!(order.status(), Status::WaitingForApproval | Status::NeverSent)
                && saved.place.is_some_and(|place| place.send != SendState::Staged);
            if !commandless || resulted {
                return Err(InvalidSaved);
            }
            if place
                .into_iter()
                .chain(cancels)
                .chain(order.unresolved())
                .any(|id| self.not_yet_made(id, issued))
            {
                return Err(InvalidSaved);
            }
            let ascending = self
                .orders
                .last()
                .is_none_or(|last| last.id() < order.client_order_id());
            if !ascending || self.orders.len() >= self.capacity {
                return Err(InvalidSaved);
            }
            if saved.kill == KillMark::Due {
                self.due = self.due.saturating_add(1);
            }
            self.orders.push(Tracked {
                order,
                clearance: saved.clearance,
                place: saved.place,
                cancel: saved.cancel,
                former_cancel: saved.former_cancel,
                kill: saved.kill,
                touched_at: saved.touched_at,
            });
        }
        self.ledger
            .replace(observed_at, executions)
            .map_err(|_| InvalidSaved)?;
        self.issued = issued;
        Ok(())
    }

    fn find(&self, id: &ClientOrderId) -> Result<usize, usize> {
        self.orders.binary_search_by(|held| held.id().cmp(id))
    }

    /// Whether `id` is one this partition would still make after `issued` ids.
    fn not_yet_made(&self, id: CommandId, issued: u64) -> bool {
        self.number_of(id).is_some_and(|number| number > issued)
    }

    /// The number of an id of this partition's namespace.
    fn number_of(&self, id: CommandId) -> Option<u64> {
        id.as_str()
            .as_bytes()
            .strip_prefix(self.namespace.get(..self.namespace_len).unwrap_or_default())
            .and_then(|rest| rest.strip_prefix(b"-"))
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| digits.parse::<u64>().ok())
    }

    /// `<namespace>-<number>`, the number one above `issued`.
    fn command_id_after<E: std::error::Error>(&self, issued: u64) -> Result<CommandId, Error<E>> {
        let number = issued.checked_add(1).ok_or(Error::CommandIdsExhausted)?;
        let mut text = [0_u8; 36];
        let mut rest = text.as_mut_slice();
        // The settings bound the namespace, so both writes fit.
        rest.write_all(self.namespace.get(..self.namespace_len).unwrap_or_default())
            .and_then(|()| write!(rest, "-{number}"))
            .map_err(|_| Error::CommandIdsExhausted)?;
        let left = rest.len();
        text.get(..text.len().saturating_sub(left))
            .and_then(|written| std::str::from_utf8(written).ok())
            .and_then(|written| CommandId::new(written).ok())
            .ok_or(Error::CommandIdsExhausted)
    }

    fn next_command_id<E: std::error::Error>(&mut self) -> Result<CommandId, Error<E>> {
        let id = self.command_id_after(self.issued)?;
        self.issued = self.issued.saturating_add(1);
        Ok(id)
    }
}

/// The refusal and, when its account is known, the halt it asks for.
fn report<O: Output>(out: &mut O, refusal: Refusal) -> Result<(), O::Error> {
    out.refused(refusal)?;
    match refusal.scope {
        Some(scope) => out.hold(scope, refusal.reason),
        None => Ok(()),
    }
}

/// Whole milliseconds, rounded down, so that a deadline is never later than the one given.
pub(crate) fn millis(at: Timestamp) -> i64 {
    at.unix_nanos().div_euclid(NANOS_PER_MILLI)
}
