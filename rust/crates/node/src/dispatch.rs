//! The dispatch guard: the last read-only check before a committed command is sent.

use clock::Timestamp;
use ids::CommandId;

use crate::{Code, Durable, Views};

/// What a [`DispatchGuard`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    Eligible,
    /// Do not send. The command goes back to the node for a new disposition.
    NeedsDisposition {
        code: Code,
        command_id: CommandId,
    },
}

/// Asked immediately before a committed command is sent. It reads only: it can hold a command
/// back, never authorise a new one, repair its clearance or state a business fact.
pub trait DispatchGuard<N: Durable> {
    /// `command` is the committed record, `views` the committed state and `now` the send time.
    ///
    /// `stop_latch` is true while nothing that adds exposure may be sent, for example while a
    /// reported gap waits for its turn. Hold back a place or modify then; a cancel may still go.
    fn check(
        &self,
        command: &N::CommandData,
        views: Views<'_, N>,
        now: Timestamp,
        stop_latch: bool,
    ) -> Eligibility;
}
