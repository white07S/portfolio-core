/// A borrowed read view of one partition. It has no mutation or bank-management operations.
/// Partition types must not expose interior mutation through shared references.
pub struct Read<'a, S: ?Sized> {
    state: &'a S,
}

impl<'a, S: ?Sized> Read<'a, S> {
    /// Wrap a shared partition borrow at the kernel's composition boundary.
    #[must_use]
    pub fn new(state: &'a S) -> Self {
        Self { state }
    }

    #[must_use]
    pub fn get(&self) -> &S {
        self.state
    }
}

/// The sole mutable borrow of one engine's partition; cannot be cloned or copied.
/// Does not reveal the backing bank, sibling partitions, reset or commit operations.
pub struct Write<'a, S: ?Sized> {
    state: &'a mut S,
}

impl<'a, S: ?Sized> Write<'a, S> {
    /// Wrap an exclusive partition borrow at the kernel's composition boundary.
    #[must_use]
    pub fn new(state: &'a mut S) -> Self {
        Self { state }
    }

    /// Borrow the partition read-only, suspending mutation while this view is used.
    #[must_use]
    pub fn read(&self) -> Read<'_, S> {
        Read::new(self.state)
    }

    /// Mutate only this handle's partition.
    pub fn get_mut(&mut self) -> &mut S {
        self.state
    }
}
