//! The faults a simulated venue makes on purpose. There is no randomness: a [`Script`] is a
//! list of `(match, action)` pairs, evaluated in command order, so a failing test names the
//! command that triggered it.

use std::time::Duration;

use contracts::{ClientOrderId, RejectCode};
use money::Quantity;

use orders::Command;

/// Which command an entry is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// The `n`th command the venue takes, counted from 1, whatever it is.
    Command(u64),
    /// The `n`th place command the venue takes, counted from 1, whatever came between.
    Place(u64),
    /// The first command for this order, whatever it is.
    Order(ClientOrderId),
}

/// What the venue does instead of behaving. Each entry fires once, on the first command it
/// matches; a command triggers at most one entry, the earliest in the script.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// The command is refused at delivery with `code`, and nothing is taken.
    Reject(RejectCode),
    /// The command is answered [`orders::CommandOutcome::Unknown`]. When `applied` it took
    /// effect as usual, otherwise it did not; either way the venue records the truth for a later
    /// query ([`crate::SimVenue::applied`]).
    Unknown { applied: bool },
    /// The command is answered [`orders::CommandOutcome::Unknown`] and is still on its way: it
    /// reaches the venue this much later and takes effect as it would then. Until then the venue
    /// has not seen it, so a query answers "not found" and a report does not list it.
    Late(Duration),
    /// The reports this command causes become visible this much later than they happen, so
    /// facts that come after it can overtake them.
    Delay(Duration),
    /// The order's fills are split into these sizes, in order. A fill smaller than the sizes
    /// left is cut short and the rest carries over; a larger one ends with one fill of what
    /// remains. Applies to the order the command names.
    PartialFills(Vec<Quantity>),
    /// The order's next execution is reported again, identical, this much later.
    Duplicate(Duration),
    /// The order's next execution is reported again, this much later, under the same execution
    /// id but for one lot more.
    Conflict(Duration),
    /// The order's next execution is reported this much after its fee, which is visible
    /// first. The lead must be above zero.
    FeeBeforeFill(Duration),
    /// The connection drops after the command is taken and returns this much later. Facts that
    /// would become visible in between are lost; the venue keeps them ([`crate::SimVenue::lost`]).
    Disconnect(Duration),
    /// For a cancel of a working order: the order fills in full, at its limit, before the
    /// cancel arrives, and the cancel is refused as too late. Any other command is unaffected.
    CancelRace,
}

/// An ordered list of faults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Script {
    entries: Vec<(Match, Action)>,
}

impl Script {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an entry after the ones already there.
    #[must_use]
    pub fn on(mut self, when: Match, action: Action) -> Self {
        self.entries.push((when, action));
        self
    }

    pub(crate) fn extend(&mut self, other: Script) {
        self.entries.extend(other.entries);
    }

    /// The action for command number `n`, which is then spent. `place` is the command's number
    /// among the place commands, if it is one.
    pub(crate) fn take(&mut self, n: u64, place: Option<u64>, command: &Command) -> Option<Action> {
        let at = self.entries.iter().position(|(when, _)| match when {
            Match::Command(want) => *want == n,
            Match::Place(want) => place == Some(*want),
            Match::Order(id) => id == command.client_order_id(),
        })?;
        Some(self.entries.remove(at).1)
    }
}
