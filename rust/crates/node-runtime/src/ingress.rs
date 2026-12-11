//! What waits for a turn: a bounded queue of external inputs and two reserved slots.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::task::{Context, Poll};

use journal::SourceKey;
use node::{Input, LifecycleInput, MAX_ENVELOPE_BYTES, SourceTag};

/// An input from outside the node: market data, a venue fact, an operator command, an
/// approval, or a fee or cash movement. Timers and lifecycle inputs are the node's and the runner's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct External {
    pub(crate) source: SourceTag,
    pub(crate) source_key: Option<SourceKey>,
    pub(crate) input: Input,
}

const _: () = assert!(size_of::<External>() <= MAX_ENVELOPE_BYTES);

impl External {
    /// `source_key` is the delivery's identity at its source, if it has one. Returns `None` for
    /// a timer or lifecycle input.
    #[must_use]
    pub fn new(source: SourceTag, source_key: Option<SourceKey>, input: Input) -> Option<Self> {
        match input {
            Input::Market(_)
            | Input::Venue(_)
            | Input::Operator(_)
            | Input::Approval(_)
            | Input::Accounting(_) => Some(Self {
                source,
                source_key,
                input,
            }),
            Input::Timer(_) | Input::Lifecycle(_) => None,
        }
    }

    /// The tag it arrives under.
    #[must_use]
    pub fn source(&self) -> SourceTag {
        self.source
    }

    #[must_use]
    pub fn input(&self) -> &Input {
        &self.input
    }
}

/// The adapters. For each method, return [`Poll::Pending`] when there is nothing, after arranging
/// for the waker to be woken.
pub trait Arrivals {
    /// The next external input. The runner asks only while it is live and its queue has room, so
    /// what it does not ask for waits with you, unacknowledged.
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External>;

    /// A source that cannot pause lost deliveries. Asked even when the queue is full, and before
    /// `Start` is committed; not once the runner is stopping or stopped.
    fn poll_gap(&mut self, context: &mut Context<'_>) -> Poll<SourceTag>;

    /// Whether a source behind these arrivals has ended for good, which no gap alone says. Report
    /// the gap too: this is read each time [`Arrivals::poll_gap`] is asked. From the first `true`
    /// the runner keeps [`crate::Runner::sending_blocked`] set for as long as it lives.
    fn source_ended(&self) -> bool {
        false
    }
}

/// Why [`crate::Runner::request`] did not take an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error("a lifecycle input is already waiting")]
    SlotTaken,
    /// `Start`, `Stop`, `IngressGap` and `DeliveryCheck` are made by the runner itself.
    #[error("only the runner makes this input")]
    RunnersOwn,
}

#[derive(Debug)]
pub(crate) struct Ingress {
    queue: VecDeque<External>,
    capacity: usize,
    gap: Option<SourceTag>,
    /// A source has ended for good. Never cleared.
    source_ended: bool,
    lifecycle: Option<LifecycleInput>,
}

impl Ingress {
    /// `None` if the memory cannot be reserved.
    pub(crate) fn try_new(capacity: NonZeroUsize) -> Option<Self> {
        let mut queue = VecDeque::new();
        queue.try_reserve_exact(capacity.get()).ok()?;
        Some(Self {
            queue,
            capacity: capacity.get(),
            gap: None,
            source_ended: false,
            lifecycle: None,
        })
    }

    pub(crate) fn request(&mut self, input: LifecycleInput) -> Result<(), RequestError> {
        match input {
            // A delivery check says that nothing was sent, which only the dispatcher knows.
            LifecycleInput::Start
            | LifecycleInput::Stop
            | LifecycleInput::IngressGap { .. }
            | LifecycleInput::DeliveryCheck { .. } => {
                return Err(RequestError::RunnersOwn);
            }
            LifecycleInput::InputFault { .. }
            | LifecycleInput::DeliveryFailed { .. }
            | LifecycleInput::ReportContinue { .. }
            | LifecycleInput::SweepContinue => {}
        }
        if self.lifecycle.is_some() {
            return Err(RequestError::SlotTaken);
        }
        self.lifecycle = Some(input);
        Ok(())
    }

    /// Take one reported gap.
    pub(crate) fn pull_gap(&mut self, arrivals: &mut impl Arrivals, context: &mut Context<'_>) {
        // Gaps coalesce: one is enough to tell the node that something was lost.
        if let Poll::Ready(source) = arrivals.poll_gap(context) {
            self.gap.get_or_insert(source);
        }
        self.source_ended |= arrivals.source_ended();
    }

    pub(crate) fn source_ended(&self) -> bool {
        self.source_ended
    }

    /// Take external inputs while the queue has room.
    pub(crate) fn pull_inputs(&mut self, arrivals: &mut impl Arrivals, context: &mut Context<'_>) {
        while self.queue.len() < self.capacity {
            let Poll::Ready(external) = arrivals.poll_input(context) else {
                return;
            };
            self.queue.push_back(external);
        }
    }

    pub(crate) fn has_request(&self) -> bool {
        self.lifecycle.is_some()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.gap.is_none() && self.lifecycle.is_none()
    }

    pub(crate) fn has_external(&self) -> bool {
        !self.queue.is_empty()
    }

    pub(crate) fn has_gap(&self) -> bool {
        self.gap.is_some()
    }

    /// The reserved work that goes before any timer or external input: a gap, then lifecycle.
    pub(crate) fn take_reserved(&mut self) -> Option<(Option<SourceTag>, LifecycleInput)> {
        match self.gap.take() {
            Some(source) => Some((Some(source), LifecycleInput::IngressGap { source })),
            None => self.lifecycle.take().map(|input| (None, input)),
        }
    }

    pub(crate) fn take_gap(&mut self) -> Option<SourceTag> {
        self.gap.take()
    }

    pub(crate) fn take_external(&mut self) -> Option<External> {
        self.queue.pop_front()
    }
}
