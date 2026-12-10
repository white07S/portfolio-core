use std::num::NonZeroUsize;
use std::time::Duration;

use ids::{ExecutionPhase, InstrumentId, StrategyTag};
use money::{Currency, Notional, Price, Size};
use orders::Scope as AccountScope;
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::policy::{
    CurrencyCaps, ExposureCaps, OrderKind, Period, Policies, Policy, PositionRule, Rate, RuleId,
};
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
    /// Limits checked at startup.
    pub capacity: CapacitySettings,
    /// The version recorded in every proof, so a decision names the rules it was made under.
    pub policy_version: u32,
    /// The rules; not empty.
    pub policies: Vec<PolicySettings>,
}

/// A rule that cannot be used. `rule` is its number.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidPolicy {
    #[error("risk.policies must not be empty")]
    Empty,
    #[error("risk.policies repeats rule {rule}")]
    DuplicateRule { rule: u32 },
    #[error("risk.policies[rule {rule}].{setting} is not valid")]
    Setting { rule: u32, setting: &'static str },
}

/// A number for one currency, which says how many decimal places it settles in.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CurrencyAmount {
    /// Currency code.
    pub currency: String,
    /// Decimal places the currency settles in.
    pub scale: u32,
    /// A decimal number as text, zero or above.
    pub amount: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PhaseKind {
    Continuous,
    ClosingAuction,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OrderKindSetting {
    Limit,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PositionRuleSetting {
    LongOnly,
    LongShort,
}

/// Caps on a rolling window. Amounts are decimal numbers as text.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PeriodSettings {
    /// Nanoseconds of the rolling window; positive, and kept by a usage window of the same scope.
    pub window: u64,
    /// The most quantity admitted per instrument in the window, this order included, as decimal
    /// text.
    pub quantity: String,
    /// The most absolute order value admitted per currency in the window; a currency not listed
    /// allows none.
    pub notional: Vec<CurrencyAmount>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RateSettings {
    /// Nanoseconds of the rolling window; positive, and kept by a usage window of the same scope.
    pub window: u64,
    /// The most admissions in the window, this one included.
    pub max: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ExposureSettings {
    /// The largest absolute endpoint of an instrument's possible position, from positions and
    /// reservations, as decimal text.
    pub quantity: String,
    /// The gross value cap per currency over positions and reservations; a currency not listed
    /// allows none.
    pub notional: Vec<CurrencyAmount>,
}

/// One rule. The scope fields are those of a window, see [`WindowSettings`].
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PolicySettings {
    /// The rule number, unique; named in every refusal it causes.
    pub rule: u32,
    /// What the rule covers; it needs the fields named for it, and no others.
    pub scope: ScopeKind,
    /// Venue id; for `account`.
    pub venue: Option<String>,
    /// Account id; for `account`.
    pub account: Option<String>,
    /// Strategy registration number; for `strategy`.
    pub strategy: Option<u16>,
    /// Instrument id; for `instrument`.
    pub instrument: Option<String>,
    /// The instruments the rule covers; an order for an instrument no rule covers is refused. Not
    /// empty.
    pub instruments: Vec<String>,
    /// The order kinds allowed; empty denies every order.
    pub allowed_order_types: Vec<OrderKindSetting>,
    /// The execution phases allowed; empty denies every order.
    pub allowed_phases: Vec<PhaseKind>,
    /// `long_only` keeps the position at or above zero even if every open sell fills; `long_short`
    /// allows a short one.
    pub position_rule: PositionRuleSetting,
    /// The largest absolute position per instrument, zero or above, as decimal text.
    pub max_position: String,
    /// The largest quantity of one order, zero or above, as decimal text.
    pub max_order_quantity: String,
    /// The largest absolute price times quantity of one order, per currency; a currency not listed
    /// allows none.
    pub max_order_notional: Vec<CurrencyAmount>,
    /// Caps on the quantity and value admitted in a rolling window, this order included.
    pub period: PeriodSettings,
    /// The largest absolute distance of a limit price from the reference price, zero or above, as
    /// decimal text.
    pub collar_distance: String,
    /// The most admissions in a rolling window, this one included.
    pub rate: RateSettings,
    /// Caps on the worst case of positions and reservations.
    pub max_exposure: ExposureSettings,
}

/// The `risk.capacity` settings.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapacitySettings {
    /// The most working-order reservations held at once; a full table refuses a new order.
    /// Positive.
    pub reservations: usize,
    /// The most strategy and instrument pairs with booked totals; positive.
    pub positions: usize,
    /// The usage windows, at most one per scope; may be empty.
    pub windows: Vec<WindowSettings>,
}

/// How wide a rule or a window is.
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
    /// What the window covers; it needs the fields named for it, and no others.
    pub scope: ScopeKind,
    /// Venue id; for `account`.
    pub venue: Option<String>,
    /// Account id; for `account`.
    pub account: Option<String>,
    /// Strategy registration number; for `strategy`.
    pub strategy: Option<u16>,
    /// Instrument id; for `instrument`.
    pub instrument: Option<String>,
    /// Nanoseconds an admission stays; the longest window that can be asked about. Positive.
    pub retention: u64,
    /// The most unexpired admissions; a full window refuses, nothing is evicted. Positive.
    pub entries: usize,
}

/// The scope a settings entry names: `kind` with exactly the fields it needs. None when a field
/// is missing, extra or not a valid id.
#[must_use]
pub fn scope_of(
    kind: ScopeKind,
    venue: &Option<String>,
    account: &Option<String>,
    strategy: Option<u16>,
    instrument: &Option<String>,
) -> Option<RiskScope> {
    match (kind, venue, account, strategy, instrument) {
        (ScopeKind::Node, None, None, None, None) => Some(RiskScope::Node),
        (ScopeKind::Account, Some(venue), Some(account), None, None) => {
            AccountScope::new(venue, account).map(RiskScope::Account).ok()
        }
        (ScopeKind::Strategy, None, None, Some(tag), None) => Some(RiskScope::Strategy(StrategyTag(tag))),
        (ScopeKind::Instrument, None, None, None, Some(instrument)) => {
            InstrumentId::new(instrument).map(RiskScope::Instrument).ok()
        }
        _ => None,
    }
}

impl WindowSettings {
    fn scope(&self, window: usize) -> Result<RiskScope, InvalidConfig> {
        scope_of(
            self.scope,
            &self.venue,
            &self.account,
            self.strategy,
            &self.instrument,
        )
        .ok_or(InvalidConfig::BadScope { window })
    }
}

fn amount(text: &str) -> Option<Decimal> {
    text.parse::<Decimal>()
        .ok()
        .filter(|value| !value.is_sign_negative())
}

fn caps(list: &[CurrencyAmount]) -> Option<CurrencyCaps> {
    let mut out = Vec::new();
    for item in list {
        let currency = Currency::new(&item.currency, item.scale).ok()?;
        if out.iter().any(|(held, _)| *held == currency) {
            return None;
        }
        out.push((currency, Notional::from_decimal(amount(&item.amount)?).ok()?));
    }
    Some(CurrencyCaps(out))
}

impl PolicySettings {
    fn policy(&self) -> Result<Policy, InvalidPolicy> {
        let bad = |setting| InvalidPolicy::Setting {
            rule: self.rule,
            setting,
        };
        let size = |text: &str, setting| {
            Size::from_decimal(amount(text).ok_or(bad(setting))?).map_err(|_| bad(setting))
        };
        let instruments = self
            .instruments
            .iter()
            .map(|id| InstrumentId::new(id).map_err(|_| bad("instruments")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Policy {
            rule: RuleId(self.rule),
            scope: scope_of(
                self.scope,
                &self.venue,
                &self.account,
                self.strategy,
                &self.instrument,
            )
            .ok_or(bad("scope"))?,
            instruments,
            order_kinds: self
                .allowed_order_types
                .iter()
                .map(|kind| match kind {
                    OrderKindSetting::Limit => OrderKind::Limit,
                })
                .collect(),
            phases: self
                .allowed_phases
                .iter()
                .map(|phase| match phase {
                    PhaseKind::Continuous => ExecutionPhase::Continuous,
                    PhaseKind::ClosingAuction => ExecutionPhase::ClosingAuction,
                })
                .collect(),
            position_rule: match self.position_rule {
                PositionRuleSetting::LongOnly => PositionRule::LongOnly,
                PositionRuleSetting::LongShort => PositionRule::LongShort,
            },
            max_position: size(&self.max_position, "max_position")?,
            max_order_quantity: size(&self.max_order_quantity, "max_order_quantity")?,
            max_order_notional: caps(&self.max_order_notional).ok_or(bad("max_order_notional"))?,
            period: Period {
                window: Duration::from_nanos(self.period.window),
                quantity: size(&self.period.quantity, "period.quantity")?,
                notional: caps(&self.period.notional).ok_or(bad("period.notional"))?,
            },
            collar_distance: Price::from_decimal(
                amount(&self.collar_distance).ok_or(bad("collar_distance"))?,
            )
            .map_err(|_| bad("collar_distance"))?,
            rate: Rate {
                window: Duration::from_nanos(self.rate.window),
                max: self.rate.max,
            },
            max_exposure: ExposureCaps {
                quantity: size(&self.max_exposure.quantity, "max_exposure.quantity")?,
                notional: caps(&self.max_exposure.notional).ok_or(bad("max_exposure.notional"))?,
            },
        })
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

impl Settings {
    /// The rules, checked against the capacities: each period and rate window must be kept by a
    /// usage window of the rule's scope.
    pub fn policies(&self) -> Result<Policies, PolicyError> {
        let config = self.config()?;
        let rules = self
            .policies
            .iter()
            .map(PolicySettings::policy)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Policies::new(self.policy_version, rules, &config)?)
    }
}

/// Why the settings give no rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error(transparent)]
    Config(#[from] InvalidConfig),
    #[error(transparent)]
    Policy(#[from] InvalidPolicy),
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
            r#"{"policy_version": 1, "policies": [], "capacity": {"reservations": 4, "positions": 2, "windows": [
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
                r#"{{"policy_version": 1, "policies": [], "capacity": {{"reservations": 1, "positions": 1, "windows": [{window}]}}}}"#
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
                r#"{"policy_version": 1, "policies": [], "capacity": {"reservations": 1, "positions": 1, "windows": [], "x": 1}}"#
            )
            .is_err()
        );
    }
}
