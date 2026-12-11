use ids::InstrumentId;

use crate::{InstrumentSpec, TickTable};

/// An identity and its venue rules, supplied at startup.
///
/// The spec checks its fixed tick, lot, sign and notional floor. The tick table describes
/// a tiered nonnegative price grid and is queried separately; it does not override the spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instrument {
    pub id: InstrumentId,
    pub spec: InstrumentSpec,
    pub tick_table: TickTable,
}

/// Two entries in the startup set have the same identity, even if their rules agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("duplicate instrument id: {id}")]
pub struct DuplicateInstrument {
    pub id: InstrumentId,
}

/// The instruments loaded at startup, with unique identities and no mutation API.
/// Construction may allocate; lookup borrows an entry and never allocates.
#[derive(Debug)]
pub struct InstrumentSet {
    entries: Box<[Instrument]>,
}

impl InstrumentSet {
    /// Sorts the supplied entries by id and refuses duplicates before making the set available.
    /// An empty set is valid. There is no insertion, removal or replacement during a run.
    pub fn new(mut entries: Vec<Instrument>) -> Result<Self, DuplicateInstrument> {
        entries.sort_unstable_by_key(|instrument| instrument.id);
        for pair in entries.windows(2) {
            if let [left, right] = pair
                && left.id == right.id
            {
                return Err(DuplicateInstrument { id: left.id });
            }
        }
        Ok(Self {
            entries: entries.into_boxed_slice(),
        })
    }

    /// Finds an instrument in logarithmic time without cloning its rules or allocating.
    /// An unknown id returns `None`.
    #[must_use]
    pub fn get(&self, id: &InstrumentId) -> Option<&Instrument> {
        self.entries
            .binary_search_by_key(id, |instrument| instrument.id)
            .ok()
            .and_then(|index| self.entries.get(index))
    }

    /// The entries in id order.
    pub fn iter(&self) -> impl Iterator<Item = &Instrument> {
        self.entries.iter()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
