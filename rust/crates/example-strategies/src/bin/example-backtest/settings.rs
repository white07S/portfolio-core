//! The settings file: the node's setup, the run's `[backtest]` table and the journal's room.

use std::error::Error;
use std::path::Path;

use backtest::{CalendarSettings, NodeCapacities, NodeSettings, NodeSetup, RevisionSettings, RunSettings};
use example_strategies::{MidpointMeanReversion, MovingAverageCrossover, ParameterError};
use ids::StrategyTag;
use journal::Capacity;
use serde::Deserialize;
use serde_json::Value;
use strategy_engine::{
    Context, Emitter, Output, RegistrationSettings, Settings as StrategySettings, Strategy, StrategyFault,
};

/// The room of the in-memory journal a run is written to.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct Room {
    /// The most turns the run may commit.
    turns: usize,
    /// Room for the encoded documents of the turns, in bytes.
    bytes: usize,
    /// The most commands the run may send.
    obligations: usize,
}

/// One of the strategies this tool runs.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Example {
    Crossover(MovingAverageCrossover),
    Reversion(MidpointMeanReversion),
}

/// What a registration is checked against before it is run.
struct Known {
    example: Example,
    implementation: &'static str,
    version: u32,
    state_schema_version: u32,
    check: fn(&RegistrationSettings) -> Result<(), ParameterError>,
}

const KNOWN: [Known; 2] = [
    Known {
        example: Example::Crossover(MovingAverageCrossover),
        implementation: MovingAverageCrossover::IMPLEMENTATION,
        version: MovingAverageCrossover::VERSION,
        state_schema_version: MovingAverageCrossover::STATE_SCHEMA_VERSION,
        check: MovingAverageCrossover::check,
    },
    Known {
        example: Example::Reversion(MidpointMeanReversion),
        implementation: MidpointMeanReversion::IMPLEMENTATION,
        version: MidpointMeanReversion::VERSION,
        state_schema_version: MidpointMeanReversion::STATE_SCHEMA_VERSION,
        check: MidpointMeanReversion::check,
    },
];

impl Strategy for Example {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        match self {
            Self::Crossover(strategy) => strategy.on_event(context, state, out),
            Self::Reversion(strategy) => strategy.on_event(context, state, out),
        }
    }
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

    /// The registered strategies by ascending tag, each checked to be one this tool runs.
    pub(crate) fn strategies(&self) -> Result<Vec<(StrategyTag, Example)>, Box<dyn Error>> {
        let settings = StrategySettings::deserialize(&self.strategy)?;
        let mut strategies = Vec::new();
        for registration in &settings.registrations {
            let tag = registration.tag;
            let known = KNOWN
                .iter()
                .find(|known| {
                    registration.implementation == known.implementation
                        && registration.version == known.version
                        && registration.state_schema_version == known.state_schema_version
                })
                .ok_or_else(|| {
                    let runs = KNOWN.map(|known| {
                        format!(
                            "{} version {} with state schema {}",
                            known.implementation, known.version, known.state_schema_version
                        )
                    });
                    format!("strategy {tag}: this tool runs {}", runs.join(" and "))
                })?;
            (known.check)(registration).map_err(|error| format!("strategy {tag}: {error}"))?;
            strategies.push((StrategyTag(tag), known.example));
        }
        strategies.sort_unstable_by_key(|(tag, _)| *tag);
        Ok(strategies)
    }
}

#[cfg(test)]
mod tests {
    use example_strategies::{MidpointMeanReversion, MovingAverageCrossover};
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
        parameters: Crossover,
        /// The text parameters of a `midpoint_mean_reversion` registration.
        reversion_parameters: Reversion,
    }

    #[derive(JsonSchema)]
    #[schemars(deny_unknown_fields)]
    #[expect(dead_code, reason = "read only to describe the settings in a schema")]
    struct Crossover {
        /// Venue of the account to trade.
        venue: String,
        /// Account to trade; the registration must list it.
        account: String,
        /// Instrument to trade; the registration must list it.
        instrument: String,
        /// Number of closes in the fast mean, at least 1, as text.
        fast: String,
        /// Number of closes in the slow mean, more than `fast`, as text.
        slow: String,
        /// Quantity to buy, an exact decimal above zero, as text.
        quantity: String,
        /// Session of the calendar whose continuous phase the orders are for, as text.
        session: String,
        /// Occurrence of that session, as text.
        occurrence: String,
        /// Nanoseconds an order may work, above zero, as text.
        order_ttl: String,
    }

    #[derive(JsonSchema)]
    #[schemars(deny_unknown_fields)]
    #[expect(dead_code, reason = "read only to describe the settings in a schema")]
    struct Reversion {
        /// Venue of the account to trade.
        venue: String,
        /// Account to trade; the registration must list it.
        account: String,
        /// Instrument to trade; the registration must list it.
        instrument: String,
        /// Number of quote midpoints in the mean, at least 2, as text.
        window: String,
        /// Price of one tick, an exact decimal above zero, as text.
        tick: String,
        /// Ticks the ask must be more than below the mean to buy, at least 0, as text.
        ticks: String,
        /// Quantity to buy, an exact decimal above zero, as text.
        quantity: String,
        /// Session of the calendar whose continuous phase the orders are for, as text.
        session: String,
        /// Occurrence of that session, as text.
        occurrence: String,
        /// Nanoseconds an order may work, above zero, as text.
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
        for (definition, accepted) in [
            ("Crossover", &MovingAverageCrossover::PARAMETERS[..]),
            ("Reversion", &MidpointMeanReversion::PARAMETERS[..]),
        ] {
            let named = schema.as_value()["$defs"][definition]["properties"]
                .as_object()
                .unwrap();
            let mut accepted = accepted.to_vec();
            accepted.sort_unstable();
            let mut named: Vec<&str> = named.keys().map(String::as_str).collect();
            named.sort_unstable();
            assert_eq!(named, accepted);
        }
    }
}
