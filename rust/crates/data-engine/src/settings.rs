//! The startup configuration: the `data.*` settings and the preloaded instrument definitions.

use std::sync::Arc;
use std::time::Duration;

use ids::InstrumentId;
use instruments::{Instrument, InstrumentSet};
use market_data::SourceTag;
use money::{Price, Quantity};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::{BarInterval, Continuity, StreamKey, StreamKind};

/// The `data` section of a node's manifest. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub capacity: CapacitySettings,
    pub streams: Vec<StreamSettings>,
    pub references: Vec<ReferenceSettings>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapacitySettings {
    pub instruments: usize,
    pub revisions: usize,
    pub streams: usize,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum KindSetting {
    Quote,
    Trade,
    Bar,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ContinuitySetting {
    Native,
    IngressCounter,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StreamSettings {
    pub source: u16,
    #[cfg_attr(test, schemars(with = "String"))]
    pub instrument: InstrumentId,
    pub revision: u32,
    pub kind: KindSetting,
    pub bar_interval: Option<u16>,
    pub continuity: ContinuitySetting,
    pub generation: u32,
    pub baseline_sequence: u64,
    /// Nanoseconds.
    #[serde(default)]
    pub max_clock_skew: u64,
    pub bounds: BoundsSettings,
}

/// Inclusive bounds, as exact decimal text.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BoundsSettings {
    pub min_price: String,
    pub max_price: String,
    pub max_quantity: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FieldSetting {
    Midpoint,
    TradePrice,
    BarClose,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReferenceSettings {
    #[cfg_attr(test, schemars(with = "String"))]
    pub instrument: InstrumentId,
    pub source: u16,
    pub field: FieldSetting,
    pub bar_interval: Option<u16>,
}

/// The instrument definitions of one revision number, loaded at startup.
#[derive(Debug)]
pub struct Revision {
    pub revision: u32,
    pub instruments: InstrumentSet,
}

/// What a [`crate::DataState`] is built from.
#[derive(Debug, Clone)]
pub struct DataConfig {
    pub settings: Settings,
    pub revisions: Arc<[Revision]>,
}

/// A configuration refused at startup. `stream` and `reference` are positions in their lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("data.capacity: every count must be positive and cover what is configured")]
    Capacity,
    #[error("data.streams must not be empty")]
    NoStreams,
    #[error("revision {revision} is loaded twice")]
    DuplicateRevision { revision: u32 },
    #[error("data.streams[{stream}]: the revision does not define the instrument")]
    UnknownDefinition { stream: usize },
    #[error("data.streams[{stream}]: bar_interval is required for bars and refused otherwise")]
    BarInterval { stream: usize },
    #[error("data.streams[{stream}]: the same source, instrument and kind is configured twice")]
    DuplicateStream { stream: usize },
    #[error("data.streams[{stream}]: another stream of the instrument starts at another revision")]
    RevisionDisagrees { stream: usize },
    #[error("data.streams[{stream}].bounds: not exact values, or an empty interval")]
    Bounds { stream: usize },
    #[error("data.references[{reference}]: no configured stream has this field")]
    UnknownReference { reference: usize },
    #[error("data.references[{reference}]: the instrument has another reference")]
    DuplicateReference { reference: usize },
    #[error("the memory of the data partition cannot be reserved")]
    Memory,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamRule {
    pub(crate) key: StreamKey,
    pub(crate) continuity: Continuity,
    pub(crate) generation: u32,
    pub(crate) baseline: u64,
    pub(crate) max_skew: Duration,
    pub(crate) min_price: Price,
    pub(crate) max_price: Price,
    pub(crate) max_quantity: Quantity,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReferenceRule {
    pub(crate) instrument: InstrumentId,
    /// Position of the stream that supplies it.
    pub(crate) stream: usize,
}

/// The validated, immutable tables both state banks share.
#[derive(Debug)]
pub(crate) struct Tables {
    /// In stream-key order.
    pub(crate) streams: Box<[StreamRule]>,
    /// The configured instruments, in id order, each with its initial revision.
    pub(crate) instruments: Box<[(InstrumentId, u32)]>,
    pub(crate) references: Box<[ReferenceRule]>,
    pub(crate) revisions: Arc<[Revision]>,
}

impl Tables {
    pub(crate) fn definition(&self, revision: u32, instrument: &InstrumentId) -> Option<&Instrument> {
        self.revisions
            .iter()
            .find(|loaded| loaded.revision == revision)
            .and_then(|loaded| loaded.instruments.get(instrument))
    }

    pub(crate) fn instrument(&self, id: &InstrumentId) -> Option<usize> {
        self.instruments.binary_search_by_key(id, |(id, _)| *id).ok()
    }

    pub(crate) fn stream(&self, key: &StreamKey) -> Option<usize> {
        self.streams.binary_search_by_key(key, |rule| rule.key).ok()
    }

    pub(crate) fn has_source(&self, source: SourceTag) -> bool {
        self.streams.iter().any(|rule| rule.key.source == source)
    }

    pub(crate) fn build(config: &DataConfig) -> Result<Self, SettingsError> {
        let settings = &config.settings;
        let capacity = settings.capacity;
        if settings.streams.is_empty() {
            return Err(SettingsError::NoStreams);
        }
        if settings.streams.len() > capacity.streams
            || config.revisions.len() > capacity.revisions
            || capacity.instruments == 0
        {
            return Err(SettingsError::Capacity);
        }
        for (index, loaded) in config.revisions.iter().enumerate() {
            let earlier = config.revisions.iter().take(index);
            if earlier.into_iter().any(|other| other.revision == loaded.revision) {
                return Err(SettingsError::DuplicateRevision {
                    revision: loaded.revision,
                });
            }
        }
        let mut streams: Vec<StreamRule> = Vec::new();
        let mut instruments: Vec<(InstrumentId, u32)> = Vec::new();
        streams
            .try_reserve_exact(settings.streams.len())
            .map_err(|_| SettingsError::Memory)?;
        instruments
            .try_reserve_exact(settings.streams.len())
            .map_err(|_| SettingsError::Memory)?;
        for (index, stream) in settings.streams.iter().enumerate() {
            let rule = rule(index, stream)?;
            let defined = config
                .revisions
                .iter()
                .find(|loaded| loaded.revision == stream.revision)
                .is_some_and(|loaded| loaded.instruments.get(&stream.instrument).is_some());
            if !defined {
                return Err(SettingsError::UnknownDefinition { stream: index });
            }
            if streams.iter().any(|other| other.key == rule.key) {
                return Err(SettingsError::DuplicateStream { stream: index });
            }
            match instruments.iter().find(|(id, _)| *id == stream.instrument) {
                Some((_, revision)) if *revision != stream.revision => {
                    return Err(SettingsError::RevisionDisagrees { stream: index });
                }
                Some(_) => {}
                None => instruments.push((stream.instrument, stream.revision)),
            }
            streams.push(rule);
        }
        if instruments.len() > capacity.instruments {
            return Err(SettingsError::Capacity);
        }
        streams.sort_unstable_by_key(|rule| rule.key);
        instruments.sort_unstable_by_key(|(id, _)| *id);
        let references = references(&settings.references, &streams)?;
        Ok(Self {
            streams: streams.into_boxed_slice(),
            instruments: instruments.into_boxed_slice(),
            references,
            revisions: Arc::clone(&config.revisions),
        })
    }
}

fn kind(kind: KindSetting, interval: Option<u16>) -> Option<StreamKind> {
    match (kind, interval) {
        (KindSetting::Quote, None) => Some(StreamKind::Quote),
        (KindSetting::Trade, None) => Some(StreamKind::Trade),
        (KindSetting::Bar, Some(interval)) => Some(StreamKind::Bar(BarInterval(interval))),
        (KindSetting::Quote | KindSetting::Trade, Some(_)) | (KindSetting::Bar, None) => None,
    }
}

fn rule(index: usize, stream: &StreamSettings) -> Result<StreamRule, SettingsError> {
    let kind = kind(stream.kind, stream.bar_interval).ok_or(SettingsError::BarInterval { stream: index })?;
    let refused = SettingsError::Bounds { stream: index };
    let exact = |text: &str| Decimal::from_str_exact(text).map_err(|_| refused);
    let price = |text: &str| Price::from_decimal(exact(text)?).map_err(|_| refused);
    let min_price = price(&stream.bounds.min_price)?;
    let max_price = price(&stream.bounds.max_price)?;
    let max_quantity = Quantity::from_decimal(exact(&stream.bounds.max_quantity)?).map_err(|_| refused)?;
    if min_price > max_price {
        return Err(refused);
    }
    Ok(StreamRule {
        key: StreamKey {
            source: SourceTag::new(stream.source),
            instrument: stream.instrument,
            kind,
        },
        continuity: match stream.continuity {
            ContinuitySetting::Native => Continuity::Native,
            ContinuitySetting::IngressCounter => Continuity::IngressCounter,
        },
        generation: stream.generation,
        baseline: stream.baseline_sequence,
        max_skew: Duration::from_nanos(stream.max_clock_skew),
        min_price,
        max_price,
        max_quantity,
    })
}

fn references(
    settings: &[ReferenceSettings],
    streams: &[StreamRule],
) -> Result<Box<[ReferenceRule]>, SettingsError> {
    let mut rules: Vec<ReferenceRule> = Vec::new();
    rules
        .try_reserve_exact(settings.len())
        .map_err(|_| SettingsError::Memory)?;
    for (index, reference) in settings.iter().enumerate() {
        let wanted = match reference.field {
            FieldSetting::Midpoint => KindSetting::Quote,
            FieldSetting::TradePrice => KindSetting::Trade,
            FieldSetting::BarClose => KindSetting::Bar,
        };
        let stream = kind(wanted, reference.bar_interval)
            .map(|kind| StreamKey {
                source: SourceTag::new(reference.source),
                instrument: reference.instrument,
                kind,
            })
            .and_then(|key| streams.binary_search_by_key(&key, |rule| rule.key).ok())
            .ok_or(SettingsError::UnknownReference { reference: index })?;
        if rules.iter().any(|rule| rule.instrument == reference.instrument) {
            return Err(SettingsError::DuplicateReference { reference: index });
        }
        rules.push(ReferenceRule {
            instrument: reference.instrument,
            stream,
        });
    }
    Ok(rules.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::Settings;

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let generated = serde_json::to_string_pretty(&schemars::schema_for!(Settings)).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config-schema.json");
        if std::env::var_os("UPDATE_CONFIG_SCHEMA").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            generated,
            "run this test with UPDATE_CONFIG_SCHEMA=1, then update the README"
        );
    }
}
