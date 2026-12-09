use std::num::NonZeroUsize;
use std::time::Duration;

use ids::{InstrumentId, StrategyTag};
use orders::Scope as AccountScope;
use serde::Deserialize;

use crate::reservation::RiskScope;

/// One scope's usage window: how long an admission stays, and how many may be unexpired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowConfig {
    pub scope: RiskScope,
    /// The longest window [`crate::RiskState::usage`] can ask about. Above zero.
    pub retention: Duration,
    /// The most unexpired admissions. When they are all within the retention, the next is
    /// refused.
    pub entries: NonZeroUsize,
}

/// The capacities of the partition. All are fixed for its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The most reservations held at once.
    pub reservations: NonZeroUsize,
    /// The most `(strategy, instrument)` pairs with booked totals.
    pub positions: NonZeroUsize,
    /// At most one window per scope.
    pub windows: Vec<WindowConfig>,
}

/// A configuration the partition cannot be built from. `window` is the position in `windows`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidConfig {
    #[error("risk.capacity.windows[{window}].retention must be above zero")]
    ZeroRetention { window: usize },
    #[error("risk.capacity.windows[{window}] repeats the scope of an earlier window")]
    DuplicateWindow { window: usize },
    #[error("{setting} must be above zero")]
    Zero { setting: String },
    #[error(
        "risk.capacity.windows[{window}]: the scope is not one of the kinds, or has the wrong fields for its kind"
    )]
    BadScope { window: usize },
    #[error("the memory for the configured capacities cannot be reserved")]
    CapacityTooLarge,
}

impl Config {
    pub(crate) fn validate(&self) -> Result<(), InvalidConfig> {
        for (at, window) in self.windows.iter().enumerate() {
            if window.retention.is_zero() {
                return Err(InvalidConfig::ZeroRetention { window: at });
            }
            if self
                .windows
                .iter()
                .take(at)
                .any(|other| other.scope == window.scope)
            {
                return Err(InvalidConfig::DuplicateWindow { window: at });
            }
        }
        Ok(())
    }
}

/// The `risk` section of a node's manifest. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub capacity: CapacitySettings,
}

/// The `risk.capacity` settings.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapacitySettings {
    pub reservations: usize,
    pub positions: usize,
    pub windows: Vec<WindowSettings>,
}

/// Which scope a window covers; the fields it needs are named in [`WindowSettings`].
#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    Node,
    Account,
    Strategy,
    Instrument,
}

/// One usage window. `account` needs `venue` and `account`, `strategy` needs `strategy`,
/// `instrument` needs `instrument`, `node` needs none; any other field is refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WindowSettings {
    pub scope: ScopeKind,
    pub venue: Option<String>,
    pub account: Option<String>,
    pub strategy: Option<u16>,
    pub instrument: Option<String>,
    /// Nanoseconds.
    pub retention: u64,
    pub entries: usize,
}

impl WindowSettings {
    fn scope(&self, window: usize) -> Result<RiskScope, InvalidConfig> {
        let bad = |_| InvalidConfig::BadScope { window };
        match (
            self.scope,
            &self.venue,
            &self.account,
            self.strategy,
            &self.instrument,
        ) {
            (ScopeKind::Node, None, None, None, None) => Ok(RiskScope::Node),
            (ScopeKind::Account, Some(venue), Some(account), None, None) => AccountScope::new(venue, account)
                .map(RiskScope::Account)
                .map_err(bad),
            (ScopeKind::Strategy, None, None, Some(tag), None) => Ok(RiskScope::Strategy(StrategyTag(tag))),
            (ScopeKind::Instrument, None, None, None, Some(instrument)) => InstrumentId::new(instrument)
                .map(RiskScope::Instrument)
                .map_err(bad),
            _ => Err(InvalidConfig::BadScope { window }),
        }
    }
}

impl Settings {
    /// The partition's capacities, or why the settings cannot work.
    pub fn config(&self) -> Result<Config, InvalidConfig> {
        let size = |n: usize, setting: &str| {
            NonZeroUsize::new(n).ok_or_else(|| InvalidConfig::Zero {
                setting: format!("risk.capacity.{setting}"),
            })
        };
        let windows = self
            .capacity
            .windows
            .iter()
            .enumerate()
            .map(|(at, window)| {
                Ok(WindowConfig {
                    scope: window.scope(at)?,
                    retention: Duration::from_nanos(window.retention),
                    entries: size(window.entries, &format!("windows[{at}].entries"))?,
                })
            })
            .collect::<Result<Vec<_>, InvalidConfig>>()?;
        Ok(Config {
            reservations: size(self.capacity.reservations, "reservations")?,
            positions: size(self.capacity.positions, "positions")?,
            windows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(json: &str) -> Settings {
        serde_json::from_str(json).expect("settings")
    }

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

    #[test]
    fn settings_become_the_config_and_bad_ones_are_refused() {
        let ok = settings(
            r#"{"capacity": {"reservations": 4, "positions": 2, "windows": [
                {"scope": "node", "retention": 100, "entries": 3},
                {"scope": "strategy", "strategy": 7, "retention": 100, "entries": 3},
                {"scope": "account", "venue": "V", "account": "A", "retention": 100, "entries": 3},
                {"scope": "instrument", "instrument": "AAA", "retention": 100, "entries": 3}]}}"#,
        )
        .config()
        .expect("config");
        assert_eq!(ok.windows.len(), 4);
        assert_eq!(ok.windows[1].scope, RiskScope::Strategy(StrategyTag(7)));
        let with = |window: &str| {
            settings(&format!(
                r#"{{"capacity": {{"reservations": 1, "positions": 1, "windows": [{window}]}}}}"#
            ))
            .config()
            .err()
        };
        assert_eq!(
            with(r#"{"scope": "node", "strategy": 1, "retention": 1, "entries": 1}"#),
            Some(InvalidConfig::BadScope { window: 0 })
        );
        assert_eq!(
            with(r#"{"scope": "strategy", "retention": 1, "entries": 1}"#),
            Some(InvalidConfig::BadScope { window: 0 })
        );
        assert_eq!(
            with(r#"{"scope": "node", "retention": 1, "entries": 0}"#),
            Some(InvalidConfig::Zero {
                setting: "risk.capacity.windows[0].entries".into()
            })
        );
        assert!(
            serde_json::from_str::<Settings>(
                r#"{"capacity": {"reservations": 1, "positions": 1, "windows": [], "x": 1}}"#
            )
            .is_err()
        );
    }
}
