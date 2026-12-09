//! The one admission path: validators that change nothing, run in a fixed order, and the writes
//! that follow their answer.

use std::time::Duration;

use cache::Write;
use clock::Timestamp;
use ids::InstrumentId;
use instruments::Instrument;
use market_data::SourceTag;
use money::{Price, Quantity, Size};

use crate::settings::StreamRule;
use crate::state::UNRESOLVED;
use crate::{Admitted, Cause, DataState, Defects, MissingRange, Observation, Refusal, Rejection, Value};

/// Where admission writes. Your composition implements it.
pub trait Output {
    type Error;

    fn admitted(&mut self, admitted: Admitted) -> Result<(), Self::Error>;

    fn revision_selected(&mut self, instrument: InstrumentId, revision: u32) -> Result<(), Self::Error>;

    fn refused(&mut self, rejection: Rejection) -> Result<(), Self::Error>;

    /// Ask for a halt of the instrument, or of the node when `None`. A request, not a hold.
    fn hold(&mut self, instrument: Option<InstrumentId>, cause: Cause) -> Result<(), Self::Error>;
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
            entry.set_quality(defects, missing, now);
            entry.sequence = observation.sequence;
            entry.latest = Some(*observation);
            let continuity = rule.continuity;
            out.admitted(Admitted {
                observation: *observation,
                continuity,
                defects,
                missing,
            })?;
            if verdict.gap.is_some() {
                out.hold(Some(instrument), Cause::Gap)?;
            }
            Ok(())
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
                entry.set_quality(entry.defects.with(defect), entry.missing, now);
            }
            let position = Some((observation.generation, observation.sequence));
            refuse(state, reason, bound, instrument, position, out)
        }
    }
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

fn refuse<O: Output>(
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
        | Refusal::InvalidShape
        | Refusal::DuplicateData
        | Refusal::BarRevisionUnsupported => false,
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

    // Event-time order.
    if let Some(latest) = &entry.latest {
        let last = latest.value.header().event_time;
        if header.event_time < last {
            return Err(at(Refusal::TimeRegression));
        }
        if header.event_time == last && matches!(observation.value, Value::Bar(..)) {
            return Err(at(Refusal::BarRevisionUnsupported));
        }
    }

    // Time bounds.
    if header.receive_time > now {
        return Err(at(Refusal::FutureData));
    }
    let mut own = skew(rule, header.event_time, header.receive_time).ok_or(at(Refusal::FutureData))?;
    if let Value::Quote(quote) = observation.value
        && (quote.bid.is_none() || quote.ask.is_none())
    {
        own = own.with(Defects::ONE_SIDED);
    }
    Ok(Verdict {
        stream: index,
        own,
        gap,
    })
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
        definition.spec.price(raw).map_err(|_| Refusal::InvalidShape)?;
        // The tiered grid covers positive prices; the sign rule above decides the others.
        if raw.is_sign_positive() && !raw.is_zero() && !definition.tick_table.on_grid(raw) {
            return Err(Refusal::InvalidShape);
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
