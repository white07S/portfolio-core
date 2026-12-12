//! The strategy partition: each strategy's bounded state, timers and pending facts.

use std::sync::Arc;

use clock::Timestamp;
use ids::ClientOrderId;
use orders::Status;

use crate::settings::{Parameters, Tables};
use crate::{NOTIFICATION_TIMER, Settings, SettingsError, StrategyTag};

/// An order fact a strategy learns of after the fact, in the next turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderFact {
    pub client_order_id: ClientOrderId,
    pub status: Status,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Meta {
    pub(crate) head: u32,
    pub(crate) len: u32,
    /// The deadline of the armed notification timer.
    pub(crate) notify: Option<Timestamp>,
}

const IDLE: Meta = Meta {
    head: 0,
    len: 0,
    notify: None,
};

/// Saved state that breaks a rule of the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the saved strategy state does not fit the configuration")]
pub struct StateRefused;

/// The strategy partition. Only [`crate::deliver`], [`crate::record_disposition`] and
/// [`StrategyState::restore`] change it.
///
/// A read view gives no way to change it:
///
/// ```compile_fail
/// fn reader(state: cache::Read<'_, strategy_engine::StrategyState>) {
///     let _: &mut strategy_engine::StrategyState = state.get();
/// }
/// ```
///
/// Another strategy's bytes cannot be written from outside:
///
/// ```compile_fail
/// fn writer(state: &mut strategy_engine::StrategyState) {
///     state.bytes.fill(0);
/// }
/// ```
#[derive(Debug)]
pub struct StrategyState {
    pub(crate) tables: Arc<Tables>,
    pub(crate) bytes: Box<[u8]>,
    pub(crate) timers: Box<[Option<Timestamp>]>,
    pub(crate) pending: Box<[Option<OrderFact>]>,
    pub(crate) meta: Box<[Meta]>,
}

fn reserved<T: Clone>(len: usize, value: T) -> Result<Box<[T]>, SettingsError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| SettingsError::Memory)?;
    out.resize(len, value);
    Ok(out.into_boxed_slice())
}

impl cache::State for StrategyState {
    type Config = Settings;
    type Error = SettingsError;

    fn try_new(config: &Settings) -> Result<Self, SettingsError> {
        let tables = Arc::new(Tables::build(config)?);
        Ok(Self {
            bytes: reserved(tables.state_bytes, 0)?,
            timers: reserved(tables.timer_slots, None)?,
            pending: reserved(tables.pending_slots, None)?,
            meta: reserved(tables.registrations.len(), IDLE)?,
            tables,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        // Both banks come from one configuration, so the lengths agree.
        for (into, from) in self.bytes.iter_mut().zip(&source.bytes) {
            *into = *from;
        }
        for (into, from) in self.timers.iter_mut().zip(&source.timers) {
            *into = *from;
        }
        for (into, from) in self.pending.iter_mut().zip(&source.pending) {
            *into = *from;
        }
        for (into, from) in self.meta.iter_mut().zip(&source.meta) {
            *into = *from;
        }
    }
}

/// One registered strategy and what the partition holds of it.
#[derive(Debug, Clone, Copy)]
pub struct StrategyView<'a> {
    pub tag: StrategyTag,
    pub implementation: &'a str,
    pub version: u32,
    pub state_schema_version: u32,
    pub parameters: &'a Parameters,
    /// The strategy's own state, its whole reserved size.
    pub state: &'a [u8],
    /// The armed deadline of each owned timer.
    pub timers: &'a [Option<Timestamp>],
    /// The notification timer's deadline, if armed.
    pub notification: Option<Timestamp>,
    pending: &'a [Option<OrderFact>],
    head: u32,
    len: u32,
}

impl StrategyView<'_> {
    /// The most facts that can wait.
    #[must_use]
    pub fn pending_capacity(&self) -> usize {
        self.pending.len()
    }

    /// The facts waiting for a callback, oldest first.
    pub fn pending(&self) -> impl Iterator<Item = OrderFact> + '_ {
        let capacity = self.pending.len();
        (0..self.len as usize).filter_map(move |offset| {
            let at = (self.head as usize).checked_add(offset)?.checked_rem(capacity)?;
            self.pending.get(at).copied().flatten()
        })
    }
}

/// A strategy's saved form, for [`StrategyState::restore`].
#[derive(Debug)]
pub struct Saved<'a, F = OrderFact> {
    pub tag: StrategyTag,
    pub state_schema_version: u32,
    pub state: &'a [u8],
    pub timers: &'a [Option<Timestamp>],
    pub notification: Option<Timestamp>,
    /// Oldest first.
    pub pending: &'a [F],
}

impl StrategyState {
    /// Every registered strategy, in ascending tag order.
    pub fn strategies(&self) -> impl Iterator<Item = StrategyView<'_>> {
        self.tables
            .registrations
            .iter()
            .zip(&self.meta)
            .filter_map(|(registration, meta)| {
                Some(StrategyView {
                    tag: registration.tag,
                    implementation: &registration.implementation,
                    version: registration.version,
                    state_schema_version: registration.schema_version,
                    parameters: &registration.parameters,
                    state: self.bytes.get(registration.state.clone())?,
                    timers: self.timers.get(registration.timers.clone())?,
                    notification: meta.notify,
                    pending: self.pending.get(registration.pending.clone())?,
                    head: meta.head,
                    len: meta.len,
                })
            })
    }

    /// Whether strategy `tag` is registered for `account` and `instrument`: it may trade the
    /// instrument on the account and receives data for it.
    #[must_use]
    pub fn registered(
        &self,
        tag: StrategyTag,
        account: &orders::Scope,
        instrument: &ids::InstrumentId,
    ) -> bool {
        self.tables
            .index(tag)
            .and_then(|index| self.tables.registrations.get(index))
            .is_some_and(|registration| {
                registration.accounts.contains(account) && registration.instruments.contains(instrument)
            })
    }

    #[must_use]
    pub fn strategy(&self, tag: StrategyTag) -> Option<StrategyView<'_>> {
        self.strategies().find(|view| view.tag == tag)
    }

    /// The timer `local` of strategy `tag`, suspended by a failed turn, is armed again at
    /// `deadline`: that is the firing to accept from now on, even if the strategy has since
    /// asked to move or cancel it, which a suspended timer refuses. Nothing changes for a timer
    /// that is not registered.
    pub fn timer_rearmed(&mut self, tag: StrategyTag, local: u16, deadline: Timestamp) {
        let Some(index) = self.tables.index(tag) else {
            return;
        };
        if local == NOTIFICATION_TIMER {
            if let Some(meta) = self.meta.get_mut(index) {
                meta.notify = Some(deadline);
            }
        } else if let Some(slot) = self
            .tables
            .registrations
            .get(index)
            .and_then(|registration| self.timers.get_mut(registration.timers.clone()))
            .and_then(|timers| timers.get_mut(usize::from(local)))
        {
            *slot = Some(deadline);
        }
    }

    /// Replace everything with the saved strategies, which must be exactly the registered ones.
    /// Nothing changes if any is refused.
    pub fn restore<'a, F, I>(&mut self, saved: I) -> Result<(), StateRefused>
    where
        F: Copy + Into<OrderFact> + 'a,
        I: ExactSizeIterator<Item = Saved<'a, F>> + Clone,
    {
        let tables = Arc::clone(&self.tables);
        if saved.len() != tables.registrations.len() {
            return Err(StateRefused);
        }
        for (registration, saved) in tables.registrations.iter().zip(saved.clone()) {
            let fits = saved.tag == registration.tag
                && saved.state_schema_version == registration.schema_version
                && saved.state.len() == registration.state.len()
                && saved.timers.len() == registration.timers.len()
                && saved.pending.len() <= registration.pending.len();
            if !fits {
                return Err(StateRefused);
            }
        }
        for (index, (registration, saved)) in tables.registrations.iter().zip(saved).enumerate() {
            copy(&mut self.bytes, &registration.state, saved.state);
            copy(&mut self.timers, &registration.timers, saved.timers);
            let ring = self
                .pending
                .get_mut(registration.pending.clone())
                .ok_or(StateRefused)?;
            ring.fill(None);
            for (slot, fact) in ring.iter_mut().zip(saved.pending) {
                *slot = Some((*fact).into());
            }
            *self.meta.get_mut(index).ok_or(StateRefused)? = Meta {
                head: 0,
                len: u32::try_from(saved.pending.len()).map_err(|_| StateRefused)?,
                notify: saved.notification,
            };
        }
        Ok(())
    }
}

fn copy<T: Copy>(into: &mut [T], range: &std::ops::Range<usize>, from: &[T]) {
    if let Some(target) = into.get_mut(range.clone()) {
        for (into, from) in target.iter_mut().zip(from) {
            *into = *from;
        }
    }
}

/// The ring of one strategy's pending facts.
pub(crate) struct Ring<'a> {
    pub(crate) slots: &'a mut [Option<OrderFact>],
    pub(crate) meta: &'a mut Meta,
}

impl Ring<'_> {
    pub(crate) fn push(&mut self, fact: OrderFact) -> bool {
        let capacity = self.slots.len();
        let Some(len) = self
            .meta
            .len
            .checked_add(1)
            .filter(|&len| len as usize <= capacity)
        else {
            return false;
        };
        let end = (self.meta.head as usize).checked_add(self.meta.len as usize);
        let Some(slot) = end
            .and_then(|end| end.checked_rem(capacity))
            .and_then(|at| self.slots.get_mut(at))
        else {
            return false;
        };
        *slot = Some(fact);
        self.meta.len = len;
        true
    }

    pub(crate) fn pop(&mut self) -> Option<OrderFact> {
        let len = self.meta.len.checked_sub(1)?;
        let next = (self.meta.head as usize)
            .checked_add(1)?
            .checked_rem(self.slots.len())?;
        let fact = self.slots.get_mut(self.meta.head as usize)?.take();
        self.meta.head = u32::try_from(next).ok()?;
        self.meta.len = len;
        fact
    }
}

impl<F> Clone for Saved<'_, F> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<F> Copy for Saved<'_, F> {}
