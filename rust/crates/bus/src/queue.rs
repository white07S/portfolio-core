/// A first-in, first-out queue for the messages of one turn.
///
/// The capacity bounds how many messages can be appended between two calls of [`Queue::clear`],
/// not how many wait at once: taking a message out frees no room. Handlers that keep answering
/// each other therefore reach [`QueueFull`] instead of running for ever.
///
/// The storage is an array with a read cursor and a write cursor. It is allocated by
/// [`Queue::new`]; no other method allocates or releases it.
#[derive(Debug)]
pub struct Queue<M> {
    /// One slot per message of capacity; those from `read` up to `write` are waiting.
    slots: Vec<Option<M>>,
    read: usize,
    write: usize,
}

impl<M> Queue<M> {
    /// Reserve room for `capacity` messages.
    ///
    /// # Errors
    ///
    /// [`InvalidCapacity`] if `capacity` is zero or its memory cannot be reserved.
    pub fn new(capacity: usize) -> Result<Self, InvalidCapacity> {
        if capacity == 0 {
            return Err(InvalidCapacity::Zero);
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| InvalidCapacity::TooLarge { capacity })?;
        slots.resize_with(capacity, || None);
        Ok(Self {
            slots,
            read: 0,
            write: 0,
        })
    }

    /// Append `message` behind every message that is already waiting.
    ///
    /// # Errors
    ///
    /// [`QueueFull`] once `capacity` messages have been appended since the last clear. The
    /// refused message is dropped and the waiting ones are unchanged; abandon the turn.
    pub fn push(&mut self, message: M) -> Result<(), QueueFull> {
        let full = QueueFull {
            capacity: self.slots.len(),
        };
        let slot = self.slots.get_mut(self.write).ok_or(full)?;
        self.write = self.write.checked_add(1).ok_or(full)?;
        *slot = Some(message);
        Ok(())
    }

    /// Take the oldest waiting message and its delivery index: its position, from zero, among
    /// the messages appended since the last clear.
    ///
    /// The message is moved out, so a handler can read it while it appends to this queue.
    pub fn pop(&mut self) -> Option<(usize, M)> {
        let index = self.read;
        // A slot at or past the write cursor is empty, so this also detects a drained queue.
        let message = self.slots.get_mut(index)?.take()?;
        self.read = index.checked_add(1)?;
        Some((index, message))
    }

    /// Drop any waiting messages and make the whole capacity available again.
    pub fn clear(&mut self) {
        for slot in self.slots.iter_mut().take(self.write).skip(self.read) {
            *slot = None;
        }
        self.read = 0;
        self.write = 0;
    }
}

/// A queue could not be built with the requested capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidCapacity {
    #[error("a queue needs a capacity of at least one message")]
    Zero,
    #[error("cannot reserve memory for {capacity} messages")]
    TooLarge { capacity: usize },
}

/// The queue has taken as many messages as its capacity since it was last cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the queue has taken its capacity of {capacity} messages")]
pub struct QueueFull {
    pub capacity: usize,
}
