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

/// A hold in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hold {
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

/// The table of ordinary holds is full. The caller faults the turn: a hold is never dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the hold table is full")]
pub struct HoldsFull;

pub(crate) const STARTUP: usize = 0;
pub(crate) const FAULT: usize = 1;
const RESERVED: usize = 2;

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
    /// Bumped by every restrictive change. A clearance is stale if a covering hold has a later
    /// epoch than the one it was given under.
    epoch: u64,
}

impl Holds {
    pub(crate) fn with_slots(ordinary: usize) -> Option<Self> {
        let total = ordinary.checked_add(RESERVED)?;
        let mut slots = Vec::new();
        slots.try_reserve_exact(total).ok()?;
        slots.resize(total, None);
        Some(Self { slots, epoch: 0 })
    }

    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.slots.copy_from_slice(&source.slots);
        self.epoch = source.epoch;
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Hold> {
        self.slots.iter().flatten()
    }

    pub(crate) fn find(&self, key: HoldKey) -> Option<&Hold> {
        self.iter().find(|hold| hold.key == key)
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

    /// Whether a hold covering `owner` was placed or made stricter after `epoch`.
    pub(crate) fn restricted_since(&self, owner: &Owner, epoch: u64) -> bool {
        self.iter()
            .any(|hold| owner.is_in(hold.key.scope) && hold.epoch > epoch)
    }

    /// Places `request` in an ordinary slot, or merges it into the hold with its key: the
    /// stricter restriction and release rule win, and the occurrence is counted.
    pub(crate) fn place(&mut self, request: HoldRequest, now: Timestamp) -> Result<HoldChange, HoldsFull> {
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
                .ok_or(HoldsFull)?,
        };
        Ok(self.write(at, request, now))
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
        let hold = Hold {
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

    /// Frees the hold with `key`, if there is one.
    pub(crate) fn remove(&mut self, key: HoldKey) -> Option<HoldChange> {
        let at = self
            .slots
            .iter()
            .position(|slot| slot.is_some_and(|hold| hold.key == key))?;
        let hold = self.slots.get_mut(at)?.take()?;
        Some(HoldChange {
            hold,
            kind: ChangeKind::Released,
            state: self.state_at(hold.key.scope),
        })
    }
}
