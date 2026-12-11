use clock::Timestamp;
use risk_engine::{Owner, RiskScope, RuleId};

use crate::register::{ControlId, Register};
use crate::state::PlaceError;

/// How much a hold restricts. Ordered from the least to the most strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Restriction {
    ReduceOnly,
    Halt,
}

/// What trading is allowed, the strictest of the holds in force. Ordered from the least to the
/// most strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TradingState {
    Active,
    ReduceOnly,
    Halted,
}

impl From<Restriction> for TradingState {
    fn from(restriction: Restriction) -> Self {
        match restriction {
            Restriction::ReduceOnly => Self::ReduceOnly,
            Restriction::Halt => Self::Halted,
        }
    }
}

/// Who asked for a hold: a control, a limit, an operator, a strategy or the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Control(ControlId),
    Limit(RuleId),
    Operator,
    Strategy,
    Kernel,
}

/// Why. Fault and finding codes are the application's stable code numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Startup,
    Operator,
    Strategy,
    Shutdown,
    Fault(u16),
    Finding(u16),
    /// A mandatory control timer fired later than allowed.
    TimerLate,
    /// An operator's kill switch: a halt whose open orders are being cancelled.
    Kill,
    /// A fee's execution was not booked within its grace: a control's halt of one account,
    /// released only by [`crate::ControlsState::release_overdue_fees`].
    FeeOverdue,
    /// A limit is already broken, or a rule's value cannot be known, with no order to refuse. The
    /// source says whose limit it is. Released only by [`crate::ControlsState::release_breach`].
    Breach,
    /// The audit log is stopped, broken or too far behind: the holds control's node-wide halt,
    /// placed and released only by [`crate::ControlsState::audit_log`].
    AuditLog,
    /// The session with the node's venue was lost: the kernel's node-wide halt, released only by
    /// [`crate::ControlsState::release_interruption`].
    SessionLost,
    /// Inbound deliveries were lost: the kernel's node-wide halt, released only by
    /// [`crate::ControlsState::release_interruption`].
    IngressGap,
}

/// How a hold ends: its condition clears, or an authorised operator releases it. Ordered from
/// the weaker to the stronger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReleaseRule {
    Condition,
    Operator,
}

/// What makes a hold one hold: repeats of the same key update it. A key is read, never written
/// outside this crate: its source is whoever built the request, through an [`Emitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldKey {
    pub(crate) source: Source,
    pub(crate) scope: RiskScope,
    pub(crate) reason: Reason,
}

impl HoldKey {
    /// A key read back from a saved partition. It names a hold and grants nothing: a request
    /// still takes an [`Emitter`].
    #[must_use]
    pub fn new(source: Source, scope: RiskScope, reason: Reason) -> Self {
        Self {
            source,
            scope,
            reason,
        }
    }

    #[must_use]
    pub fn source(&self) -> Source {
        self.source
    }

    #[must_use]
    pub fn scope(&self) -> RiskScope {
        self.scope
    }

    #[must_use]
    pub fn reason(&self) -> Reason {
        self.reason
    }
}

/// A request for a hold. Only an [`Emitter`] builds one for a control, a limit or a strategy, so
/// its source is the emitter's and cannot be named by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldRequest {
    pub(crate) key: HoldKey,
    pub(crate) restriction: Restriction,
    pub(crate) release: ReleaseRule,
}

impl HoldRequest {
    #[must_use]
    pub fn key(&self) -> HoldKey {
        self.key
    }

    #[must_use]
    pub fn restriction(&self) -> Restriction {
        self.restriction
    }

    #[must_use]
    pub fn release(&self) -> ReleaseRule {
        self.release
    }
}

/// The right to ask for holds in the name of one control, one covered risk rule or the strategy,
/// and to record that control's runs and ask for the release of its holds. It is neither `Clone`
/// nor `Copy` and has no public constructor: [`Emitters`] holds exactly one per source, made when
/// the controls state is built, and gives each out once. A hold's source cannot be claimed by
/// anyone who was not handed its emitter.
#[derive(Debug, PartialEq, Eq)]
pub struct Emitter {
    source: Source,
    /// The partition identity of the configuration whose bundle this came from.
    partition: u64,
}

impl Emitter {
    fn new(source: Source, partition: u64) -> Self {
        Self { source, partition }
    }

    pub(crate) fn partition(&self) -> u64 {
        self.partition
    }

    #[must_use]
    pub fn source(&self) -> Source {
        self.source
    }

    /// A request for a hold in this emitter's name.
    #[must_use]
    pub fn request(
        &self,
        scope: RiskScope,
        reason: Reason,
        restriction: Restriction,
        release: ReleaseRule,
    ) -> HoldRequest {
        HoldRequest {
            key: HoldKey {
                source: self.source,
                scope,
                reason,
            },
            restriction,
            release,
        }
    }
}

/// Every emitter of one controls state: one per control of the register, one per risk rule it
/// covers and one for the strategy. The composition takes each out and gives it to the code that
/// owns that control or rule; a take returns the emitter at most once, so no one can ask again.
#[derive(Debug)]
pub struct Emitters {
    controls: Vec<(ControlId, Option<Emitter>)>,
    rules: Vec<(RuleId, Option<Emitter>)>,
    strategy: Option<Emitter>,
}

impl Emitters {
    pub(crate) fn of(register: &Register, partition: u64) -> Self {
        Self {
            controls: register
                .controls()
                .iter()
                .map(|control| {
                    let emitter = Emitter::new(Source::Control(control.id), partition);
                    (control.id, Some(emitter))
                })
                .collect(),
            rules: register
                .controls()
                .iter()
                .filter_map(|control| control.risk_rule)
                .map(|rule| (rule, Some(Emitter::new(Source::Limit(rule), partition))))
                .collect(),
            strategy: Some(Emitter::new(Source::Strategy, partition)),
        }
    }

    /// The emitter of the register's control `control`: none if there is no such control or it was
    /// taken already.
    pub fn take_control(&mut self, control: ControlId) -> Option<Emitter> {
        self.controls
            .iter_mut()
            .find(|(id, _)| *id == control)
            .and_then(|(_, emitter)| emitter.take())
    }

    /// The emitter of the covered risk rule `rule`: none if the register does not cover it or it
    /// was taken already.
    pub fn take_rule(&mut self, rule: RuleId) -> Option<Emitter> {
        self.rules
            .iter_mut()
            .find(|(id, _)| *id == rule)
            .and_then(|(_, emitter)| emitter.take())
    }

    /// The emitter for strategies' holds, which only an operator releases: none if taken already.
    pub fn take_strategy(&mut self) -> Option<Emitter> {
        self.strategy.take()
    }
}

/// The identity of one hold, from its placement until it is released. A repeat of its key updates
/// it and keeps the id; a new hold with the same key gets a new one, so a delayed release of the
/// first cannot remove the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HoldId(u64);

impl HoldId {
    /// An id read back from a saved partition.
    #[must_use]
    pub fn new(number: u64) -> Self {
        Self(number)
    }

    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

/// A hold in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hold {
    pub id: HoldId,
    pub key: HoldKey,
    pub restriction: Restriction,
    pub release: ReleaseRule,
    pub placed_at: Timestamp,
    pub updated_at: Timestamp,
    /// How many requests this hold has absorbed, the first included.
    pub occurrences: u64,
    /// The permission epoch of its last restrictive change.
    pub epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Placed,
    Updated,
    Released,
}

/// What a placement or release did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldChange {
    pub hold: Hold,
    pub kind: ChangeKind,
    /// The trading state at the hold's scope after the change.
    pub state: TradingState,
}

pub(crate) const STARTUP: usize = 0;
pub(crate) const FAULT: usize = 1;
pub(crate) const SESSION: usize = 2;
pub(crate) const GAP: usize = 3;
const RESERVED: usize = 4;

/// A hold that was released, kept so that a clearance given before it stays stale: the scope it
/// covered and the epoch of its last restrictive change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Released {
    pub scope: RiskScope,
    pub epoch: u64,
}

/// A snapshot that [`ControlsState::restore`](crate::ControlsState::restore) refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidSnapshot {
    #[error("the snapshot does not match the configured sizes")]
    Shape,
    #[error("a reserved slot holds a hold that does not belong there")]
    ReservedSlot,
    #[error("a hold id or epoch is beyond the counters of the snapshot")]
    Counters,
    #[error("two holds share an id or a key")]
    Duplicate,
}

/// A hold id or the permission epoch cannot go up without repeating a value, so nothing more can
/// be placed. Nothing changes. It takes 2^64 restrictive changes to reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the hold id or permission epoch counter cannot advance")]
pub struct CountersExhausted;

/// Everything in the table of holds, as plain data for a durable snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HoldsSnapshot {
    /// The startup, fault, lost session and ingress gap slots, then the ordinary slots.
    pub slots: Vec<Option<Hold>>,
    /// Beside each slot: the hold last released from it.
    pub released: Vec<Option<Released>>,
    pub epoch: u64,
    /// Every clearance given at an earlier epoch is stale: releases older than this were dropped.
    pub floor: u64,
    pub next_id: u64,
}

/// Whether a hold at `hold` restricts what is at `subject`: the node covers everything, any other
/// scope only itself.
fn covers(hold: RiskScope, subject: RiskScope) -> bool {
    hold == RiskScope::Node || hold == subject
}

/// The holds in force. The reserved slots, for the kernel's startup, fault, lost session and
/// ingress gap holds, are apart from the room for ordinary holds, so none can be crowded out.
#[derive(Debug)]
pub(crate) struct Holds {
    slots: Vec<Option<Hold>>,
    /// Beside each slot, the hold last released from it. A release is not permission to reuse an
    /// earlier clearance: the restriction that was in force still makes it stale.
    released: Vec<Option<Released>>,
    /// Bumped by every restrictive change. A clearance is stale if a covering hold, in force or
    /// released, has a later epoch than the one it was given under.
    epoch: u64,
    /// When a slot is reused its released hold is forgotten, and this rises to its epoch so that
    /// every older clearance is stale without a record per release.
    floor: u64,
    next_id: u64,
}

impl Holds {
    pub(crate) fn with_slots(ordinary: usize) -> Option<Self> {
        let total = ordinary.checked_add(RESERVED)?;
        let mut slots = Vec::new();
        slots.try_reserve_exact(total).ok()?;
        slots.resize(total, None);
        let mut released = Vec::new();
        released.try_reserve_exact(total).ok()?;
        released.resize(total, None);
        Some(Self {
            slots,
            released,
            epoch: 0,
            floor: 0,
            next_id: 0,
        })
    }

    /// Whether a hold at `scope` or the node was placed or made stricter after `epoch`, or the
    /// record of releases that old is gone.
    pub(crate) fn scope_restricted_since(&self, scope: RiskScope, epoch: u64) -> bool {
        epoch < self.floor
            || self
                .iter()
                .any(|hold| hold.epoch > epoch && covers(hold.key.scope, scope))
            || self
                .released
                .iter()
                .flatten()
                .any(|released| released.epoch > epoch && covers(released.scope, scope))
    }

    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.slots.copy_from_slice(&source.slots);
        self.released.copy_from_slice(&source.released);
        self.epoch = source.epoch;
        self.floor = source.floor;
        self.next_id = source.next_id;
    }

    pub(crate) fn snapshot(&self) -> HoldsSnapshot {
        HoldsSnapshot {
            slots: self.slots.clone(),
            released: self.released.clone(),
            epoch: self.epoch,
            floor: self.floor,
            next_id: self.next_id,
        }
    }

    /// Writes the table into `out`, which was made from a table of the same size. Nothing is
    /// allocated.
    pub(crate) fn snapshot_into(&self, out: &mut HoldsSnapshot) {
        out.slots.clone_from(&self.slots);
        out.released.clone_from(&self.released);
        out.epoch = self.epoch;
        out.floor = self.floor;
        out.next_id = self.next_id;
    }

    /// Replaces the table with a snapshot of one of the same size, checking first that it could
    /// have been made by this table. Nothing is allocated; a refusal changes nothing.
    pub(crate) fn load(&mut self, snapshot: &HoldsSnapshot) -> Result<(), InvalidSnapshot> {
        if snapshot.slots.len() != self.slots.len() || snapshot.released.len() != self.released.len() {
            return Err(InvalidSnapshot::Shape);
        }
        if snapshot.floor > snapshot.epoch {
            return Err(InvalidSnapshot::Counters);
        }
        for (at, hold) in snapshot.slots.iter().enumerate() {
            let Some(hold) = hold else { continue };
            if hold.id.0 >= snapshot.next_id || hold.epoch > snapshot.epoch {
                return Err(InvalidSnapshot::Counters);
            }
            let kernel = hold.key.source == Source::Kernel;
            let fits = match at {
                STARTUP => kernel && hold.key.reason == Reason::Startup,
                FAULT => kernel && matches!(hold.key.reason, Reason::Fault(_)),
                SESSION => kernel && hold.key.reason == Reason::SessionLost,
                GAP => kernel && hold.key.reason == Reason::IngressGap,
                _ => {
                    !kernel
                        && !matches!(
                            hold.key.reason,
                            Reason::Startup | Reason::Fault(_) | Reason::SessionLost | Reason::IngressGap
                        )
                }
            };
            // Only a control halts an account for an overdue fee.
            let fits = fits
                && (hold.key.reason != Reason::FeeOverdue
                    || (matches!(hold.key.source, Source::Control(_))
                        && matches!(hold.key.scope, RiskScope::Account(_))
                        && hold.restriction == Restriction::Halt
                        && hold.release == ReleaseRule::Operator));
            // Only an operator kills.
            let fits = fits && (hold.key.reason != Reason::Kill || hold.key.source == Source::Operator);
            // A breach's hold is a limit's or a control's, and only an operator releases it.
            let fits = fits
                && (hold.key.reason != Reason::Breach
                    || (matches!(hold.key.source, Source::Control(_) | Source::Limit(_))
                        && hold.release == ReleaseRule::Operator));
            // The audit log's hold is a control's halt of the node, which its condition releases.
            let fits = fits
                && (hold.key.reason != Reason::AuditLog
                    || (matches!(hold.key.source, Source::Control(_))
                        && hold.key.scope == RiskScope::Node
                        && hold.restriction == Restriction::Halt
                        && hold.release == ReleaseRule::Condition));
            if !fits {
                return Err(InvalidSnapshot::ReservedSlot);
            }
            let twin = snapshot
                .slots
                .iter()
                .take(at)
                .flatten()
                .any(|other| other.id == hold.id || other.key == hold.key);
            if twin {
                return Err(InvalidSnapshot::Duplicate);
            }
        }
        if snapshot
            .released
            .iter()
            .flatten()
            .any(|gone| gone.epoch > snapshot.epoch)
        {
            return Err(InvalidSnapshot::Counters);
        }
        self.slots.copy_from_slice(&snapshot.slots);
        self.released.copy_from_slice(&snapshot.released);
        self.epoch = snapshot.epoch;
        self.floor = snapshot.floor;
        self.next_id = snapshot.next_id;
        Ok(())
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Hold> {
        self.slots.iter().flatten()
    }

    pub(crate) fn find(&self, id: HoldId) -> Option<&Hold> {
        self.iter().find(|hold| hold.id == id)
    }

    pub(crate) fn reserved(&self, slot: usize) -> Option<&Hold> {
        self.slots.get(slot).and_then(Option::as_ref)
    }

    /// The strictest hold covering `owner`: the first in slot order among equals.
    pub(crate) fn strictest(&self, owner: &Owner) -> Option<&Hold> {
        let mut best: Option<&Hold> = None;
        for hold in self.iter().filter(|hold| owner.is_in(hold.key.scope)) {
            if best.is_none_or(|held| hold.restriction > held.restriction) {
                best = Some(hold);
            }
        }
        best
    }

    pub(crate) fn state_at(&self, scope: RiskScope) -> TradingState {
        self.iter()
            .filter(|hold| covers(hold.key.scope, scope))
            .map(|hold| TradingState::from(hold.restriction))
            .max()
            .unwrap_or(TradingState::Active)
    }

    /// Whether a hold covering `owner`, in force or since released, was placed or made stricter
    /// after `epoch`.
    pub(crate) fn restricted_since(&self, owner: &Owner, epoch: u64) -> bool {
        self.floor > epoch
            || self
                .iter()
                .any(|hold| owner.is_in(hold.key.scope) && hold.epoch > epoch)
            || self
                .released
                .iter()
                .flatten()
                .any(|gone| owner.is_in(gone.scope) && gone.epoch > epoch)
    }

    /// Places `request` in an ordinary slot, or merges it into the hold with its key: the
    /// stricter restriction and release rule win, and the occurrence is counted.
    pub(crate) fn place(&mut self, request: HoldRequest, now: Timestamp) -> Result<HoldChange, PlaceError> {
        let existing = self
            .slots
            .iter()
            .position(|slot| slot.is_some_and(|hold| hold.key == request.key));
        let at = match existing {
            Some(at) => at,
            None => self
                .slots
                .iter()
                .skip(RESERVED)
                .position(Option::is_none)
                .and_then(|free| free.checked_add(RESERVED))
                .ok_or(PlaceError::Full)?,
        };
        Ok(self.write(at, request, now)?)
    }

    /// Places or merges into the reserved slot `slot`, which cannot be full.
    pub(crate) fn place_reserved(
        &mut self,
        slot: usize,
        request: HoldRequest,
        now: Timestamp,
    ) -> Result<HoldChange, CountersExhausted> {
        self.write(slot, request, now)
    }

    /// Writes the hold, or changes nothing: a hold id is never reused, and an epoch never repeats,
    /// so a counter that cannot go up refuses instead of saturating.
    fn write(
        &mut self,
        at: usize,
        request: HoldRequest,
        now: Timestamp,
    ) -> Result<HoldChange, CountersExhausted> {
        let previous = self.slots.get(at).copied().flatten();
        let stricter = previous.is_none_or(|hold| request.restriction > hold.restriction);
        let next_epoch = if stricter {
            self.epoch.checked_add(1).ok_or(CountersExhausted)?
        } else {
            self.epoch
        };
        let (id, next_id) = match previous {
            Some(hold) => (hold.id, self.next_id),
            None => (
                HoldId(self.next_id),
                self.next_id.checked_add(1).ok_or(CountersExhausted)?,
            ),
        };
        if previous.is_none()
            && let Some(gone) = self.released.get_mut(at).and_then(Option::take)
        {
            self.floor = self.floor.max(gone.epoch);
        }
        self.epoch = next_epoch;
        self.next_id = next_id;
        let hold = Hold {
            id,
            key: request.key,
            restriction: previous.map_or(request.restriction, |hold| {
                hold.restriction.max(request.restriction)
            }),
            release: previous.map_or(request.release, |hold| hold.release.max(request.release)),
            placed_at: previous.map_or(now, |hold| hold.placed_at),
            updated_at: now,
            occurrences: previous.map_or(1, |hold| hold.occurrences.saturating_add(1)),
            epoch: if stricter {
                next_epoch
            } else {
                previous.map_or(next_epoch, |hold| hold.epoch)
            },
        };
        if let Some(slot) = self.slots.get_mut(at) {
            *slot = Some(hold);
        }
        Ok(HoldChange {
            hold,
            kind: if previous.is_some() {
                ChangeKind::Updated
            } else {
                ChangeKind::Placed
            },
            state: self.state_at(hold.key.scope),
        })
    }

    /// Frees the hold with `id`, if there is one, remembering what it restricted.
    pub(crate) fn remove(&mut self, id: HoldId) -> Option<HoldChange> {
        let at = self
            .slots
            .iter()
            .position(|slot| slot.is_some_and(|hold| hold.id == id))?;
        let hold = self.slots.get_mut(at)?.take()?;
        if let Some(slot) = self.released.get_mut(at) {
            *slot = Some(Released {
                scope: hold.key.scope,
                epoch: hold.epoch,
            });
        }
        Some(HoldChange {
            hold,
            kind: ChangeKind::Released,
            state: self.state_at(hold.key.scope),
        })
    }
}
