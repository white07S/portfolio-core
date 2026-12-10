//! The one place a duplicate execution is detected, with bounded memory.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, DefaultHasher};
use std::num::NonZeroUsize;
use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, ExecutionId, OrderSide};
use ids::{AccountId, InstrumentId, InvalidId, VenueId};
use money::Currency;

use crate::order::{Applied, Fill, InvalidReason, Order};

/// The venue and account in which execution ids are unique.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Scope {
    venue: VenueId,
    account: AccountId,
}

impl Scope {
    /// Checks both texts as a [`VenueId`] and an [`AccountId`].
    pub fn new(venue: impl AsRef<str>, account: impl AsRef<str>) -> Result<Self, InvalidId> {
        Ok(Self {
            venue: VenueId::new(venue)?,
            account: AccountId::new(account)?,
        })
    }

    /// A scope of ids that are already checked.
    #[must_use]
    pub fn from_ids(venue: VenueId, account: AccountId) -> Self {
        Self { venue, account }
    }

    #[must_use]
    pub fn venue(&self) -> VenueId {
        self.venue
    }
    #[must_use]
    pub fn account(&self) -> AccountId {
        self.account
    }
}

/// A fill with the context its caller supplies. The deduplication key is
/// `(scope.venue, scope.account, fill.execution_id)`, independent of order and instrument.
/// If a venue reuses trade ids per day or instrument, the adapter must encode that
/// additional scope into `ExecutionId` before constructing this record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    pub scope: Scope,
    pub instrument: InstrumentId,
    pub client_order_id: ClientOrderId,
    pub side: OrderSide,
    pub fill: Fill,
    pub currency: Currency,
}

type Key = (Scope, ExecutionId);

/// [`DefaultHasher::new`] keys SipHash with zeros in every process, so one build does the same
/// work for the same executions on every run. Rust may change the algorithm between releases.
type FixedSeed = BuildHasherDefault<DefaultHasher>;

/// A capacity or horizon the ledger cannot work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidLedger {
    #[error("the ledger's capacity must be above zero")]
    ZeroCapacity,
    #[error("the ledger's retention horizon must be above zero")]
    ZeroHorizon,
    #[error("the memory for the ledger's capacity cannot be reserved")]
    CapacityTooLarge,
}

/// Why the ledger will not let an execution be applied. Nothing may be applied or dropped to
/// get around any of these.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    /// The key is held with other contents. Reconcile.
    #[error("execution id was already applied with different contents")]
    Conflict { held: Box<Execution> },
    /// Executed longer ago than the horizon, so it may repeat an entry already dropped.
    /// Reconcile.
    #[error("execution is older than the retention horizon")]
    TooOld,
    /// Every entry is still within the horizon. Halt: new fills cannot be told from repeats.
    #[error("the execution ledger is full")]
    Full,
}

/// What [`ExecutionLedger::admit`] found.
#[derive(Debug)]
#[must_use = "a new execution is applied only by `NewExecution::apply`"]
#[expect(
    clippy::large_enum_variant,
    reason = "boxing would allocate on every new fill"
)]
pub enum Admission<'a> {
    New(NewExecution<'a>),
    /// Already recorded with the same contents. There is nothing to apply.
    Duplicate,
}

/// The portfolio side of a fill, called by [`NewExecution::apply`] once the order has accepted.
pub trait FillBook {
    type Error: std::error::Error;

    /// Books the execution `booking` carries, or refuses it. On an error the book must be
    /// unchanged: the order and the ledger are then left as they were too.
    fn book(&mut self, booking: Booking<'_>) -> Result<(), Self::Error>;
}

/// The one execution a [`FillBook`] is to book. Only [`NewExecution::apply`] builds it, and
/// [`FillBook::book`] takes it by value, so it is used once and for that execution only. A book
/// that wraps another passes it on.
///
/// It cannot be built outside this crate:
///
/// ```compile_fail,E0451
/// fn forge(execution: &orders::Execution) -> orders::Booking<'_> {
///     orders::Booking { execution }
/// }
/// ```
///
/// Nor used twice, so it is not `Copy`:
///
/// ```compile_fail,E0382
/// fn twice<B: orders::FillBook>(book: &mut B, booking: orders::Booking<'_>) {
///     let _ = book.book(booking);
///     let _ = book.book(booking);
/// }
/// ```
///
/// Nor cloned:
///
/// ```compile_fail,E0308
/// fn copy<'a>(booking: &orders::Booking<'a>) -> orders::Booking<'a> {
///     booking.clone()
/// }
/// ```
#[derive(Debug)]
pub struct Booking<'a> {
    execution: &'a Execution,
}

impl<'a> Booking<'a> {
    #[must_use]
    pub fn execution(&self) -> &'a Execution {
        self.execution
    }
}

/// Why a new execution was not applied. Nothing changed and the id was not recorded. Keep the
/// execution and reconcile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FillRefused<E: std::error::Error> {
    #[error("the order refused the execution: {0}")]
    Order(InvalidReason),
    #[error("the book refused the execution: {0}")]
    Book(E),
}

/// An execution the ledger has not recorded, and the only way a fill reaches an [`Order`] or a
/// [`FillBook`].
///
/// It borrows the ledger, so nothing else can be admitted until it is applied or dropped.
#[derive(Debug)]
#[must_use = "dropping a new execution applies nothing"]
pub struct NewExecution<'a> {
    ledger: &'a mut ExecutionLedger,
    execution: Execution,
}

impl NewExecution<'_> {
    #[must_use]
    pub fn execution(&self) -> &Execution {
        &self.execution
    }

    /// Applies the execution to `order` and `book` and records its id, all or nothing. The
    /// order is checked first, then the book books it; if either refuses, nothing changes and
    /// the id stays new.
    ///
    /// Returns what happened to the order: [`Applied::Changed`] or [`Applied::Overfilled`].
    pub fn apply<B: FillBook>(
        self,
        order: &mut Order,
        book: &mut B,
    ) -> Result<Applied, FillRefused<B::Error>> {
        let totals = order.totals_after(&self.execution).map_err(FillRefused::Order)?;
        book.book(Booking {
            execution: &self.execution,
        })
        .map_err(FillRefused::Book)?;
        let applied = order.fill(totals);
        self.ledger.insert(self.execution);
        Ok(applied)
    }
}

/// The record of applied executions for the last `horizon`, at most `capacity` of them.
///
/// An entry is dropped only once it was executed longer ago than the horizon, and a fill that
/// old is refused, so a dropped entry cannot be counted again. Choose a horizon at least as
/// long as the venue can resend an execution. This type reads no clock: `now` is an argument,
/// and the latest one seen is kept, so admission never moves time backwards. A state-bank
/// reset with [`Self::copy_from`] also restores the recorded time.
///
/// The memory for `capacity` entries is reserved when it is built, so admitting, recording and
/// dropping executions allocate nothing, except reporting a conflict. [`Self::copy_from`]
/// restores a state bank without allocating; [`Self::restore`] rebuilds from journal records
/// outside a decision turn and allocates temporary storage.
///
/// The hash seed is fixed, so whoever chooses execution ids can choose ones that collide. The
/// ledger never holds more than `capacity` entries, and an entry leaves once it is older than
/// the horizon. A lookup or a recording therefore compares at most `capacity` keys however the
/// ids were chosen, and [`Self::copy_from`] hashes and compares none. What that costs is bounded
/// by an instruction ceiling in this repository (`rust/benches/collisions.rs`): a full ledger of
/// 32 colliding ids, one lookup that finds, one that does not, and a recording that drops an aged
/// entry. Choose a capacity whose worst case you can afford.
#[derive(Debug)]
pub struct ExecutionLedger {
    capacity: NonZeroUsize,
    horizon: Duration,
    now: Timestamp,
    entries: HashMap<Key, Execution, FixedSeed>,
    /// The same keys as `entries`, oldest execution on top.
    by_time: BinaryHeap<Reverse<(Timestamp, Key)>>,
}

/// A copy has the same room reserved, which a derived clone would not give the heap.
impl Clone for ExecutionLedger {
    fn clone(&self) -> Self {
        let mut by_time = BinaryHeap::with_capacity(self.by_time.capacity());
        by_time.extend(self.by_time.iter().copied());
        Self {
            capacity: self.capacity,
            horizon: self.horizon,
            now: self.now,
            entries: self.entries.clone(),
            by_time,
        }
    }
}

/// `by_time` only indexes `entries`, so it is not compared.
impl PartialEq for ExecutionLedger {
    fn eq(&self, other: &Self) -> bool {
        self.capacity == other.capacity
            && self.horizon == other.horizon
            && self.now == other.now
            && self.entries == other.entries
    }
}

impl Eq for ExecutionLedger {}

impl ExecutionLedger {
    pub fn new(capacity: usize, horizon: Duration) -> Result<Self, InvalidLedger> {
        let capacity = NonZeroUsize::new(capacity).ok_or(InvalidLedger::ZeroCapacity)?;
        if horizon.is_zero() {
            return Err(InvalidLedger::ZeroHorizon);
        }
        // Twice the capacity: a map never more than half full reclaims the slots of dropped
        // entries in place instead of moving to a larger table.
        let slots = capacity
            .get()
            .checked_mul(2)
            .ok_or(InvalidLedger::CapacityTooLarge)?;
        let mut entries = HashMap::default();
        entries
            .try_reserve(slots)
            .map_err(|_| InvalidLedger::CapacityTooLarge)?;
        let mut by_time = BinaryHeap::new();
        by_time
            .try_reserve_exact(capacity.get())
            .map_err(|_| InvalidLedger::CapacityTooLarge)?;
        Ok(Self {
            capacity,
            horizon,
            now: Timestamp::from_unix_nanos(i64::MIN),
            entries,
            by_time,
        })
    }

    /// Replace all decision state with `source`, reusing this ledger's reserved storage.
    ///
    /// Both ledgers must have the same configured capacity and retention horizon. Copies all
    /// retained executions and the latest observed time, including moving time backwards when
    /// rolling back a failed turn. Does not read a clock, expire entries, apply fills, allocate
    /// or deallocate. Work is bounded by the configured capacity.
    ///
    /// # Panics
    ///
    /// Panics before changing anything if the capacity or horizon differs. A changed
    /// configuration requires an explicit migration, not a state-bank reset.
    pub fn copy_from(&mut self, source: &Self) {
        assert_eq!(self.capacity, source.capacity, "ledger capacities differ");
        assert_eq!(self.horizon, source.horizon, "ledger retention horizons differ");
        // Equal capacities give equal table sizes, so both reuse their storage. The map is
        // copied slot by slot: inserting again would cost the square of colliding keys.
        self.entries.clone_from(&source.entries);
        self.by_time.clone_from(&source.by_time);
        self.now = source.now;
    }

    /// Refills a new ledger after a restart from executions that were applied before, in
    /// any order. It takes the caller's journal at its word, so give it nothing else. Those older than the horizon at `now` are left out and repeats are ignored.
    /// It applies nothing to an order or a book.
    /// Allocates a temporary ledger so a failure leaves this one unchanged. For allocation-free
    /// restoration from another state bank, use [`Self::copy_from`].
    ///
    /// Fails with [`LedgerError::Conflict`] if two of them share a key but differ, and with
    /// [`LedgerError::Full`] if those within the horizon exceed the capacity.
    pub fn restore(
        &mut self,
        now: Timestamp,
        past: impl IntoIterator<Item = Execution>,
    ) -> Result<(), LedgerError> {
        let mut rebuilt = self.clone();
        rebuilt.advance(now);
        for execution in past {
            match rebuilt.admit(execution, now) {
                Ok(Admission::New(new)) => new.ledger.insert(new.execution),
                Ok(Admission::Duplicate) | Err(LedgerError::TooOld) => {}
                Err(error) => return Err(error),
            }
        }
        *self = rebuilt;
        Ok(())
    }

    /// Replaces every entry and the latest time seen with saved ones, reusing the reserved
    /// storage, so it does not allocate unless it reports a conflict. Unlike [`Self::restore`]
    /// it keeps nothing of what it held and leaves nothing out: `entries` are those another
    /// ledger of the same capacity and horizon held at `observed_at`.
    ///
    /// # Errors
    /// [`LedgerError::Conflict`] for a repeated key with other contents,
    /// [`LedgerError::TooOld`] for an entry the horizon has passed and [`LedgerError::Full`] for
    /// more than the capacity or a repeated entry. The ledger is
    /// then partly filled: discard it.
    pub fn replace(
        &mut self,
        observed_at: Timestamp,
        entries: impl IntoIterator<Item = Execution>,
    ) -> Result<(), LedgerError> {
        self.entries.clear();
        self.by_time.clear();
        self.now = observed_at;
        for execution in entries {
            match self.admit(execution, observed_at)? {
                Admission::New(new) => new.ledger.insert(new.execution),
                Admission::Duplicate => {
                    return Err(LedgerError::Full);
                }
            }
        }
        Ok(())
    }

    /// The most entries it holds.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity.get()
    }

    /// The latest time seen.
    #[must_use]
    pub fn observed_at(&self) -> Timestamp {
        self.now
    }

    /// Every retained execution, in no particular order.
    pub fn entries(&self) -> impl Iterator<Item = &Execution> {
        self.entries.values()
    }

    /// Decides whether `execution` may be applied at `now`.
    pub fn admit(&mut self, execution: Execution, now: Timestamp) -> Result<Admission<'_>, LedgerError> {
        self.advance(now);
        if let Some(held) = self.get(&execution.scope, &execution.fill.execution_id) {
            return if *held == execution {
                Ok(Admission::Duplicate)
            } else {
                Err(LedgerError::Conflict {
                    held: Box::new(held.clone()),
                })
            };
        }
        if self.is_too_old(execution.fill.executed_at) {
            return Err(LedgerError::TooOld);
        }
        if self.entries.len() >= self.capacity.get() {
            return Err(LedgerError::Full);
        }
        Ok(Admission::New(NewExecution {
            ledger: self,
            execution,
        }))
    }

    /// The recorded execution under this key, if it has not been dropped.
    #[must_use]
    pub fn get(&self, scope: &Scope, id: &ExecutionId) -> Option<&Execution> {
        self.entries.get(&(*scope, *id))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether an execution of `executed_at` is past the retention horizon as of
    /// [`Self::observed_at`], so that the ledger no longer holds it even if it recorded it.
    #[must_use]
    pub fn is_too_old(&self, executed_at: Timestamp) -> bool {
        self.now.since(executed_at) > self.horizon
    }

    /// Moves the latest time seen on to `now`, never back, and drops the entries the horizon
    /// has then passed, as [`Self::admit`] does. Allocates nothing.
    pub fn advance(&mut self, now: Timestamp) {
        self.now = self.now.max(now);
        while let Some(Reverse((executed_at, _))) = self.by_time.peek() {
            if !self.is_too_old(*executed_at) {
                break;
            }
            if let Some(Reverse((_, key))) = self.by_time.pop() {
                self.entries.remove(&key);
            }
        }
    }

    /// The caller has had `execution` admitted, which checked the room.
    fn insert(&mut self, execution: Execution) {
        let key = (execution.scope, execution.fill.execution_id);
        self.by_time.push(Reverse((execution.fill.executed_at, key)));
        self.entries.insert(key, execution);
    }
}

#[cfg(test)]
#[path = "../tests/collisions/mod.rs"]
mod collisions;

#[cfg(test)]
mod tests {
    use std::hash::BuildHasher;

    use super::collisions::{CAPACITY, colliding_ids, execution};
    use super::*;

    #[test]
    fn the_scope_and_the_key_are_fixed_size_copy_values() {
        const fn copy<T: Copy>() {}
        copy::<Scope>();
        copy::<Key>();
        assert_eq!(size_of::<Scope>(), 66);
        assert_eq!(size_of::<Key>(), 131);
    }

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_unix_millis(seconds.saturating_mul(1_000))
    }

    fn record(ledger: &mut ExecutionLedger, execution: Execution, now: Timestamp) {
        let Ok(Admission::New(new)) = ledger.admit(execution, now) else {
            panic!("a new execution");
        };
        new.ledger.insert(new.execution);
    }

    #[test]
    fn a_full_ledger_of_colliding_ids_behaves_as_any_other() {
        let new = || ExecutionLedger::new(CAPACITY, Duration::from_secs(10)).unwrap();
        let (mut ledger, mut copy) = (new(), new());
        let ids = colliding_ids(2 * CAPACITY + 1);
        let table = ledger.entries.capacity();
        // Fill, age everything out and fill again, so dropped slots are reused too.
        for (round, ids) in ids.chunks_exact(CAPACITY).enumerate() {
            let now = at(i64::try_from(round).unwrap().saturating_mul(20));
            for id in ids {
                record(&mut ledger, execution(*id, now), now);
            }
            assert_eq!(ledger.len(), CAPACITY);
            let extra = execution(*ids.last().unwrap(), now);
            assert!(matches!(ledger.admit(extra, now), Ok(Admission::Duplicate)));
            let one_more = execution(ExecutionId::new("one-more").unwrap(), now);
            assert!(matches!(ledger.admit(one_more, now), Err(LedgerError::Full)));

            copy.copy_from(&ledger);
            assert_eq!(copy, ledger);
            assert!(ids.iter().all(|id| {
                let held = execution(*id, now);
                copy.get(&held.scope, id) == Some(&held)
            }));
        }
        assert_eq!(ledger.entries.capacity(), table, "the table never grew");
    }

    /// `colliding_ids` hashes with this seed, so this also keeps its ids colliding.
    #[test]
    fn every_ledger_hashes_a_key_the_same_way() {
        let ledger = ExecutionLedger::new(1, Duration::from_secs(1)).unwrap();
        let key = (super::collisions::scope(), ExecutionId::new("exec-1").unwrap());
        assert_eq!(
            ledger.entries.hasher().hash_one(key),
            BuildHasherDefault::<DefaultHasher>::default().hash_one(key)
        );
    }
}
