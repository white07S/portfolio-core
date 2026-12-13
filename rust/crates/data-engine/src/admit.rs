//! The one admission path: validators that change nothing, run in a fixed order, and the writes
//! that follow their answer.

use std::time::Duration;

use cache::Write;
use clock::Timestamp;
use ids::InstrumentId;
use instruments::Instrument;
use market_data::SourceTag;
use money::{Price, Quantity, Size};

use crate::fresh::{bar_missed, evaluate, expected, overtaken_due, overtakes};
use crate::settings::{FreshnessRule, StreamRule};
use crate::state::UNRESOLVED;
use crate::{
    Admitted, Cause, DataState, Defects, Entry, Freshness, MissingRange, Observation, QualityChange,
    Recovered, Refusal, Rejection, Value,
};

/// Where admission writes. Your composition implements it.
pub trait Output {
    type Error;

    fn admitted(&mut self, admitted: Admitted) -> Result<(), Self::Error>;

    fn revision_selected(&mut self, instrument: InstrumentId, revision: u32) -> Result<(), Self::Error>;

    fn refused(&mut self, rejection: Rejection) -> Result<(), Self::Error>;

    /// Ask for a halt of the instrument, or of the node when `None`. A request, not a hold.
    fn hold(&mut self, instrument: Option<InstrumentId>, cause: Cause) -> Result<(), Self::Error>;

    /// A stream's quality changed with time, not with a record.
    fn quality(&mut self, change: QualityChange) -> Result<(), Self::Error>;

    /// A stream started a new generation from a baseline.
    fn recovered(&mut self, recovered: Recovered) -> Result<(), Self::Error>;

    /// Arm the engine's one timer at `deadline`, replacing an earlier one, or cancel it for
    /// `None`. It is asked only when the deadline changes. A deadline that has been reached, or
    /// that [`timer_rearmed`] gave, is not replaced before [`check`] has run.
    fn timer(&mut self, deadline: Option<Timestamp>) -> Result<(), Self::Error>;
}

/// What the validators found in a record they accept.
struct Verdict {
    stream: usize,
    /// The observation's own defects.
    own: Defects,
    gap: Option<MissingRange>,
}

/// Admit one record. `bound` is the source of the ingress that delivered it and `now` the turn's
/// time.
///
/// A refused record never moves the cursor or replaces the latest observation. A refusal for
/// conflicting or out-of-order data leaves that defect on the stream.
pub fn admit<O: Output>(
    mut state: Write<'_, DataState>,
    bound: SourceTag,
    now: Timestamp,
    observation: &Observation,
    out: &mut O,
) -> Result<(), O::Error> {
    let state = state.get_mut();
    let instrument = observation.value.header().instrument;
    match validate(state, bound, now, observation) {
        Ok(verdict) => {
            catch_up(state, verdict.stream, now, out)?;
            let (Some(rule), Some(entry)) = (
                state.tables.streams.get(verdict.stream),
                state.entries.get_mut(verdict.stream),
            ) else {
                return Ok(());
            };
            let missing = match (entry.missing, verdict.gap) {
                (Some(earlier), Some(gap)) => Some(MissingRange {
                    first: earlier.first,
                    last: gap.last,
                }),
                (earlier, gap) => earlier.or(gap),
            };
            let mut defects = entry.defects.only(UNRESOLVED).with(verdict.own);
            if verdict.gap.is_some() {
                defects = defects.with(Defects::GAP);
            }
            // An expected bar this one leaves behind is missed at its own deadline, not before.
            if !defects.contains(Defects::MISSING_BAR) {
                entry.overtaken = entry
                    .overtaken
                    .or_else(|| overtakes(rule, &state.tables.calendar, entry, observation));
            }
            let missed = overtaken_due(rule, entry, now);
            if missed {
                defects = defects.with(Defects::MISSING_BAR);
                entry.overtaken = None;
            }
            entry.sequence = observation.sequence;
            entry.latest = Some(*observation);
            let freshness = evaluate(rule, &state.tables.calendar, entry, now);
            entry.set_quality(defects, missing, freshness, now);
            let continuity = rule.continuity;
            let age_rule = matches!(rule.freshness, FreshnessRule::Age { .. });
            out.admitted(Admitted {
                observation: *observation,
                continuity,
                defects,
                missing,
                freshness,
            })?;
            if verdict.gap.is_some() {
                out.hold(Some(instrument), Cause::Gap)?;
            }
            if missed {
                out.hold(Some(instrument), Cause::MissingBar)?;
            }
            if let Some(cause) = freshness_cause(freshness, age_rule) {
                out.hold(Some(instrument), cause)?;
            }
            rearm(state, now, out)
        }
        Err((reason, stream)) => {
            let defect = if reason == Refusal::DuplicateConflict {
                Some(Defects::CONFLICT)
            } else if matches!(reason, Refusal::OutOfOrder | Refusal::TimeRegression) {
                Some(Defects::OUT_OF_ORDER)
            } else {
                None
            };
            if let (Some(defect), Some(entry)) =
                (defect, stream.and_then(|index| state.entries.get_mut(index)))
            {
                entry.set_quality(entry.defects.with(defect), entry.missing, entry.freshness, now);
            }
            let position = Some((observation.generation, observation.sequence));
            refuse(state, reason, bound, instrument, position, out)
        }
    }
}

/// Judge every stream against the calendar at `now`, for a timer that fired or any other turn
/// that wants the quality to be current. It reports what changed, asks for holds, and keeps the
/// engine's timer at the next time something can change. It is idempotent: a second call at the
/// same time reports nothing.
///
/// Call it for every timer input, and once at start, so that silence past expiry, a missed bar,
/// a session boundary or the end of coverage is noticed even when no data arrives. A late timer
/// is harmless: the verdict is computed from `now`. Give the engine a due timer before any input
/// of a later time; at the same time either may go first.
pub fn check<O: Output>(
    mut state: Write<'_, DataState>,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    let state = state.get_mut();
    for index in 0..state.entries.len() {
        refresh(state, index, now, out)?;
    }
    // Every stream is judged up to `now`, so a reached deadline can be moved past.
    arm(state, now, out)
}

/// The engine's timer, suspended by a failed turn, is armed again at `deadline`. Its firing is
/// a [`check`] like any other, which asks for the next one.
pub fn timer_rearmed(mut state: Write<'_, DataState>, deadline: Timestamp) {
    let state = state.get_mut();
    state.armed = Some(deadline);
    state.rearmed = true;
}

/// The hold a freshness verdict asks for, if any. Closed asks for none. A bar that is late has
/// already asked as a missing bar.
pub(crate) fn freshness_cause(freshness: Freshness, age_rule: bool) -> Option<Cause> {
    match freshness {
        Freshness::Stale if age_rule => Some(Cause::Stale),
        Freshness::Unknown => Some(Cause::CalendarUnavailable),
        Freshness::Stale | Freshness::Current | Freshness::Closed | Freshness::NoData => None,
    }
}

/// Ask for the timer the entries need after a turn that judged one stream. A timer that is due,
/// or was armed again for a check that failed, stays: only [`check`] judges the streams it was
/// asked for.
pub(crate) fn rearm<O: Output>(state: &mut DataState, now: Timestamp, out: &mut O) -> Result<(), O::Error> {
    if state.rearmed || state.armed.is_some_and(|armed| armed <= now) {
        return Ok(());
    }
    arm(state, now, out)
}

/// Ask for the timer the entries now need, if it is not the one already asked for.
fn arm<O: Output>(state: &mut DataState, now: Timestamp, out: &mut O) -> Result<(), O::Error> {
    state.rearmed = false;
    let next = state.next_deadline(now);
    if next == state.armed {
        return Ok(());
    }
    state.armed = next;
    out.timer(next)
}

/// Record what time did to one stream before an input of it at `now`, so that a bar owed before
/// the input stays missed however late the input is. At a deadline itself the order of the inputs
/// decides, and this input came first, so only what happened strictly before `now` counts. At the
/// first instant of the calendar's coverage nothing lies before it that could be judged.
pub(crate) fn catch_up<O: Output>(
    state: &mut DataState,
    index: usize,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    let before = Timestamp::from_unix_nanos(now.unix_nanos().saturating_sub(1));
    if before < state.tables.calendar.coverage().start {
        return Ok(());
    }
    refresh(state, index, before, out)
}

/// Record what time did to one stream since it was last judged.
fn refresh<O: Output>(
    state: &mut DataState,
    index: usize,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    let (Some(rule), Some(entry)) = (state.tables.streams.get(index), state.entries.get_mut(index)) else {
        return Ok(());
    };
    let calendar = &state.tables.calendar;
    let missed = !entry.defects.contains(Defects::MISSING_BAR) && bar_missed(rule, calendar, entry, now);
    let freshness = evaluate(rule, calendar, entry, now);
    let defects = if missed {
        entry.defects.with(Defects::MISSING_BAR)
    } else {
        entry.defects
    };
    let (before, was) = (entry.freshness, entry.defects);
    if missed {
        entry.overtaken = None;
    }
    entry.set_quality(defects, entry.missing, freshness, now);
    if defects == was && freshness == before {
        return Ok(());
    }
    let (key, instrument) = (rule.key, rule.key.instrument);
    let age_rule = matches!(rule.freshness, FreshnessRule::Age { .. });
    out.quality(QualityChange {
        stream: key,
        freshness,
        defects,
        missing: entry.missing,
    })?;
    if missed {
        out.hold(Some(instrument), Cause::MissingBar)?;
    }
    if freshness != before
        && let Some(cause) = freshness_cause(freshness, age_rule)
    {
        out.hold(Some(instrument), cause)?;
    }
    Ok(())
}

/// Select a preloaded definition of an instrument.
pub fn select_revision<O: Output>(
    mut state: Write<'_, DataState>,
    bound: SourceTag,
    instrument: InstrumentId,
    revision: u32,
    out: &mut O,
) -> Result<(), O::Error> {
    let state = state.get_mut();
    let tables = &state.tables;
    let index = tables.instrument(&instrument);
    let supplies = tables
        .streams
        .iter()
        .any(|rule| rule.key.source == bound && rule.key.instrument == instrument);
    let reason = if !tables.has_source(bound) {
        Refusal::UnknownSource
    } else if index.is_none() {
        Refusal::UnknownInstrument
    } else if !supplies {
        Refusal::WrongSource
    } else if tables.definition(revision, &instrument).is_none() {
        Refusal::UnknownRevision
    } else {
        if let Some(selected) = index.and_then(|index| state.selected.get_mut(index)) {
            *selected = revision;
        }
        return out.revision_selected(instrument, revision);
    };
    refuse(state, reason, bound, instrument, None, out)
}

pub(crate) fn refuse<O: Output>(
    state: &DataState,
    reason: Refusal,
    source: SourceTag,
    instrument: InstrumentId,
    position: Option<(u32, u64)>,
    out: &mut O,
) -> Result<(), O::Error> {
    let known_instrument = state.tables.instrument(&instrument).is_some();
    out.refused(Rejection {
        reason,
        source,
        instrument,
        known_instrument,
        position,
    })?;
    let holds = match reason {
        Refusal::UnknownSource
        | Refusal::WrongSource
        | Refusal::UnknownStream
        | Refusal::UnknownInstrument
        | Refusal::UnknownRevision
        | Refusal::DuplicateConflict
        | Refusal::OutOfOrder
        | Refusal::TimeRegression
        | Refusal::FutureData => true,
        Refusal::DataBounds
        | Refusal::StaleGeneration
        | Refusal::InvalidShape
        | Refusal::DuplicateData
        | Refusal::BarRevisionUnsupported
        | Refusal::UnexpectedBar => false,
    };
    if holds {
        out.hold(known_instrument.then_some(instrument), Cause::Refused(reason))?;
    }
    Ok(())
}

/// The refusal and, once the stream is established, its position.
type Refused = (Refusal, Option<usize>);

fn validate(
    state: &DataState,
    bound: SourceTag,
    now: Timestamp,
    observation: &Observation,
) -> Result<Verdict, Refused> {
    let (index, rule, entry) = locate(state, bound, observation)?;
    let at = |reason| (reason, Some(index));

    // Sequence and duplicates. A new generation needs a recovery, which this does not do.
    if observation.generation != entry.generation {
        return Err(at(Refusal::OutOfOrder));
    }
    if observation.sequence == entry.sequence
        && let Some(latest) = &entry.latest
    {
        return Err(at(if latest.same_contents(observation) {
            Refusal::DuplicateData
        } else {
            Refusal::DuplicateConflict
        }));
    }
    let skipped = observation
        .sequence
        .checked_sub(entry.sequence)
        .and_then(|ahead| ahead.checked_sub(1))
        .ok_or(at(Refusal::OutOfOrder))?;
    let gap = (skipped > 0).then(|| MissingRange {
        // `sequence` is at least two above the cursor, so neither saturates.
        first: entry.sequence.saturating_add(1),
        last: observation.sequence.saturating_sub(1),
    });

    event_order(entry, observation).map_err(at)?;
    let own = time_bounds(rule, observation, now).map_err(at)?;
    Ok(Verdict {
        stream: index,
        own,
        gap,
    })
}

/// The first rows of the table: the stream the record belongs to, its revision, its shape, its
/// bounds and, for a bar, the calendar. Returns the stream's position, rule and entry.
pub(crate) fn locate<'a>(
    state: &'a DataState,
    bound: SourceTag,
    observation: &Observation,
) -> Result<(usize, &'a StreamRule, &'a Entry), Refused> {
    let tables = &state.tables;
    let header = observation.value.header();

    // Source, stream, instrument, revision.
    if !tables.has_source(bound) {
        return Err((Refusal::UnknownSource, None));
    }
    if header.source != bound {
        return Err((Refusal::WrongSource, None));
    }
    if tables.instrument(&header.instrument).is_none() {
        return Err((Refusal::UnknownInstrument, None));
    }
    let key = observation.stream();
    let unknown = (Refusal::UnknownStream, None);
    let index = tables.stream(&key).ok_or(unknown)?;
    let (rule, entry) = tables
        .streams
        .get(index)
        .zip(state.entries.get(index))
        .ok_or(unknown)?;
    let at = |reason| (reason, Some(index));
    if state.revision(&header.instrument) != Some(observation.revision) {
        return Err(at(Refusal::UnknownRevision));
    }
    let definition = tables
        .definition(observation.revision, &header.instrument)
        .ok_or(at(Refusal::UnknownRevision))?;

    // Representation and bounds.
    represented(definition, rule, &observation.value).map_err(at)?;
    if !expected(rule, &tables.calendar, &observation.value) {
        return Err(at(Refusal::UnexpectedBar));
    }
    Ok((index, rule, entry))
}

/// Event-time order within the stream.
pub(crate) fn event_order(entry: &Entry, observation: &Observation) -> Result<(), Refusal> {
    let header = observation.value.header();
    if let Some(latest) = &entry.latest {
        let last = latest.value.header().event_time;
        if header.event_time < last {
            return Err(Refusal::TimeRegression);
        }
        if header.event_time == last && matches!(observation.value, Value::Bar(..)) {
            return Err(Refusal::BarRevisionUnsupported);
        }
    }
    Ok(())
}

/// Receive time and skew. Returns the observation's own defects: skew and a missing quote side.
pub(crate) fn time_bounds(
    rule: &StreamRule,
    observation: &Observation,
    now: Timestamp,
) -> Result<Defects, Refusal> {
    let header = observation.value.header();
    if header.receive_time > now {
        return Err(Refusal::FutureData);
    }
    let mut own = skew(rule, header.event_time, header.receive_time).ok_or(Refusal::FutureData)?;
    if let Value::Quote(quote) = observation.value
        && (quote.bid.is_none() || quote.ask.is_none())
    {
        own = own.with(Defects::ONE_SIDED);
    }
    Ok(own)
}

/// The skew flag of an event time, or `None` beyond the allowed skew.
pub(crate) fn skew(rule: &StreamRule, event: Timestamp, received: Timestamp) -> Option<Defects> {
    let ahead = event.since(received);
    if ahead > rule.max_skew {
        None
    } else if ahead > Duration::ZERO {
        Some(Defects::CLOCK_SKEW)
    } else {
        Some(Defects::NONE)
    }
}

/// The checks of one value on its own: shape, the venue's sign and grids, the configured bounds.
pub(crate) fn represented(definition: &Instrument, rule: &StreamRule, value: &Value) -> Result<(), Refusal> {
    let price = |price: Price| {
        let raw = price.to_decimal();
        if let Some(step) = rule.bar_price_step {
            definition
                .spec
                .check_sign(raw)
                .map_err(|_| Refusal::InvalidShape)?;
            if !step.contains(raw) {
                return Err(Refusal::InvalidShape);
            }
        } else {
            definition.spec.price(raw).map_err(|_| Refusal::InvalidShape)?;
            // The tiered grid covers positive prices; the sign rule above decides the others.
            if raw.is_sign_positive() && !raw.is_zero() && !definition.tick_table.on_grid(raw) {
                return Err(Refusal::InvalidShape);
            }
        }
        if price < rule.min_price || price > rule.max_price {
            return Err(Refusal::DataBounds);
        }
        Ok(())
    };
    let quantity = |quantity: Quantity| {
        definition
            .spec
            .quantity(quantity.to_decimal())
            .map_err(|_| Refusal::InvalidShape)?;
        if quantity > rule.max_quantity {
            return Err(Refusal::DataBounds);
        }
        Ok(())
    };
    match value {
        Value::Trade(trade) => {
            price(trade.price)?;
            quantity(trade.quantity)
        }
        Value::Quote(quote) => {
            if let (Some((bid, _)), Some((ask, _))) = (quote.bid, quote.ask)
                && bid > ask
            {
                return Err(Refusal::InvalidShape);
            }
            for (at, size) in [quote.bid, quote.ask].into_iter().flatten() {
                price(at)?;
                quantity(size)?;
            }
            Ok(())
        }
        Value::Bar(bar, _) => {
            let within = |value: Price| bar.low <= value && value <= bar.high;
            if bar.open_time >= bar.header.event_time || !within(bar.open) || !within(bar.close) {
                return Err(Refusal::InvalidShape);
            }
            for at in [bar.open, bar.high, bar.low, bar.close] {
                price(at)?;
            }
            // Volume is a total, so it need not be on the lot grid.
            if bar.volume > Size::from(rule.max_quantity) {
                return Err(Refusal::DataBounds);
            }
            Ok(())
        }
    }
}
