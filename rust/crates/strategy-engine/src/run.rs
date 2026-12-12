//! Delivering one event to one strategy.

use std::sync::Arc;

use clock::Timestamp;
use data_engine::{Admitted, DataState};
use portfolio::{ConversionChange, FeeChange, FeeStatus, MovementChange};

use crate::emit::{Emitter, Failure, Output};
use crate::state::{Meta, Ring};
use crate::views::{Accounts, Attribution, OwnOrders, Views};
use crate::{NOTIFICATION_TIMER, OrderFact, Parameters, StrategyState, StrategyTag};

/// What trading is permitted, from controls' first barrier. A held strategy still receives
/// facts, so it can keep its state and cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trading {
    Open,
    /// Risk classifies new and modified orders; controls enforces the classification.
    ReduceOnly,
    /// New and modified orders are refused here, before risk.
    Halted,
}

/// What a callback is told, besides its context.
#[derive(Debug, Clone, Copy)]
pub enum Event<'a> {
    /// An accepted observation of one of the strategy's instruments.
    Observation(&'a Admitted),
    /// One of the strategy's timers fired; `scheduled_at` is the deadline it was armed for.
    Timer { local: u16, scheduled_at: Timestamp },
    /// A fact about one of the strategy's orders, after the owning state changed.
    Order(OrderFact),
    /// A fee, after the book changed: waiting for its execution, overdue, or applied.
    ///
    /// `owner` is the strategy whose order the execution filled, if that is known. An applied
    /// fee reaches that strategy alone, and none when the owner is unknown. A fee still waiting
    /// or overdue has no verified execution: `owner` is ignored, and it reaches each strategy
    /// it is delivered to that is registered for the account.
    Fee {
        change: &'a FeeChange,
        owner: Option<StrategyTag>,
    },
    /// A cash movement, after the book changed. It reaches the strategies registered for its
    /// account.
    Movement(&'a MovementChange),
    /// A conversion of cash, after the book changed, with both legs. It reaches the strategies
    /// registered for its account.
    Conversion(&'a ConversionChange),
}

/// What the turn gives every call.
#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub now: Timestamp,
    pub trading: Trading,
    pub data: &'a DataState,
    pub views: Views<'a>,
}

/// What a callback sees. It has no clock, storage, network or random source, and no other
/// strategy's state. Only the engine builds one:
///
/// ```compile_fail,E0639
/// fn forge(context: &strategy_engine::Context<'_>) -> strategy_engine::Context<'static> {
///     strategy_engine::Context {
///         now: context.now,
///         tag: context.tag,
///         parameters: todo!(),
///         trading: strategy_engine::Trading::Open,
///         data: todo!(),
///         orders: todo!(),
///         accounts: todo!(),
///         attribution: todo!(),
///         event: todo!(),
///     }
/// }
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub struct Context<'a> {
    pub now: Timestamp,
    pub tag: StrategyTag,
    pub parameters: &'a Parameters,
    pub trading: Trading,
    /// Read-only accepted market data.
    pub data: &'a DataState,
    /// Read-only: the strategy's own orders.
    pub orders: OwnOrders<'a>,
    /// Read-only: the books of the accounts the strategy is registered for.
    pub accounts: Accounts<'a>,
    /// Read-only: the positions risk attributes to the strategy.
    pub attribution: Attribution<'a>,
    pub event: Event<'a>,
}

/// A callback gave up: its state or input broke an invariant. The turn is rolled back and the
/// kernel halts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the strategy failed")]
pub struct StrategyFault;

impl From<crate::Failed> for StrategyFault {
    fn from(_: crate::Failed) -> Self {
        Self
    }
}

/// A strategy implementation: code only. Its state is the bytes the partition keeps for it, so a
/// callback depends on its context, those bytes and its registration alone.
///
/// The compiler does not keep an implementation from reading a clock or the network; contract
/// tests and review do.
pub trait Strategy {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault>;
}

/// Why an event was not delivered. Every one rolls the turn back.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error<E> {
    #[error("no strategy has this tag")]
    Unregistered,
    #[error(transparent)]
    Fault(StrategyFault),
    #[error("the output failed")]
    Output(E),
    #[error("the callback made more requests than its capacity")]
    OutputBudget,
    #[error("a timer fired that the strategy did not arm")]
    UnknownTimer,
    #[error("the pending facts are full")]
    PendingFull,
    #[error("the deadline of the notification timer is past the latest time")]
    DeadlineOverflow,
}

fn arm_notification<O: Output>(
    out: &mut O,
    tag: StrategyTag,
    meta: &mut Meta,
    now: Timestamp,
) -> Result<(), Error<O::Error>> {
    if meta.notify.is_some() {
        return Ok(());
    }
    // The earliest representable time after now.
    let deadline = now
        .unix_nanos()
        .checked_add(1)
        .map(Timestamp::from_unix_nanos)
        .ok_or(Error::DeadlineOverflow)?;
    out.schedule_timer(tag, NOTIFICATION_TIMER, deadline)
        .map_err(Error::Output)?;
    meta.notify = Some(deadline);
    Ok(())
}

/// Queue a fact for a callback in a later turn, without running the strategy, and arm its
/// notification timer if needed.
pub fn record_disposition<O: Output>(
    state: &mut StrategyState,
    tag: StrategyTag,
    fact: OrderFact,
    now: Timestamp,
    out: &mut O,
) -> Result<(), Error<O::Error>> {
    let tables = Arc::clone(&state.tables);
    let index = tables.index(tag).ok_or(Error::Unregistered)?;
    let registration = tables.registrations.get(index).ok_or(Error::Unregistered)?;
    let slots = state
        .pending
        .get_mut(registration.pending.clone())
        .ok_or(Error::Unregistered)?;
    let meta = state.meta.get_mut(index).ok_or(Error::Unregistered)?;
    let mut ring = Ring { slots, meta };
    if !ring.push(fact) {
        return Err(Error::PendingFull);
    }
    arm_notification(out, tag, ring.meta, now)
}

/// Run strategy `tag` on `event`.
///
/// An observation of an instrument the strategy does not list is not delivered, and neither is
/// the fee, movement or conversion of an account it is not registered for, or an applied fee it does not
/// own. The
/// notification timer delivers one pending fact and rearms while more wait. A refusal of a
/// request is a value and a coded output; an error means the turn must be rolled back.
pub fn deliver<S: Strategy, O: Output>(
    state: &mut StrategyState,
    tag: StrategyTag,
    strategy: &S,
    inputs: &Inputs<'_>,
    event: Event<'_>,
    out: &mut O,
) -> Result<(), Error<O::Error>> {
    let tables = Arc::clone(&state.tables);
    let index = tables.index(tag).ok_or(Error::Unregistered)?;
    let registration = tables.registrations.get(index).ok_or(Error::Unregistered)?;
    let bytes = state
        .bytes
        .get_mut(registration.state.clone())
        .ok_or(Error::Unregistered)?;
    let timers = state
        .timers
        .get_mut(registration.timers.clone())
        .ok_or(Error::Unregistered)?;
    let slots = state
        .pending
        .get_mut(registration.pending.clone())
        .ok_or(Error::Unregistered)?;
    let meta = state.meta.get_mut(index).ok_or(Error::Unregistered)?;

    let mut notified = false;
    let event = match event {
        Event::Observation(admitted) => {
            let instrument = admitted.observation.value.header().instrument;
            if registration.instruments.binary_search(&instrument).is_err() {
                return Ok(());
            }
            event
        }
        Event::Timer { local, scheduled_at } if local == NOTIFICATION_TIMER => {
            if meta.notify != Some(scheduled_at) {
                return Err(Error::UnknownTimer);
            }
            meta.notify = None;
            notified = true;
            let mut ring = Ring { slots, meta };
            let fact = ring.pop().ok_or(Error::UnknownTimer)?;
            Event::Order(fact)
        }
        Event::Timer { local, scheduled_at } => {
            let slot = timers.get_mut(usize::from(local)).ok_or(Error::UnknownTimer)?;
            if *slot != Some(scheduled_at) {
                return Err(Error::UnknownTimer);
            }
            *slot = None;
            event
        }
        Event::Fee { change, owner } => {
            let other = change.status == FeeStatus::Applied && owner != Some(tag);
            if other || registration.accounts.binary_search(&change.scope).is_err() {
                return Ok(());
            }
            event
        }
        Event::Movement(change) => {
            if registration.accounts.binary_search(&change.scope).is_err() {
                return Ok(());
            }
            event
        }
        Event::Conversion(change) => {
            if registration.accounts.binary_search(&change.scope).is_err() {
                return Ok(());
            }
            event
        }
        Event::Order(_) => event,
    };

    let context = Context {
        now: inputs.now,
        tag,
        parameters: &registration.parameters,
        trading: inputs.trading,
        data: inputs.data,
        orders: OwnOrders {
            tag,
            all: inputs.views.orders,
        },
        accounts: Accounts {
            permitted: &registration.accounts,
            books: inputs.views.books,
        },
        attribution: Attribution {
            tag,
            all: inputs.views.attribution,
        },
        event,
    };
    let mut emitter = Emitter::new(out, registration, inputs.now, inputs.trading, timers);
    let result = strategy.on_event(&context, bytes, &mut emitter);
    match emitter.failure.take() {
        Some(Failure::Output(error)) => return Err(Error::Output(error)),
        Some(Failure::Budget) => return Err(Error::OutputBudget),
        None => {}
    }
    result.map_err(Error::Fault)?;
    if notified && meta.len > 0 {
        arm_notification(out, tag, meta, inputs.now)?;
    }
    Ok(())
}
