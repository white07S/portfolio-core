//! Which turn comes next, who owns a timer id and what the node itself does with a firing.

use std::num::NonZeroU32;

use clock::Timestamp;
use timers::{Calendar, TimerError, TimerFired, TimerId, Timers};

use crate::{Input, Kernel};

/// The most consecutive timer turns ahead of a queued external input, unless set otherwise.
pub const DEFAULT_TIMER_BURST_LIMIT: NonZeroU32 = NonZeroU32::new(64).unwrap();

// The owner of a timer is the upper half of its id. These numbers are recorded with every firing.
const COVERAGE: u64 = 0;
const STRATEGY: u64 = 1;
const CONTROLS: u64 = 2;
const DATA: u64 = 3;
const PORTFOLIO: u64 = 4;
const REPORT: u64 = 5;

const fn owned(owner: u64, local: u32) -> TimerId {
    TimerId::new((owner << 32) | local as u64)
}

/// The id of the strategy's timer `local`.
#[must_use]
pub const fn strategy_timer(local: u32) -> TimerId {
    owned(STRATEGY, local)
}

/// The id of controls' timer `local`.
#[must_use]
pub const fn controls_timer(local: u32) -> TimerId {
    owned(CONTROLS, local)
}

/// The id of the data engine's timer `local`.
#[must_use]
pub const fn data_timer(local: u32) -> TimerId {
    owned(DATA, local)
}

/// The id of the fee grace timer of the book numbered `book`, as
/// [`portfolio_engine::Output::fee_timer`] numbers it.
#[must_use]
pub const fn portfolio_timer(book: u32) -> TimerId {
    owned(PORTFOLIO, book)
}

/// The book whose fee grace timer `id` is, to give its firing to
/// [`portfolio_engine::fee_timer`]; `None` for any other timer.
#[must_use]
pub fn portfolio_timer_book(id: TimerId) -> Option<u32> {
    // The lower half of a node timer id is the engine's own number.
    let book = u32::try_from(id.get() & u64::from(u32::MAX)).ok()?;
    (portfolio_timer(book) == id).then_some(book)
}

/// The id of the report timer of the book numbered `book`, as
/// [`portfolio_engine::Output::report_timer`] numbers it.
#[must_use]
pub const fn report_timer_id(book: u32) -> TimerId {
    owned(REPORT, book)
}

/// The book whose report timer `id` is, to give its firing to
/// [`portfolio_engine::report_timer`]; `None` for any other timer.
#[must_use]
pub fn report_timer_book(id: TimerId) -> Option<u32> {
    let book = u32::try_from(id.get() & u64::from(u32::MAX)).ok()?;
    (report_timer_id(book) == id).then_some(book)
}

/// The id of the node's timer at the end of the coverage of the calendar at `index` in
/// [`crate::StateConfig::calendars`].
#[must_use]
pub const fn coverage_timer(index: u32) -> TimerId {
    owned(COVERAGE, index)
}

pub(crate) fn is_strategy_timer(id: TimerId) -> bool {
    id.get() >> 32 == STRATEGY
}

/// Coverage owns the ids below the number of calendars.
pub(crate) fn is_coverage_end(id: TimerId, calendars: &[Calendar]) -> bool {
    usize::try_from(id.get()).is_ok_and(|index| index < calendars.len())
}

/// Whether a saved timer is one the node could have armed: the strategy's, controls', the data
/// engine's, one of the portfolio engine's, or the
/// end of a configured calendar's coverage, due then or, once armed again, later.
pub(crate) fn is_node_timer(id: TimerId, deadline: Timestamp, calendars: &[Calendar]) -> bool {
    match id.get() >> 32 {
        STRATEGY | CONTROLS | DATA | PORTFOLIO | REPORT => true,
        COVERAGE => usize::try_from(id.get())
            .ok()
            .and_then(|index| calendars.get(index))
            .is_some_and(|calendar| deadline >= calendar.coverage().end),
        _ => false,
    }
}

/// Arm one timer at the end of each calendar's coverage. An end already past when the node starts
/// is then due at once.
pub(crate) fn arm_coverage(timers: &mut Timers, calendars: &[Calendar]) -> Result<(), (usize, TimerError)> {
    let earliest = Timestamp::from_unix_nanos(i64::MIN);
    for (index, calendar) in calendars.iter().enumerate() {
        let local = u32::try_from(index).map_err(|_| (index, TimerError::CapacityReached))?;
        timers
            .schedule(coverage_timer(local), calendar.coverage().end, earliest)
            .map_err(|source| (index, source))?;
    }
    Ok(())
}

/// What the next turn consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// Admit this firing as [`Input::Timer`].
    Timer(TimerFired),
    /// Take the oldest queued external input.
    External,
    /// Nothing is due and nothing is queued.
    Idle,
}

pub(crate) fn select(kernel: &Kernel, now: Timestamp, queued: bool, limit: NonZeroU32) -> Selection {
    let spent = queued && kernel.timer_burst >= limit.get();
    match kernel.timers.next_due(now) {
        Some(fired) if !spent => Selection::Timer(fired),
        _ if queued => Selection::External,
        _ => Selection::Idle,
    }
}

/// Count a turn towards the burst. Lifecycle inputs are the runner's own work, neither a timer
/// nor an external input.
pub(crate) fn count_turn(kernel: &mut Kernel, input: &Input) {
    match input {
        Input::Timer(_) => kernel.timer_burst = kernel.timer_burst.saturating_add(1),
        Input::Lifecycle(_) => {}
        Input::Market(_)
        | Input::Venue(_)
        | Input::Operator(_)
        | Input::Approval(_)
        | Input::Accounting(_) => {
            kernel.timer_burst = 0;
        }
    }
}
