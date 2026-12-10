//! The settings file: the node's setup, the run's `[backtest]` table and the journal's room.

use std::error::Error;
use std::path::Path;

use backtest::{CalendarSettings, NodeCapacities, NodeSettings, NodeSetup, RevisionSettings, RunSettings};
use example_strategies::MovingAverageCrossover;
use ids::StrategyTag;
use journal::Capacity;
use serde::Deserialize;
use serde_json::Value;
use strategy_engine::Settings as StrategySettings;

/// The room of the in-memory journal a run is written to.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct Room {
    turns: usize,
    bytes: usize,
    obligations: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct File {
    node: NodeCapacities,
    audit_monitor: Option<u16>,
    data: Value,
    strategy: Value,
    risk: Value,
    controls: Value,
    execution: Value,
    portfolio: Value,
    definitions: Vec<RevisionSettings>,
    calendar: CalendarSettings,
    backtest: RunSettings,
    journal: Room,
}

impl File {
    pub(crate) fn read(path: &Path) -> Result<Self, Box<dyn Error>> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        Ok(toml::from_str(&text)?)
    }

    pub(crate) fn setup(&self) -> NodeSetup {
        NodeSetup {
            settings: NodeSettings {
                node: self.node.clone(),
                audit_monitor: self.audit_monitor,
                data: self.data.clone(),
                strategy: self.strategy.clone(),
                risk: self.risk.clone(),
                controls: self.controls.clone(),
                execution: self.execution.clone(),
                portfolio: self.portfolio.clone(),
            },
            definitions: self.definitions.clone(),
            calendar: self.calendar.clone(),
        }
    }

    pub(crate) fn run_settings(&self) -> &RunSettings {
        &self.backtest
    }

    pub(crate) fn capacity(&self) -> Capacity {
        Capacity {
            turns: self.journal.turns,
            bytes: self.journal.bytes,
            obligations: self.journal.obligations,
        }
    }

    /// The tags of the registered strategies, ascending, each checked to be one this tool runs.
    pub(crate) fn strategies(&self) -> Result<Vec<StrategyTag>, Box<dyn Error>> {
        let settings = StrategySettings::deserialize(&self.strategy)?;
        let mut tags = Vec::new();
        for registration in &settings.registrations {
            let tag = registration.tag;
            if registration.implementation != MovingAverageCrossover::IMPLEMENTATION
                || registration.version != MovingAverageCrossover::VERSION
                || registration.state_schema_version != MovingAverageCrossover::STATE_SCHEMA_VERSION
            {
                return Err(format!(
                    "strategy {tag}: this tool runs {} version {} with state schema {}",
                    MovingAverageCrossover::IMPLEMENTATION,
                    MovingAverageCrossover::VERSION,
                    MovingAverageCrossover::STATE_SCHEMA_VERSION,
                )
                .into());
            }
            MovingAverageCrossover::check(registration)
                .map_err(|error| format!("strategy {tag}: {error}"))?;
            tags.push(StrategyTag(tag));
        }
        tags.sort_unstable();
        Ok(tags)
    }
}

#[cfg(test)]
mod tests {
    use example_strategies::MovingAverageCrossover;
    use schemars::JsonSchema;

    use super::Room;

    /// What this crate adds to the settings a node already has.
    #[derive(JsonSchema)]
    #[schemars(deny_unknown_fields)]
    #[expect(dead_code, reason = "read only to describe the settings in a schema")]
    struct ExampleSettings {
        /// The room of the journal a run is written to.
        journal: Room,
        /// The text parameters of a `moving_average_crossover` registration.
        parameters: Parameters,
    }

    #[derive(JsonSchema)]
    #[schemars(deny_unknown_fields)]
    #[expect(dead_code, reason = "read only to describe the settings in a schema")]
    struct Parameters {
        venue: String,
        account: String,
        instrument: String,
        fast: String,
        slow: String,
        quantity: String,
        session: String,
        occurrence: String,
        order_ttl: String,
    }

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(ExampleSettings);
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
        let named = schema.as_value()["$defs"]["Parameters"]["properties"]
            .as_object()
            .unwrap();
        let mut accepted = MovingAverageCrossover::PARAMETERS;
        accepted.sort_unstable();
        let mut named: Vec<&str> = named.keys().map(String::as_str).collect();
        named.sort_unstable();
        assert_eq!(named, accepted);
    }
}
