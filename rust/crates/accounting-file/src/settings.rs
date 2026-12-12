//! The sections of a node's manifest this crate reads: `movements`, `adoptions` and
//! `classifications`.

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

/// The `classifications` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ClassificationsSettings {
    /// The CSV file of decisions about executions the node does not know.
    pub path: String,
    /// The source tag the classifications carry. The book must bind it for foreign evidence.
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

/// The `adoptions` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AdoptionsSettings {
    /// The CSV file of the lots the account already holds. It is read once, at start.
    pub path: String,
    /// The source tag the adoptions carry. The book must bind it for adoptions.
    pub source_tag: u16,
    /// The venue of the book the file is for.
    #[cfg_attr(test, schemars(with = "String"))]
    pub venue: VenueId,
    /// The account of the book the file is for.
    #[cfg_attr(test, schemars(with = "String"))]
    pub account: AccountId,
    /// The most rows the file may hold, the header not counted.
    pub max_rows: u32,
}

fn poll_interval() -> u64 {
    60_000
}

#[cfg(test)]
mod tests {
    use super::{AdoptionsSettings, ClassificationsSettings, MovementsSettings};

    /// The sections this crate reads, each absent if the node has no such file.
    #[derive(schemars::JsonSchema)]
    #[allow(dead_code, reason = "only its schema is used")]
    struct Sections {
        /// The source of cash movements read from a file.
        movements: Option<MovementsSettings>,
        /// The source of the positions an account already holds, read from a file once.
        adoptions: Option<AdoptionsSettings>,
        /// The source of decisions about foreign executions, read from a file.
        classifications: Option<ClassificationsSettings>,
    }

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(Sections);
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
