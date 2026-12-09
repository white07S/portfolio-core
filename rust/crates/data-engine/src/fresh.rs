//! Calendar freshness: whether a stream's latest observation is current at a time, and when that
//! next changes. Pure functions of the rule, the calendar, the entry and the time.

use clock::Timestamp;
use timers::{Calendar, Status};

use crate::settings::{FreshnessRule, StreamRule};
use crate::{Entry, Freshness, Value};

/// The close time of a bar, or the event time of anything else.
fn event_time(value: &Value) -> Timestamp {
    value.header().event_time
}

/// Whether `entry`'s latest observation is current under the rule of its stream at `now`.
///
/// A quote or trade is current only while its session is open and it is younger than `max_age`;
/// when the session is closed its age is not judged. A bar is current once the latest expected bar
/// whose grace deadline has been reached has arrived, however long ago that was, so the previous
/// session's close stays current across a night.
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
            match (&entry.latest, bars.last_due(now, grace)) {
                (Some(latest), Some(due)) if event_time(&latest.value) >= due.end => Freshness::Current,
                (Some(_), Some(_)) => Freshness::Stale,
                (None, _) | (_, None) => Freshness::NoData,
            }
        }
    }
}

/// Whether a bar stream has missed an expected bar by its grace deadline at `now`: it has begun,
/// and the latest expected bar that fell due has not arrived. A stream with no bar yet has no
/// baseline to miss.
pub(crate) fn bar_missed(rule: &StreamRule, calendar: &Calendar, entry: &Entry, now: Timestamp) -> bool {
    let FreshnessRule::Bars { schedule, grace } = rule.freshness else {
        return false;
    };
    let (Some(latest), Some(bars)) = (&entry.latest, calendar.bar_schedule(schedule)) else {
        return false;
    };
    bars.last_due(now, grace)
        .is_some_and(|due| event_time(&latest.value) < due.end)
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
            // A stream is expected to deliver only once it has begun; see `bar_missed`.
            entry.latest.as_ref()?;
            let bar = calendar.bar_schedule(schedule)?.next_due(now, grace)?;
            Some(bar.end.plus(grace))
        }
    }
}
