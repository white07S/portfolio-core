/// One consumer of messages, identified by its place in the delivery order: lower places
/// receive a message first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Subscriber(u8);

impl Subscriber {
    /// How many places there are, numbered from zero.
    pub const LIMIT: u8 = 64;

    /// The subscriber at `place`, or `None` if `place` is not below [`Subscriber::LIMIT`].
    #[must_use]
    pub const fn new(place: u8) -> Option<Self> {
        if place < Self::LIMIT {
            Some(Self(place))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn place(self) -> u8 {
        self.0
    }
}

/// The subscribers of one message tag. Iterating yields them in delivery order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubscriberSet(u64);

impl IntoIterator for SubscriberSet {
    type Item = Subscriber;
    type IntoIter = Subscribers;

    fn into_iter(self) -> Subscribers {
        Subscribers(self.0)
    }
}

/// Iterator over a [`SubscriberSet`], lowest place first.
#[derive(Debug, Clone)]
pub struct Subscribers(u64);

impl Iterator for Subscribers {
    type Item = Subscriber;

    fn next(&mut self) -> Option<Subscriber> {
        if self.0 == 0 {
            return None;
        }
        let place = u8::try_from(self.0.trailing_zeros()).ok()?;
        // Clears the lowest set bit.
        self.0 &= self.0.wrapping_sub(1);
        Subscriber::new(place)
    }
}

/// Collects subscriptions at start-up for message tags `0..TAGS`.
#[derive(Debug)]
pub struct SubscriptionsBuilder<const TAGS: usize> {
    sets: [SubscriberSet; TAGS],
}

impl<const TAGS: usize> SubscriptionsBuilder<TAGS> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sets: [SubscriberSet::default(); TAGS],
        }
    }

    /// Deliver messages with `tag` to `subscriber`. The order of these calls does not matter,
    /// and repeating one changes nothing.
    ///
    /// # Errors
    ///
    /// [`UnknownTag`] if `tag` is not below `TAGS`.
    pub fn subscribe(&mut self, tag: usize, subscriber: Subscriber) -> Result<(), UnknownTag> {
        let set = self.sets.get_mut(tag).ok_or(UnknownTag { tag })?;
        set.0 |= 1_u64.wrapping_shl(u32::from(subscriber.place()));
        Ok(())
    }

    /// Finish registration. The result cannot be changed.
    #[must_use]
    pub fn freeze(self) -> Subscriptions<TAGS> {
        Subscriptions { sets: self.sets }
    }
}

impl<const TAGS: usize> Default for SubscriptionsBuilder<TAGS> {
    fn default() -> Self {
        Self::new()
    }
}

/// Who receives each of the message tags `0..TAGS`, fixed when it was built.
#[derive(Debug)]
pub struct Subscriptions<const TAGS: usize> {
    sets: [SubscriberSet; TAGS],
}

impl<const TAGS: usize> Subscriptions<TAGS> {
    /// The subscribers of `tag`; empty if nobody subscribed to it.
    ///
    /// # Errors
    ///
    /// [`UnknownTag`] if `tag` is not below `TAGS`.
    pub fn subscribers(&self, tag: usize) -> Result<SubscriberSet, UnknownTag> {
        self.sets.get(tag).copied().ok_or(UnknownTag { tag })
    }
}

/// A message tag outside the range the subscriptions were declared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown message tag {tag}")]
pub struct UnknownTag {
    pub tag: usize,
}
