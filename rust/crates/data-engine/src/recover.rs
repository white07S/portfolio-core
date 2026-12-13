//! Explicit recovery: a later generation of a stream, started from a complete baseline.

use cache::Write;
use clock::Timestamp;
use market_data::SourceTag;

use crate::admit::{event_order, freshness_cause, locate, rearm, refuse, time_bounds};
use crate::fresh::{bar_missed, evaluate};
use crate::settings::FreshnessRule;
use crate::state::UNRESOLVED;
use crate::{Admitted, Cause, DataState, Defects, Observation, Output, Recovered, Refusal};

/// Start a later generation of a stream from `baseline`, a complete record of that generation.
///
/// A gap, a conflict, out-of-order data or a missed bar stays with the stream until this clears
/// it; a good record never does. The baseline passes the same checks as any record except for
/// its sequence: it must name a later generation than the stream's, and its event time must not
/// go back. It becomes the latest observation and the cursor moves to its sequence number.
///
/// The one defect a baseline can leave is `MISSING_BAR`: a bar stream is judged for overdue
/// closes at `now`, as [`check`](crate::check) judges it. If the newest close whose grace
/// deadline has been reached is later than the baseline's, the stream has that defect. A miss
/// already open stays open, is not in `Recovered::cleared` and asks for no second hold; otherwise
/// the recovery records it and asks for one.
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
    let (Some(rule), Some(entry)) = (state.tables.streams.get(index), state.entries.get_mut(index)) else {
        return Ok(());
    };
    let before = entry.defects;
    entry.generation = baseline.generation;
    entry.sequence = baseline.sequence;
    entry.latest = Some(*baseline);
    entry.overtaken = None;
    // The timer is armed past every deadline up to `now`, so a close due by now is judged here.
    let missed = bar_missed(rule, &state.tables.calendar, entry, now);
    let defects = if missed {
        own.with(Defects::MISSING_BAR)
    } else {
        own
    };
    let cleared = before.only(UNRESOLVED).without(defects);
    let freshness = evaluate(rule, &state.tables.calendar, entry, now);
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
