//! Calendar freshness: whether a stream's latest observation is current at a time, and when that
//! next changes. Pure functions of the rule, the calendar, the entry and the time.

use clock::Timestamp;
use timers::{BarSchedule, Calendar, Status};

use crate::settings::{FreshnessRule, StreamRule};
use crate::{Entry, Freshness, Observation, Value};

/// The close time of a bar, or the event time of anything else.
fn event_time(value: &Value) -> Timestamp {
    value.header().event_time
}

/// Whether `entry`'s latest observation is current under the rule of its stream at `now`.
///
/// A quote or trade is current only while its session is open and it is younger than `max_age`;
/// when the session is closed its age is not judged. A bar is current if it is one of the
/// calendar's expected bars and none that closes later has reached its grace deadline, however
/// long ago it closed, so the previous session's close stays current across a night.
pub(crate) fn evaluate(rule: &StreamRule, calendar: &Calendar, entry: &Entry, now: Timestamp) -> Freshness {
    match rule.freshness {
        FreshnessRule::Age { venue, max_age } => {
            let Some(schedule) = calendar.schedule_for(&venue, &rule.key.instrument) else {
                return Freshness::Unknown;
            };
            match schedule.status(now) {
                Status::Unknown => Freshness::Unknown,
                Status::Closed => Freshness::Closed,
                Status::Open => match &entry.latest {
                    None => Freshness::NoData,
                    Some(latest) if now.since(event_time(&latest.value)) >= max_age => Freshness::Stale,
                    Some(_) => Freshness::Current,
                },
            }
        }
        FreshnessRule::Bars { schedule, grace } => {
            let Some(bars) = calendar.bar_schedule(schedule) else {
                return Freshness::Unknown;
            };
            if calendar
                .schedule(bars.session())
                .is_none_or(|session| session.status(now) == Status::Unknown)
            {
                return Freshness::Unknown;
            }
            let Some(latest) = &entry.latest else {
                return Freshness::NoData;
            };
            let due = bars.last_due(now, grace);
            if is_expected(bars, &latest.value) && due.is_none_or(|due| event_time(&latest.value) >= due.end)
            {
                Freshness::Current
            } else if due.is_some() {
                Freshness::Stale
            } else {
                Freshness::NoData
            }
        }
    }
}

/// Whether `value` is one of the schedule's expected bars: the same open and close time.
fn is_expected(bars: &BarSchedule, value: &Value) -> bool {
    let Value::Bar(bar, _) = value else {
        return false;
    };
    // Expected bars do not overlap, so their close times are strictly increasing.
    bars.intervals()
        .binary_search_by_key(&bar.header.event_time, |expected| expected.end)
        .ok()
        .and_then(|index| bars.intervals().get(index))
        .is_some_and(|expected| expected.start == bar.open_time)
}

/// Whether a bar stream lacks, at `now`, the latest expected bar whose grace deadline has been
/// reached. A stream owes every expected bar of the calendar, also before its first one.
pub(crate) fn bar_missed(rule: &StreamRule, calendar: &Calendar, entry: &Entry, now: Timestamp) -> bool {
    let FreshnessRule::Bars { schedule, grace } = rule.freshness else {
        return false;
    };
    let Some(bars) = calendar.bar_schedule(schedule) else {
        return false;
    };
    bars.last_due(now, grace).is_some_and(|due| {
        entry.latest.as_ref().is_none_or(|latest| {
            let close = event_time(&latest.value);
            close < due.end || (close == due.end && !is_expected(bars, &latest.value))
        })
    })
}

/// Whether accepting `next` after the stream's latest bar leaves an expected bar behind: one that
/// closes after the latest bar, no later than `next`, and is not `next`. Close times only move
/// forward, so it can no longer be admitted.
pub(crate) fn bar_skipped(rule: &StreamRule, calendar: &Calendar, entry: &Entry, next: &Observation) -> bool {
    let FreshnessRule::Bars { schedule, .. } = rule.freshness else {
        return false;
    };
    let Some(bars) = calendar.bar_schedule(schedule) else {
        return false;
    };
    let last = entry.latest.as_ref().map(|latest| event_time(&latest.value));
    let owed = bars
        .intervals()
        .partition_point(|expected| last.is_some_and(|last| expected.end <= last));
    // The first one owed: if it is `next`, no other closes before `next` does.
    bars.intervals().get(owed).is_some_and(|expected| {
        expected.end <= event_time(&next.value)
            && !(expected.end == event_time(&next.value) && is_expected(bars, &next.value))
    })
}

/// The first time after `now` at which the stream's freshness or missed bars can change, if the
/// calendar knows one. The end of the calendar's coverage is the node's own timer, not this.
pub(crate) fn next_change(
    rule: &StreamRule,
    calendar: &Calendar,
    entry: &Entry,
    now: Timestamp,
) -> Option<Timestamp> {
    match rule.freshness {
        FreshnessRule::Age { venue, max_age } => {
            let latest = entry.latest.as_ref()?;
            let schedule = calendar.schedule_for(&venue, &rule.key.instrument)?;
            let boundary = schedule.next_boundary(now).map(|boundary| boundary.at);
            let expiry = event_time(&latest.value).plus(max_age);
            let open = schedule.status(now) == Status::Open;
            // Past the closing boundary the age is not judged, and reopening is a boundary.
            let expires = open && expiry > now && boundary.is_none_or(|at| expiry < at);
            match (boundary, expires) {
                (Some(at), true) => Some(at.min(expiry)),
                (None, true) => Some(expiry),
                (at, false) => at,
            }
        }
        FreshnessRule::Bars { schedule, grace } => {
            let bar = calendar.bar_schedule(schedule)?.next_due(now, grace)?;
            Some(bar.end.plus(grace))
        }
    }
}
