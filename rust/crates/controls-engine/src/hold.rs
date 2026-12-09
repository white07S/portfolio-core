use clock::Timestamp;
use risk_engine::{Owner, RiskScope, RuleId};

use crate::register::ControlId;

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
}

/// How a hold ends: its condition clears, or an authorised operator releases it. Ordered from
/// the weaker to the stronger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReleaseRule {
    Condition,
    Operator,
}

/// What makes a hold one hold: repeats of the same key update it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldKey {
    pub source: Source,
    pub scope: RiskScope,
    pub reason: Reason,
}

/// A request for a hold. Only controls turns it into one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldRequest {
    pub key: HoldKey,
    pub restriction: Restriction,
    pub release: ReleaseRule,
}

/// The identity of one hold, from its placement until it is released. A repeat of its key updates
/// it and keeps the id; a new hold with the same key gets a new one, so a delayed release of the
/// first cannot remove the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HoldId(u64);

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
const RESERVED: usize = 2;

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

/// Everything in the table of holds, as plain data for a durable snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldsSnapshot {
    /// The startup slot, the fault slot, then the ordinary slots.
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

/// The holds in force. The two reserved slots, for the startup hold and the kernel's fault hold,
/// are apart from the room for ordinary holds, so neither can be crowded out.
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

    /// Rebuilds the table with `ordinary` ordinary slots from a snapshot, checking that it could
    /// have been made by this table.
    pub(crate) fn restore(ordinary: usize, snapshot: &HoldsSnapshot) -> Result<Self, InvalidSnapshot> {
        let mut table = Self::with_slots(ordinary).ok_or(InvalidSnapshot::Shape)?;
        if snapshot.slots.len() != table.slots.len() || snapshot.released.len() != table.released.len() {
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
                _ => !kernel && !matches!(hold.key.reason, Reason::Startup | Reason::Fault(_)),
            };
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
        table.slots.clone_from(&snapshot.slots);
        table.released.clone_from(&snapshot.released);
        table.epoch = snapshot.epoch;
        table.floor = snapshot.floor;
        table.next_id = snapshot.next_id;
        Ok(table)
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
    pub(crate) fn place(&mut self, request: HoldRequest, now: Timestamp) -> Option<HoldChange> {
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
                .and_then(|free| free.checked_add(RESERVED))?,
        };
        Some(self.write(at, request, now))
    }

    /// Places or merges into the reserved slot `slot`, which cannot be full.
    pub(crate) fn place_reserved(&mut self, slot: usize, request: HoldRequest, now: Timestamp) -> HoldChange {
        self.write(slot, request, now)
    }

    fn write(&mut self, at: usize, request: HoldRequest, now: Timestamp) -> HoldChange {
        let previous = self.slots.get(at).copied().flatten();
        let stricter = previous.is_none_or(|hold| request.restriction > hold.restriction);
        let epoch = if stricter {
            self.epoch = self.epoch.saturating_add(1);
            self.epoch
        } else {
            previous.map_or(self.epoch, |hold| hold.epoch)
        };
        let id = match previous {
            Some(hold) => hold.id,
            None => {
                if let Some(gone) = self.released.get_mut(at).and_then(Option::take) {
                    self.floor = self.floor.max(gone.epoch);
                }
                let id = HoldId(self.next_id);
                self.next_id = self.next_id.saturating_add(1);
                id
            }
        };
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
            epoch,
        };
        if let Some(slot) = self.slots.get_mut(at) {
            *slot = Some(hold);
        }
        HoldChange {
            hold,
            kind: if previous.is_some() {
                ChangeKind::Updated
            } else {
                ChangeKind::Placed
            },
            state: self.state_at(hold.key.scope),
        }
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
