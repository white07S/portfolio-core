//! Explicit recovery: a later generation of a stream, started from a complete baseline.

use cache::Write;
use clock::Timestamp;
use market_data::SourceTag;

use crate::admit::{catch_up, event_order, freshness_cause, locate, rearm, refuse, time_bounds};
use crate::fresh::{bar_missed, evaluate};
use crate::settings::FreshnessRule;
use crate::state::UNRESOLVED;
use crate::{Admitted, Cause, DataState, Defects, Freshness, Observation, Output, Recovered, Refusal};

/// Start a later generation of a stream from `baseline`, a complete record of that generation.
///
/// A gap, a conflict, out-of-order data or a missed bar stays with the stream until this clears
/// it; a good record never does. The baseline passes the same checks as any record except for
/// its sequence: it must name a later generation than the stream's, and its event time must not
/// go back. It becomes the latest observation and the cursor moves to its sequence number.
///
/// What time did to the stream before `now` is recorded first, as [`admit`](crate::admit) does, so
/// a baseline cannot bring a bar before its miss is on record. That holds too when the timer has
/// been armed again later, after a check that failed.
///
/// The one defect a baseline can leave is `MISSING_BAR`: a bar stream is judged for overdue
/// closes at `now`, as [`check`](crate::check) judges it. If the newest close whose grace
/// deadline has been reached is later than the baseline's, the stream has that defect. A miss
/// already open stays open, is not in `Recovered::cleared` and asks for no second hold; otherwise
/// the recovery records it and asks for one.
///
/// Where the calendar cannot judge the stream at `now`, as after its coverage has ended, its
/// freshness is `Unknown`. A miss already open then stays open, even with a baseline that brings
/// the last expected bar, and the baseline is judged for no new miss, as `check` records none
/// there.
///
/// For an `IngressCounter` stream the baseline establishes continuity from the adapter to the node, as
/// before; it claims nothing about the upstream feed.
///
/// A refused recovery changes nothing and leaves the stream's defects in place.
pub fn recover<O: Output>(
    mut state: Write<'_, DataState>,
    bound: SourceTag,
    now: Timestamp,
    baseline: &Observation,
    out: &mut O,
) -> Result<(), O::Error> {
    let state = state.get_mut();
    let instrument = baseline.value.header().instrument;
    let checked = locate(state, bound, baseline).and_then(|(index, rule, entry)| {
        let at = |reason| (reason, Some(index));
        if baseline.generation <= entry.generation {
            return Err(at(Refusal::StaleGeneration));
        }
        event_order(entry, baseline).map_err(at)?;
        let own = time_bounds(rule, baseline, now).map_err(at)?;
        Ok((index, own))
    });
    let (index, own) = match checked {
        Ok(found) => found,
        Err((reason, _)) => {
            let position = Some((baseline.generation, baseline.sequence));
            return refuse(state, reason, bound, instrument, position, out);
        }
    };
    catch_up(state, index, now, out)?;
    let (Some(rule), Some(entry)) = (state.tables.streams.get(index), state.entries.get_mut(index)) else {
        return Ok(());
    };
    let before = entry.defects;
    entry.generation = baseline.generation;
    entry.sequence = baseline.sequence;
    entry.latest = Some(*baseline);
    entry.overtaken = None;
    // A close that falls due at `now` itself is judged against the baseline.
    let missed = bar_missed(rule, &state.tables.calendar, entry, now);
    let freshness = evaluate(rule, &state.tables.calendar, entry, now);
    // Only a calendar that can judge the stream shows that an open miss has ended.
    let unjudged = freshness == Freshness::Unknown && before.contains(Defects::MISSING_BAR);
    let defects = if missed || unjudged {
        own.with(Defects::MISSING_BAR)
    } else {
        own
    };
    let cleared = before.only(UNRESOLVED).without(defects);
    entry.set_quality(defects, None, freshness, now);
    let (key, continuity) = (rule.key, rule.continuity);
    let age_rule = matches!(rule.freshness, FreshnessRule::Age { .. });
    out.admitted(Admitted {
        observation: *baseline,
        continuity,
        defects,
        missing: None,
        freshness,
    })?;
    out.recovered(Recovered {
        stream: key,
        generation: baseline.generation,
        sequence: baseline.sequence,
        cleared,
    })?;
    if missed && !before.contains(Defects::MISSING_BAR) {
        out.hold(Some(instrument), Cause::MissingBar)?;
    }
    if let Some(cause) = freshness_cause(freshness, age_rule) {
        out.hold(Some(instrument), cause)?;
    }
    rearm(state, now, out)
}
