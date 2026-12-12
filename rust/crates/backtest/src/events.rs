//! The recording as the node's data adapter delivers it: each event with its stream's metadata.

use std::collections::BTreeMap;

use clock::Timestamp;
use data_engine::{BarInterval, ContinuitySetting, KindSetting, Observation, StreamSettings, Value};
use ids::{SessionId, VenueId};
use market_data::Header;
use timers::Calendar;

use crate::{Event, Recording};

/// A recording that does not fit the node's streams.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unfit {
    #[error("event {event}: data.streams has no stream of its source, instrument and kind")]
    NoStream { event: usize },
    #[error("event {event}: the recording and data.streams disagree on its source's continuity")]
    Continuity { event: usize },
    #[error("event {event}: the recording's bar_price_step disagrees with data.streams")]
    BarPriceStep { event: usize },
    #[error("event {event}: the stream has no bar_interval")]
    BarInterval { event: usize },
    #[error("event {event} is not later than backtest.start")]
    BeforeStart { event: usize },
    #[error("event {event}: the stream's sequence numbers are exhausted")]
    Sequence { event: usize },
}

fn stream<'a>(streams: &'a [StreamSettings], event: &Event) -> Option<&'a StreamSettings> {
    let (header, kind) = match event {
        Event::Quote(quote) => (quote.header, KindSetting::Quote),
        Event::Trade(trade) => (trade.header, KindSetting::Trade),
        Event::Bar(bar) => (bar.header, KindSetting::Bar),
    };
    streams.iter().find(|stream| {
        stream.source == header.source.get()
            && stream.instrument == header.instrument
            && matches!(
                (stream.kind, kind),
                (KindSetting::Quote, KindSetting::Quote)
                    | (KindSetting::Trade, KindSetting::Trade)
                    | (KindSetting::Bar, KindSetting::Bar)
            )
    })
}

/// Every event of `recording`, in its order, as the observation its stream delivers. A source
/// without numbers of its own is numbered from the stream's baseline.
pub(crate) fn observations(
    recording: &Recording,
    streams: &[StreamSettings],
    start: Timestamp,
) -> Result<Vec<Observation>, Unfit> {
    let mut counters = BTreeMap::new();
    let mut observations = Vec::with_capacity(recording.events.len());
    for (event, recorded) in recording.events.iter().enumerate() {
        if recorded.event.event_time() <= start {
            return Err(Unfit::BeforeStart { event });
        }
        let stream = stream(streams, &recorded.event).ok_or(Unfit::NoStream { event })?;
        let source = recording
            .header
            .source(stream.source)
            .ok_or(Unfit::Continuity { event })?;
        let native = matches!(stream.continuity, ContinuitySetting::Native);
        if matches!(source.continuity, ContinuitySetting::Native) != native {
            return Err(Unfit::Continuity { event });
        }
        let value = match recorded.event {
            Event::Quote(quote) => Value::Quote(quote),
            Event::Trade(trade) => Value::Trade(trade),
            Event::Bar(bar) => {
                if source.bar_price_step.is_some() && source.bar_price_step != stream.bar_price_step {
                    return Err(Unfit::BarPriceStep { event });
                }
                let interval = stream.bar_interval.ok_or(Unfit::BarInterval { event })?;
                Value::Bar(bar, BarInterval(interval))
            }
        };
        let sequence = match recorded.sequence {
            Some(sequence) => sequence,
            None => {
                let header = value.header();
                let count = counters
                    .entry((header.source, header.instrument, value.kind()))
                    .or_insert(stream.baseline_sequence);
                *count = u64::checked_add(*count, 1).ok_or(Unfit::Sequence { event })?;
                *count
            }
        };
        observations.push(Observation {
            value,
            revision: stream.revision,
            generation: stream.generation,
            sequence,
        });
    }
    Ok(observations)
}

/// `value` as received at `now`.
pub(crate) fn received(mut observation: Observation, now: Timestamp) -> Observation {
    let stamp = |header: &mut Header| header.receive_time = now;
    match &mut observation.value {
        Value::Quote(quote) => stamp(&mut quote.header),
        Value::Trade(trade) => stamp(&mut trade.header),
        Value::Bar(bar, _) => stamp(&mut bar.header),
    }
    observation
}

/// The session whose closing bar closes at `close`: the one the instrument is listed in at
/// `venue`, if one of its intervals ends then.
pub(crate) fn closing_session(calendar: &Calendar, venue: VenueId, header: &Header) -> Option<SessionId> {
    let session = calendar
        .listings()
        .iter()
        .find(|listing| listing.venue == venue && listing.instrument == header.instrument)?
        .session;
    calendar
        .schedule(session)?
        .intervals()
        .iter()
        .any(|interval| interval.end == header.event_time)
        .then_some(session)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test fails by panicking")]

    use data_engine::{BarInterval, StreamSettings, Value};
    use ids::{InstrumentId, SessionId, VenueId};
    use market_data::{Bar, Header, SourceTag};
    use money::{Price, Size};
    use serde_json::json;
    use timers::{Calendar, Interval, Listing, SessionIntervals};

    use super::{Unfit, closing_session, observations};
    use crate::{Event, Recorded, Recording};

    fn at(nanos: i64) -> clock::Timestamp {
        clock::Timestamp::from_unix_nanos(nanos)
    }

    fn bar(close: i64) -> Bar {
        let instrument = InstrumentId::new("ACME").unwrap();
        let header = Header::new(instrument, SourceTag::new(2), at(close), at(close));
        let price = Price::from_decimal("10".parse().unwrap()).unwrap();
        let volume = Size::from_decimal("5".parse().unwrap()).unwrap();
        Bar::new(
            header,
            at(close.saturating_sub(10)),
            price,
            price,
            price,
            price,
            volume,
        )
    }

    fn recording(closes: &[i64], continuity: &str) -> Recording {
        let header = serde_json::from_value(json!({
            "version": 1,
            "instruments": ["ACME"],
            "sources": [{"tag": 2, "name": "made-up", "continuity": continuity}]
        }))
        .unwrap();
        let events = closes
            .iter()
            .map(|close| Recorded {
                event: Event::Bar(bar(*close)),
                sequence: None,
            })
            .collect();
        Recording {
            header,
            events,
            accounting: crate::AccountingFiles::default(),
        }
    }

    fn streams() -> Vec<StreamSettings> {
        vec![
            serde_json::from_value(json!({
                "source": 2, "instrument": "ACME", "revision": 3, "kind": "bar", "bar_interval": 4,
                "continuity": "ingress_counter", "generation": 5, "baseline_sequence": 40,
                "bar_schedule": 1,
                "bounds": {"min_price": "1", "max_price": "100", "max_quantity": "100"}
            }))
            .unwrap(),
        ]
    }

    #[test]
    fn an_event_takes_its_streams_metadata_and_is_numbered_from_its_baseline() {
        let given = observations(&recording(&[20, 30], "ingress_counter"), &streams(), at(0)).unwrap();
        let numbers: Vec<_> = given
            .iter()
            .map(|o| (o.revision, o.generation, o.sequence))
            .collect();
        assert_eq!(numbers, [(3, 5, 41), (3, 5, 42)]);
        assert!(matches!(
            given.first().map(|o| o.value),
            Some(Value::Bar(_, BarInterval(4)))
        ));
    }

    #[test]
    fn a_recording_that_does_not_fit_the_streams_is_refused() {
        let ingress = recording(&[20], "ingress_counter");
        let refused = |recording: &Recording, streams: &[StreamSettings], start| {
            observations(recording, streams, at(start)).unwrap_err()
        };
        assert_eq!(refused(&ingress, &[], 0), Unfit::NoStream { event: 0 });
        assert_eq!(refused(&ingress, &streams(), 20), Unfit::BeforeStart { event: 0 });
        assert_eq!(
            refused(&recording(&[20], "native"), &streams(), 0),
            Unfit::Continuity { event: 0 }
        );
    }

    #[test]
    fn a_bar_that_closes_when_its_session_does_is_the_closing_bar() {
        let span = |start, end| Interval {
            start: at(start),
            end: at(end),
        };
        let venue = VenueId::new("V1").unwrap();
        let session = SessionId::new(1);
        let listing = Listing {
            venue,
            instrument: InstrumentId::new("ACME").unwrap(),
            session,
        };
        let intervals = vec![span(0, 30)];
        let sessions = vec![SessionIntervals {
            id: session,
            intervals,
        }];
        let calendar = Calendar::new(1, span(0, 100), sessions, vec![listing]).unwrap();
        assert_eq!(closing_session(&calendar, venue, &bar(20).header), None);
        assert_eq!(closing_session(&calendar, venue, &bar(30).header), Some(session));
    }
}
