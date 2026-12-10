//! The `closes` section of a node's manifest.

use std::collections::BTreeMap;

use ids::InstrumentId;
use serde::Deserialize;

/// The `closes` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ClosesSettings {
    /// The CSV file of closes.
    pub path: String,
    /// The source tag the bars carry; no other source may use it.
    pub source_tag: u16,
    /// The node's instrument of each symbol the file may name.
    #[cfg_attr(test, schemars(with = "BTreeMap<String, String>"))]
    pub instruments: BTreeMap<String, InstrumentId>,
    /// The column that holds the closing price.
    pub field: String,
    /// Milliseconds between two reads of the file.
    #[serde(default = "poll_interval")]
    pub poll_interval: u64,
    /// The most rows the file may hold, the header not counted.
    pub max_rows: u32,
}

fn poll_interval() -> u64 {
    60_000
}

#[cfg(test)]
mod tests {
    use super::ClosesSettings;

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(ClosesSettings);
        let generated = serde_json::to_string_pretty(&schema).unwrap() + "\n";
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
