//! The `movements` section of a node's manifest.

use ids::{AccountId, VenueId};
use serde::Deserialize;

/// The `movements` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct MovementsSettings {
    /// The CSV file of cash movements.
    pub path: String,
    /// The source tag the movements carry. The book must bind it for cash movements.
    pub source_tag: u16,
    /// The venue of the book the file is for.
    #[cfg_attr(test, schemars(with = "String"))]
    pub venue: VenueId,
    /// The account of the book the file is for.
    #[cfg_attr(test, schemars(with = "String"))]
    pub account: AccountId,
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
    use super::MovementsSettings;

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(MovementsSettings);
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
