// A made-up configuration and records, shared with the node's tests of the data partition.

use std::sync::Arc;

use clock::Timestamp;
use std::convert::Infallible;

use data_engine::{
    Admitted, BarInterval, Cause, DataConfig, Observation, Output, QualityChange, Recovered, Rejection,
    Revision, Settings, Value,
};
use ids::{InstrumentId, VenueId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use market_data::{Aggressor, Bar, Header, Quote, SourceTag, Trade};
use money::{Currency, Price, Quantity, Size};
use rust_decimal::Decimal;
use timers::{BarIntervals, BarScheduleId, Calendar, Interval, Listing, SessionId, SessionIntervals};

pub(crate) const SETTINGS: &str = r#"{
  "capacity": {"instruments": 2, "revisions": 2, "streams": 4},
  "streams": [
    {"source": 1, "instrument": "ACME", "revision": 1, "kind": "quote",
     "continuity": "native", "generation": 7, "baseline_sequence": 100,
     "max_clock_skew": 5, "venue": "XTST", "max_age": 1000,
     "bounds": {"min_price": "1", "max_price": "100", "max_quantity": "1000"}},
    {"source": 1, "instrument": "ACME", "revision": 1, "kind": "trade",
     "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
     "venue": "XTST", "max_age": 1000,
     "bounds": {"min_price": "1", "max_price": "100", "max_quantity": "1000"}},
    {"source": 2, "instrument": "ACME", "revision": 1, "kind": "bar", "bar_interval": 1,
     "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
     "bar_schedule": 1, "bar_grace": 2,
     "bounds": {"min_price": "1", "max_price": "100", "max_quantity": "1000"}}
  ],
  "references": [{"instrument": "ACME", "source": 1, "field": "midpoint"}]
}"#;

pub(crate) fn settings() -> Settings {
    serde_json::from_str(SETTINGS).unwrap()
}

pub(crate) fn acme() -> InstrumentId {
    InstrumentId::new("ACME").unwrap()
}

pub(crate) fn decimal(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}

pub(crate) fn price(text: &str) -> Price {
    Price::from_decimal(decimal(text)).unwrap()
}

pub(crate) fn quantity(text: &str) -> Quantity {
    Quantity::from_decimal(decimal(text)).unwrap()
}

fn revision(revision: u32, tick: &str) -> Revision {
    let spec = InstrumentSpec::new(
        decimal(tick),
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap();
    let instrument = Instrument {
        id: acme(),
        spec,
        tick_table: TickTable::flat(decimal(tick)).unwrap(),
    };
    Revision {
        revision,
        instruments: InstrumentSet::new(vec![instrument]).unwrap(),
    }
}

pub(crate) fn span(start: i64, end: i64) -> Interval {
    Interval {
        start: at(start),
        end: at(end),
    }
}

pub(crate) const SESSION: SessionId = SessionId::new(1);

/// The venue `XTST` trades `ACME` in two sessions, `[0, 100000)` and `[200000, 300000)`, inside a
/// coverage of `[0, 400000)`. Schedule 1 expects ten-nanosecond bars from 0 to 100; schedule 2
/// one bar for each session.
pub(crate) fn calendar() -> Calendar {
    let listing = Listing {
        venue: VenueId::new("XTST").unwrap(),
        instrument: acme(),
        session: SESSION,
    };
    let sessions = vec![SessionIntervals {
        id: SESSION,
        intervals: vec![span(0, 100_000), span(200_000, 300_000)],
    }];
    let tens: Vec<Interval> = (0..10)
        .map(|n: i64| span(n.saturating_mul(10), n.saturating_mul(10).saturating_add(10)))
        .collect();
    let daily = vec![span(0, 100_000), span(200_000, 300_000)];
    Calendar::new(1, span(0, 400_000), sessions, vec![listing])
        .unwrap()
        .with_bars(vec![
            BarIntervals {
                id: BarScheduleId::new(1),
                session: SESSION,
                intervals: tens,
            },
            BarIntervals {
                id: BarScheduleId::new(2),
                session: SESSION,
                intervals: daily,
            },
        ])
        .unwrap()
}

pub(crate) fn config_of(settings: Settings) -> DataConfig {
    DataConfig {
        calendar: Arc::new(calendar()),
        settings,
        revisions: Arc::from([revision(1, "0.01"), revision(2, "0.05")]),
    }
}

pub(crate) fn config() -> DataConfig {
    config_of(settings())
}

pub(crate) fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

pub(crate) fn header(source: u16, event: i64, received: i64) -> Header {
    Header::new(acme(), SourceTag::new(source), at(event), at(received))
}

pub(crate) fn record(value: Value, generation: u32, sequence: u64) -> Observation {
    Observation {
        value,
        revision: 1,
        generation,
        sequence,
    }
}

pub(crate) fn level(at: &str) -> Option<(Price, Quantity)> {
    Some((price(at), quantity("10")))
}

pub(crate) fn quote(sequence: u64, event: i64, bid: &str, ask: &str) -> Observation {
    let value = Value::Quote(Quote::new(header(1, event, event), level(bid), level(ask)));
    record(value, 7, sequence)
}

pub(crate) fn trade(sequence: u64, event: i64, at: &str) -> Observation {
    let value = Trade::new(header(1, event, event), price(at), quantity("1"), Aggressor::Buy);
    record(Value::Trade(value), 1, sequence)
}

pub(crate) fn bar(
    sequence: u64,
    open_time: i64,
    close_time: i64,
    [open, high, low, close]: [&str; 4],
) -> Observation {
    let value = Bar::new(
        header(2, close_time, close_time),
        at(open_time),
        price(open),
        price(high),
        price(low),
        price(close),
        Size::ZERO,
    );
    record(Value::Bar(value, BarInterval(1)), 1, sequence)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Out {
    Admitted(Admitted),
    Revision(u32),
    Refused(Rejection),
    Hold(Option<InstrumentId>, Cause),
    Quality(QualityChange),
    Recovered(Recovered),
    Timer(Option<clock::Timestamp>),
}

pub(crate) struct Sink(pub(crate) Vec<Out>);

impl Output for Sink {
    type Error = Infallible;
    fn admitted(&mut self, admitted: Admitted) -> Result<(), Infallible> {
        self.0.push(Out::Admitted(admitted));
        Ok(())
    }
    fn revision_selected(&mut self, _: InstrumentId, revision: u32) -> Result<(), Infallible> {
        self.0.push(Out::Revision(revision));
        Ok(())
    }
    fn refused(&mut self, rejection: Rejection) -> Result<(), Infallible> {
        self.0.push(Out::Refused(rejection));
        Ok(())
    }
    fn hold(&mut self, instrument: Option<InstrumentId>, cause: Cause) -> Result<(), Infallible> {
        self.0.push(Out::Hold(instrument, cause));
        Ok(())
    }
    fn quality(&mut self, change: QualityChange) -> Result<(), Infallible> {
        self.0.push(Out::Quality(change));
        Ok(())
    }
    fn recovered(&mut self, recovered: Recovered) -> Result<(), Infallible> {
        self.0.push(Out::Recovered(recovered));
        Ok(())
    }
    fn timer(&mut self, deadline: Option<clock::Timestamp>) -> Result<(), Infallible> {
        self.0.push(Out::Timer(deadline));
        Ok(())
    }
}
