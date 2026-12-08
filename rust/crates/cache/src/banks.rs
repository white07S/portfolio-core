use crate::Read;

/// A state owner supplies bounded storage and deterministic restoration.
///
/// Implementors may compose engine partitions or own a single partition. This is a behavioral
/// contract, not a memory-safety contract: the type system cannot prove allocation freedom.
pub trait State: Sized {
    /// Required capacities and immutable startup definitions, shared by both constructions.
    type Config: ?Sized;
    /// A startup validation or reservation failure, chosen by the state owner.
    type Error;

    /// Validate capacities with checked memory-size arithmetic and fallibly reserve all storage.
    /// Each successful call must produce independent state with the same bounds for this config.
    /// No mutable storage may be shared between banks, including through interior mutability.
    /// Capacity growth and eviction to make room are forbidden after construction.
    fn try_new(config: &Self::Config) -> Result<Self, Self::Error>;

    /// Replace all decision state with `source`, preserving this instance's reserved storage.
    ///
    /// Both instances were built from the same config. Copy every logical value, including
    /// counters and unused/removed entries, without allocating, deallocating or failing, even
    /// at full capacity. Work must be bounded by the configured capacities. Do not use ordinary
    /// `Clone` for heap-backed storage unless its allocation behavior satisfies this contract.
    fn copy_from(&mut self, source: &Self);
}

/// Committed and working state, held exclusively by the kernel that composes partitions.
///
/// Never pass this owner to an engine. Engines receive only [`Read`] and [`crate::Write`]
/// handles for their permitted partitions. These methods do not perform durable I/O; the
/// owner must wait for durable commit before calling [`Self::commit`].
pub struct Banks<S> {
    committed: S,
    working: S,
}

impl<S: State> Banks<S> {
    /// Construct both banks before returning, propagating either reservation's error.
    /// If the second construction fails, the first is dropped. Initial working state is an
    /// exact copy of committed state. The caller budgets both banks and its other buffers.
    pub fn try_new(config: &S::Config) -> Result<Self, S::Error> {
        let committed = S::try_new(config)?;
        let mut working = S::try_new(config)?;
        working.copy_from(&committed);
        Ok(Self { committed, working })
    }

    /// Observe committed state for this call only. References and handles cannot escape.
    pub fn read<R>(&self, read: impl FnOnce(Read<'_, S>) -> R) -> R {
        read(Read::new(&self.committed))
    }

    /// Let the kernel split working state into disjoint partition handles for one engine call.
    ///
    /// This closure is the kernel's composition boundary, not an engine callback. Only it sees
    /// the composed state; pass each engine its partition's `Write` and other partitions' `Read`.
    /// References cannot escape. Multiple calls in a turn see earlier working changes.
    pub fn with_working<R>(&mut self, split: impl FnOnce(&mut S) -> R) -> R {
        split(&mut self.working)
    }

    /// Reset before a turn, or discard every working change after a failed turn.
    /// Restores the complete state, including engine and strategy partitions and counters.
    pub fn reset(&mut self) {
        self.working.copy_from(&self.committed);
    }

    /// Install the working state after durable commit, without copying or allocating.
    /// The old committed bank becomes scratch storage; call `reset` before the next turn.
    pub fn commit(&mut self) {
        std::mem::swap(&mut self.committed, &mut self.working);
    }
}
