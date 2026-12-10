//! The reference prices a journal records: the latest admitted observation of each configured
//! reference stream and the quality the data engine last recorded for it.

use std::collections::BTreeMap;

use data_engine::{
    BarInterval, Defects, FieldSetting, Freshness, Observation, Refusal, StreamKey, StreamKind,
    reference_price,
};
use ids::InstrumentId;
use market_data::SourceTag;
use money::Price;
use node::{DataFact, Input, MarketData};

struct Stream {
    key: StreamKey,
    /// The name of the configured field.
    basis: &'static str,
    latest: Option<Observation>,
    defects: Defects,
    freshness: Freshness,
    /// The instrument revision selected during the run, if one was.
    revision: Option<u32>,
}

pub(crate) struct References(BTreeMap<InstrumentId, Stream>);

impl References {
    pub(crate) fn new(settings: &data_engine::Settings) -> Self {
        let streams = settings.references.iter().map(|reference| {
            let (basis, kind) = match reference.field {
                FieldSetting::Midpoint => ("midpoint", StreamKind::Quote),
                FieldSetting::TradePrice => ("trade_price", StreamKind::Trade),
                // The node refuses a bar reference without an interval before a run starts.
                FieldSetting::BarClose => (
                    "bar_close",
                    StreamKind::Bar(BarInterval(reference.bar_interval.unwrap_or_default())),
                ),
            };
            let stream = Stream {
                key: StreamKey {
                    source: SourceTag::new(reference.source),
                    instrument: reference.instrument,
                    kind,
                },
                basis,
                latest: None,
                defects: Defects::NONE,
                freshness: Freshness::NoData,
                revision: None,
            };
            (reference.instrument, stream)
        });
        Self(streams.collect())
    }

    /// Reads a data fact of a turn that took `input`.
    pub(crate) fn read(&mut self, input: &Input, fact: &DataFact) {
        match fact {
            DataFact::Admitted(admitted) => {
                let key = admitted.observation.stream();
                if let Some(stream) = self.of(&key) {
                    stream.latest = Some(admitted.observation);
                    stream.defects = admitted.defects;
                    stream.freshness = admitted.freshness;
                }
            }
            DataFact::Quality(quality) => {
                if let Some(stream) = self.of(&quality.stream) {
                    stream.defects = quality.defects;
                    stream.freshness = quality.freshness;
                }
            }
            // A refusal for conflicting or out-of-order data leaves that defect on the stream of
            // the refused record, which only the input names. A refused recovery changes nothing.
            DataFact::Refused(rejection) => {
                let defect = match rejection.reason {
                    Refusal::DuplicateConflict => Defects::CONFLICT,
                    Refusal::OutOfOrder | Refusal::TimeRegression => Defects::OUT_OF_ORDER,
                    Refusal::UnknownSource
                    | Refusal::WrongSource
                    | Refusal::UnknownStream
                    | Refusal::UnknownInstrument
                    | Refusal::UnknownRevision
                    | Refusal::DataBounds
                    | Refusal::InvalidShape
                    | Refusal::DuplicateData
                    | Refusal::BarRevisionUnsupported
                    | Refusal::UnexpectedBar
                    | Refusal::FutureData
                    | Refusal::StaleGeneration => return,
                };
                if let Input::Market(MarketData::Observation(refused)) = input
                    && let Some(stream) = self.of(&refused.stream())
                {
                    stream.defects = stream.defects.with(defect);
                }
            }
            DataFact::Accepted(MarketData::InstrumentRevision { instrument, revision }) => {
                if let Some(stream) = self.0.get_mut(instrument) {
                    stream.revision = Some(*revision);
                }
            }
            // A recovery records its baseline as admitted.
            DataFact::Accepted(_) | DataFact::Rejected(_) | DataFact::Recovered(_) => {}
        }
    }

    fn of(&mut self, key: &StreamKey) -> Option<&mut Stream> {
        self.0
            .get_mut(&key.instrument)
            .filter(|stream| stream.key == *key)
    }

    /// The price the instrument can be valued at, by the data engine's eligibility rules over
    /// what is recorded so far.
    pub(crate) fn price(&self, instrument: &InstrumentId) -> Option<Price> {
        let stream = self.0.get(instrument)?;
        let latest = stream.latest?;
        if stream
            .revision
            .is_some_and(|selected| selected != latest.revision)
        {
            return None;
        }
        reference_price(&latest.value, stream.defects, Some(stream.freshness)).ok()
    }

    pub(crate) fn basis(&self, instrument: &InstrumentId) -> Option<&'static str> {
        self.0.get(instrument).map(|stream| stream.basis)
    }

    pub(crate) fn instruments(&self) -> impl Iterator<Item = &InstrumentId> {
        self.0.keys()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test fails by panicking")]

    use clock::Timestamp;
    use data_engine::{Admitted, Continuity, QualityChange, Rejection, Value};
    use market_data::{Header, Trade};
    use money::Quantity;
    use rust_decimal::Decimal;

    use super::*;

    fn observation(instrument: InstrumentId) -> Observation {
        let at = Timestamp::from_unix_nanos(1);
        let header = Header::new(instrument, SourceTag::new(1), at, at);
        Observation {
            value: Value::Trade(Trade::new(
                header,
                Price::from_decimal(Decimal::TEN).unwrap(),
                Quantity::from_decimal(Decimal::ONE).unwrap(),
                market_data::Aggressor::Unknown,
            )),
            revision: 1,
            generation: 0,
            sequence: 1,
        }
    }

    #[test]
    fn a_price_is_used_only_while_its_recorded_quality_allows() {
        let instrument = InstrumentId::new("AAA").unwrap();
        let settings: data_engine::Settings = serde_json::from_value(serde_json::json!({
            "capacity": {"instruments": 1, "revisions": 1, "streams": 1},
            "streams": [],
            "references": [{"instrument": "AAA", "source": 1, "field": "trade_price", "bar_interval": null}],
        }))
        .unwrap();
        let mut references = References::new(&settings);
        let observed = observation(instrument);
        let input = Input::Market(MarketData::Observation(observed));
        let price = Some(Price::from_decimal(Decimal::TEN).unwrap());
        assert_eq!(references.price(&instrument), None);

        let admitted = DataFact::Admitted(Admitted {
            observation: observed,
            continuity: Continuity::Native,
            defects: Defects::NONE,
            missing: None,
            freshness: Freshness::Current,
        });
        references.read(&input, &admitted);
        assert_eq!(references.price(&instrument), price);

        let stale = DataFact::Quality(QualityChange {
            stream: observed.stream(),
            freshness: Freshness::Stale,
            defects: Defects::NONE,
            missing: None,
        });
        references.read(&input, &stale);
        assert_eq!(references.price(&instrument), None);

        references.read(&input, &admitted);
        let conflict = DataFact::Refused(Rejection {
            reason: Refusal::DuplicateConflict,
            source: SourceTag::new(1),
            instrument,
            known_instrument: true,
            position: Some((0, 1)),
        });
        references.read(&input, &conflict);
        assert_eq!(references.price(&instrument), None);

        references.read(&input, &admitted);
        let selected = DataFact::Accepted(MarketData::InstrumentRevision {
            instrument,
            revision: 2,
        });
        references.read(&input, &selected);
        assert_eq!(references.price(&instrument), None);
    }
}
