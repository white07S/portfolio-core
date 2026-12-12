//! The reconcile and release-hold commands an operator gave and controls took, each remembered
//! until its expiry, so that the same command delivered again while it is valid is not carried out
//! again.

use clock::Timestamp;
use ids::CommandId;
use orders::Scope;
use risk_engine::RiskScope;

/// What a remembered command asked for. Two commands of one id are the same only if these and the
/// expiry are equal. A release names its hold as the node's journal names it, which controls does not read:
/// `source` and `reason` are the caller's stable numbers for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandContent {
    Reconcile {
        scope: Scope,
    },
    ReleaseHold {
        source: u8,
        scope: RiskScope,
        reason: ReasonNumber,
    },
}

/// A reason of a hold as two numbers: its kind, and what the kind carries (a fault's code, a
/// finding's control and number, a breach's rule), zero for a kind that carries nothing. Equal
/// reasons give equal numbers and different reasons different ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasonNumber {
    pub kind: u8,
    pub detail: u64,
}

/// A command taken, until `expires_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakenCommand {
    pub id: CommandId,
    pub content: CommandContent,
    pub expires_at: Timestamp,
}

/// What the memory made of a command's id and content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAdmission {
    /// New: now remembered, and to be carried out.
    Taken,
    /// Taken before with this content and this expiry: nothing changes.
    Duplicate,
    /// Taken before, and not yet expired, with another content or another expiry.
    Conflict,
    /// Its expiry is further ahead than the longest lifetime allows: not remembered.
    TooLong,
    /// New, and the memory has no room for it.
    Full,
}

/// The commands in force, in a table made at construction.
#[derive(Debug)]
pub(crate) struct CommandBook {
    pub(crate) slots: Vec<Option<TakenCommand>>,
}

impl CommandBook {
    pub(crate) fn with_slots(capacity: usize) -> Option<Self> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(capacity).ok()?;
        slots.resize(capacity, None);
        Some(Self { slots })
    }

    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.slots.clone_from(&source.slots);
    }

    /// Forgets what has expired at `now`, then judges the command by its id, content and expiry.
    pub(crate) fn admit(
        &mut self,
        id: CommandId,
        content: CommandContent,
        expires_at: Timestamp,
        now: Timestamp,
    ) -> CommandAdmission {
        for slot in &mut self.slots {
            if slot.is_some_and(|taken| taken.expires_at <= now) {
                *slot = None;
            }
        }
        if let Some(taken) = self.slots.iter().flatten().find(|taken| taken.id == id) {
            return if taken.content == content && taken.expires_at == expires_at {
                CommandAdmission::Duplicate
            } else {
                CommandAdmission::Conflict
            };
        }
        match self.slots.iter_mut().find(|slot| slot.is_none()) {
            Some(slot) => {
                *slot = Some(TakenCommand {
                    id,
                    content,
                    expires_at,
                });
                CommandAdmission::Taken
            }
            None => CommandAdmission::Full,
        }
    }
}
