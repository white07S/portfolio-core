use std::collections::VecDeque;

/// A first-in, first-out queue for the messages of one turn.
///
/// The capacity bounds how many messages can be appended between two calls of [`Queue::clear`],
/// not how many wait at once: taking a message out frees no room. Handlers that keep answering
/// each other therefore reach [`QueueFull`] instead of running for ever.
///
/// All memory is reserved by [`Queue::new`]; no other method allocates or releases it.
#[derive(Debug)]
pub struct Queue<M> {
    waiting: VecDeque<M>,
    capacity: usize,
    appended: usize,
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
        let mut waiting = VecDeque::new();
        waiting
            .try_reserve_exact(capacity)
            .map_err(|_| InvalidCapacity::TooLarge { capacity })?;
        Ok(Self {
            waiting,
            capacity,
            appended: 0,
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
            capacity: self.capacity,
        };
        if self.appended >= self.capacity {
            return Err(full);
        }
        self.appended = self.appended.checked_add(1).ok_or(full)?;
        self.waiting.push_back(message);
        Ok(())
    }

    /// Take the oldest waiting message and its delivery index: its position, from zero, among
    /// the messages appended since the last clear.
    ///
    /// The message is moved out, so a handler can read it while it appends to this queue.
    pub fn pop(&mut self) -> Option<(usize, M)> {
        let index = self.appended.checked_sub(self.waiting.len())?;
        self.waiting.pop_front().map(|message| (index, message))
    }

    /// Drop any waiting messages and make the whole capacity available again.
    pub fn clear(&mut self) {
        self.waiting.clear();
        self.appended = 0;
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
