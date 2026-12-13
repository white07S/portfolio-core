//! Map stored node outputs to version 1 of node.data, independently of the journal encoding.

use contracts::{self as wire, DataDefect, NodeData};
use data_engine::{self as data, Defects};
use journal::{Record, RecordKind};
use node::{CommandData, DataFact, Fact, OutputData};
use serde::Deserialize;

pub(super) fn selected(output: &OutputData<CommandData>) -> Option<&DataFact> {
    let OutputData::Fact(Fact::Data(fact)) = output else {
        return None;
    };
    match fact {
        DataFact::Admitted(_) | DataFact::Refused(_) | DataFact::Quality(_) | DataFact::Recovered(_) => {
            Some(fact)
        }
        DataFact::Accepted(_) | DataFact::Rejected(_) => None,
    }
}

pub(super) fn event(record: &Record<serde_json::Value>) -> Option<wire::Event> {
    if record.kind() != RecordKind::Output {
        return None;
    }
    let output = OutputData::<CommandData>::deserialize(record.payload()).ok()?;
    let event = match selected(&output)? {
        DataFact::Admitted(a) => {
            let obs = a.observation;
            let header = obs.value.header();
            NodeData::Admitted {
                sample: wire::StreamObservation::new(stream(obs.stream()), observation(obs.value)).ok()?,
                revision: obs.revision,
                generation: obs.generation,
                sequence: obs.sequence,
                event_time_ns: header.event_time.unix_nanos(),
                receive_time_ns: header.receive_time.unix_nanos(),
                continuity: match a.continuity {
                    data::Continuity::Native => wire::Continuity::Native,
                    data::Continuity::IngressCounter => wire::Continuity::IngressCounter,
                },
                freshness: freshness(a.freshness),
                defects: defects(a.defects),
                missing: a.missing.map(missing),
            }
        }
        DataFact::Refused(r) => NodeData::Refused {
            source: r.source.get(),
            instrument: r.instrument,
            known_instrument: r.known_instrument,
            position: r
                .position
                .map(|(generation, sequence)| wire::StreamPosition { generation, sequence }),
            reason: refusal(r.reason),
        },
        DataFact::Quality(q) => NodeData::Quality {
            stream: stream(q.stream),
            freshness: freshness(q.freshness),
            defects: defects(q.defects),
            missing: q.missing.map(missing),
        },
        DataFact::Recovered(r) => NodeData::Recovered {
            stream: stream(r.stream),
            generation: r.generation,
            sequence: r.sequence,
            cleared: defects(r.cleared),
        },
        DataFact::Accepted(_) | DataFact::Rejected(_) => return None,
    };
    Some(wire::Event::NodeData(event))
}

fn stream(key: data::StreamKey) -> wire::DataStream {
    wire::DataStream {
        source: key.source.get(),
        instrument: key.instrument,
        kind: match key.kind {
            data::StreamKind::Quote => wire::StreamKind::Quote,
            data::StreamKind::Trade => wire::StreamKind::Trade,
            data::StreamKind::Bar(interval) => wire::StreamKind::Bar { interval: interval.0 },
        },
    }
}

fn observation(value: data::Value) -> wire::Observation {
    match value {
        data::Value::Bar(bar, _) => wire::Observation::Bar {
            open_time_ns: bar.open_time.unix_nanos(),
            open: bar.open.to_decimal().to_string(),
            high: bar.high.to_decimal().to_string(),
            low: bar.low.to_decimal().to_string(),
            close: bar.close.to_decimal().to_string(),
            volume: bar.volume.to_decimal().to_string(),
        },
        data::Value::Quote(quote) => {
            let level = |(price, quantity): (money::Price, money::Quantity)| wire::QuoteLevel {
                price: price.to_decimal().to_string(),
                quantity: quantity.to_decimal().to_string(),
            };
            wire::Observation::Quote {
                bid: quote.bid.map(level),
                ask: quote.ask.map(level),
            }
        }
        data::Value::Trade(trade) => wire::Observation::Trade {
            price: trade.price.to_decimal().to_string(),
            quantity: trade.quantity.to_decimal().to_string(),
            aggressor: match trade.aggressor {
                market_data::Aggressor::Buy => wire::Aggressor::Buy,
                market_data::Aggressor::Sell => wire::Aggressor::Sell,
                market_data::Aggressor::Unknown => wire::Aggressor::Unknown,
            },
        },
    }
}

fn missing(range: data::MissingRange) -> wire::MissingRange {
    wire::MissingRange {
        first: range.first,
        last: range.last,
    }
}

fn defects(set: Defects) -> Vec<DataDefect> {
    [
        (Defects::GAP, DataDefect::Gap),
        (Defects::CONFLICT, DataDefect::Conflict),
        (Defects::OUT_OF_ORDER, DataDefect::OutOfOrder),
        (Defects::CLOCK_SKEW, DataDefect::ClockSkew),
        (Defects::ONE_SIDED, DataDefect::OneSided),
        (Defects::MISSING_BAR, DataDefect::MissingBar),
    ]
    .into_iter()
    .filter_map(|(flag, defect)| set.contains(flag).then_some(defect))
    .collect()
}

fn freshness(value: data::Freshness) -> wire::Freshness {
    use data::Freshness;
    match value {
        Freshness::Current => wire::Freshness::Current,
        Freshness::Stale => wire::Freshness::Stale,
        Freshness::Closed => wire::Freshness::Closed,
        Freshness::Unknown => wire::Freshness::Unknown,
        Freshness::NoData => wire::Freshness::NoData,
    }
}

fn refusal(reason: data::Refusal) -> wire::DataRefusal {
    use data::Refusal;
    use wire::DataRefusal;
    match reason {
        Refusal::UnknownSource => DataRefusal::UnknownSource,
        Refusal::WrongSource => DataRefusal::WrongSource,
        Refusal::UnknownStream => DataRefusal::UnknownStream,
        Refusal::UnknownInstrument => DataRefusal::UnknownInstrument,
        Refusal::UnknownRevision => DataRefusal::UnknownRevision,
        Refusal::DataBounds => DataRefusal::DataBounds,
        Refusal::InvalidShape => DataRefusal::InvalidShape,
        Refusal::DuplicateData => DataRefusal::DuplicateData,
        Refusal::DuplicateConflict => DataRefusal::DuplicateConflict,
        Refusal::OutOfOrder => DataRefusal::OutOfOrder,
        Refusal::TimeRegression => DataRefusal::TimeRegression,
        Refusal::BarRevisionUnsupported => DataRefusal::BarRevisionUnsupported,
        Refusal::UnexpectedBar => DataRefusal::UnexpectedBar,
        Refusal::FutureData => DataRefusal::FutureData,
        Refusal::StaleGeneration => DataRefusal::StaleGeneration,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use journal::{RecordSeq, StreamId};
    use node::{MarketData, SourceTag};
    use serde_json::json;

    #[test]
    fn only_selected_outputs_map_even_when_an_input_has_an_output_payload() {
        let instrument = ids::InstrumentId::new("ACME").unwrap();
        let source = SourceTag::new(4);
        let input = Record::input(
            StreamId::new([1; 16]), RecordSeq::new(1).unwrap(),
            clock::Timestamp::from_unix_nanos(42), source, None,
            json!({"fact":{"data":{"refused":{
                "source":4,"instrument":"ACME","known_instrument":true,"position":null,"reason":"unknown_revision"
            }}}}),
        ).unwrap();
        assert_eq!(event(&input), None);
        let output = Record::output(&input, 0, source, input.payload().clone()).unwrap();
        assert_eq!(
            event(&output),
            Some(wire::Event::NodeData(NodeData::Refused {
                source: 4,
                instrument,
                known_instrument: true,
                position: None,
                reason: wire::DataRefusal::UnknownRevision,
            }))
        );
        for local in [
            DataFact::Accepted(MarketData::InstrumentRevision {
                instrument,
                revision: 1,
            }),
            DataFact::Rejected(node::TurnError {
                code: node::Code::InvalidInput,
                scope: node::Scope::Node,
                correlation: node::Correlation::default(),
            }),
        ] {
            assert!(selected(&OutputData::Fact(Fact::Data(local))).is_none());
        }
    }

    #[test]
    fn quote_and_trade_preserve_exact_amounts_and_ordered_defects() {
        let source = SourceTag::new(2);
        let input = Record::input(
            StreamId::new([1; 16]),
            RecordSeq::new(1).unwrap(),
            clock::Timestamp::from_unix_nanos(30),
            source,
            None,
            (),
        )
        .unwrap();
        let header = json!({"instrument":"ACME", "source":2, "event_time":10, "receive_time":20});
        let level = json!({"price":"1.123456789","quantity":"0.25"});
        for (value, kind, expected) in [
            (
                json!({"quote":{"header":header,"bid":null,"ask":level}}),
                "quote",
                json!({"quote":{"bid":null,"ask":level}}),
            ),
            (
                json!({"trade":{"header":header,"price":"1.123456789","quantity":"0.25","aggressor":"sell"}}),
                "trade",
                json!({"trade":{"price":"1.123456789","quantity":"0.25","aggressor":"sell"}}),
            ),
        ] {
            let payload = json!({"fact":{"data":{"admitted":{
                "observation":{"value":value,"revision":3,"generation":4,"sequence":8},
                "continuity":"native","freshness":"closed","defects":63,"missing":{"first":5,"last":7}
            }}}});
            let output = Record::output(&input, 0, source, payload).unwrap();
            let Some(wire::Event::NodeData(fact)) = event(&output) else {
                panic!("missing admission")
            };
            assert_eq!(
                json!(fact),
                json!({
                    "kind":"admitted", "stream":{"instrument":"ACME","source":2,"kind":kind},
                    "observation":expected, "revision":3,"generation":4,"sequence":8,
                    "event_time_ns":10,"receive_time_ns":20,"continuity":"native","freshness":"closed",
                    "defects":["gap","conflict","out_of_order","clock_skew","one_sided","missing_bar"],
                    "missing":{"first":5,"last":7}
                })
            );
        }
    }
}
