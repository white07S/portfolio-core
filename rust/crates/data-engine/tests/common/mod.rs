// A made-up configuration and records, shared with the node's tests of the data partition.

use std::sync::Arc;

use clock::Timestamp;
use data_engine::{BarInterval, DataConfig, Observation, Revision, Settings, Value};
use ids::InstrumentId;
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use market_data::{Aggressor, Bar, Header, Quote, SourceTag, Trade};
use money::{Currency, Price, Quantity, Size};
use rust_decimal::Decimal;

pub(crate) const SETTINGS: &str = r#"{
  "capacity": {"instruments": 2, "revisions": 2, "streams": 4},
  "streams": [
    {"source": 1, "instrument": "ACME", "revision": 1, "kind": "quote",
     "continuity": "native", "generation": 7, "baseline_sequence": 100,
     "max_clock_skew": 5,
     "bounds": {"min_price": "1", "max_price": "100", "max_quantity": "1000"}},
    {"source": 1, "instrument": "ACME", "revision": 1, "kind": "trade",
     "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
     "bounds": {"min_price": "1", "max_price": "100", "max_quantity": "1000"}},
    {"source": 2, "instrument": "ACME", "revision": 1, "kind": "bar", "bar_interval": 1,
     "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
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

pub(crate) fn config_of(settings: Settings) -> DataConfig {
    DataConfig {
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
