//! The limits a decision is checked against: one record per rule, each with a scope.

use std::time::Duration;

use ids::{ExecutionPhase, InstrumentId};
use money::{Currency, Notional, Size};

use crate::config::{Config, InvalidPolicy};
use crate::reservation::{Owner, RiskScope};

/// The stable number of a rule. It is unique among the rules and names the rule in every
/// refusal that it causes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleId(pub u32);

/// The kind of order a rule allows. Only limit orders exist: an unbounded market price could not
/// be reserved or collared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderKind {
    Limit,
}

/// What a rule lets a position become.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionRule {
    /// The position stays at or above zero even if every open sell fills.
    LongOnly,
    /// Either sign, within the caps.
    LongShort,
}

/// An absolute amount for each currency. A currency that is not listed has no capacity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurrencyCaps(pub Vec<(Currency, Notional)>);

impl CurrencyCaps {
    #[must_use]
    pub fn get(&self, currency: Currency) -> Option<Notional> {
        self.0
            .iter()
            .find(|(held, _)| *held == currency)
            .map(|(_, cap)| *cap)
    }
}

/// Caps on the admissions of a rolling window `(now - window, now]`, this admission included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Period {
    pub window: Duration,
    /// Per instrument.
    pub quantity: Size,
    pub notional: CurrencyCaps,
}

/// How many admissions a rolling window may hold, this one included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    pub window: Duration,
    pub max: u32,
}

/// The worst case of positions and reservations together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExposureCaps {
    /// The larger absolute endpoint of an instrument's possible position, per instrument.
    pub quantity: Size,
    /// Gross value in each currency.
    pub notional: CurrencyCaps,
}

/// One rule: a scope, the instruments it covers, and the limits that apply within it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub rule: RuleId,
    pub scope: RiskScope,
    /// The instruments the rule covers; an order for another instrument is not covered by it.
    pub instruments: Vec<InstrumentId>,
    pub order_kinds: Vec<OrderKind>,
    pub phases: Vec<ExecutionPhase>,
    pub position_rule: PositionRule,
    /// Per instrument.
    pub max_position: Size,
    pub max_order_quantity: Size,
    pub max_order_notional: CurrencyCaps,
    pub period: Period,
    /// The largest absolute distance from the reference price, per instrument.
    pub collar_distance: money::Price,
    pub rate: Rate,
    pub max_exposure: ExposureCaps,
}

impl Policy {
    pub(crate) fn covers(&self, owner: &Owner) -> bool {
        owner.is_in(self.scope) && self.instruments.contains(&owner.instrument)
    }
}

const fn rank(scope: RiskScope) -> u8 {
    match scope {
        RiskScope::Node => 0,
        RiskScope::Account(_) => 1,
        RiskScope::Strategy(_) => 2,
        RiskScope::Instrument(_) => 3,
    }
}

/// All the rules, in the order they apply (by scope, node first, then by rule id), and the
/// version recorded in every proof they produce. Built once; nothing in it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policies {
    version: u32,
    rules: Vec<Policy>,
}

impl Policies {
    /// `config` must be the partition's configuration: every period and rate needs a usage
    /// window of the rule's scope that keeps it.
    pub fn new(version: u32, mut rules: Vec<Policy>, config: &Config) -> Result<Self, InvalidPolicy> {
        if rules.is_empty() {
            return Err(InvalidPolicy::Empty);
        }
        // A rule id names one rule across every scope, so refusals and proofs are unambiguous.
        let mut ids: Vec<RuleId> = rules.iter().map(|policy| policy.rule).collect();
        ids.sort();
        for pair in ids.windows(2) {
            if let [first, second] = pair
                && first == second
            {
                return Err(InvalidPolicy::DuplicateRule { rule: second.0 });
            }
        }
        rules.sort_by_key(|policy| (rank(policy.scope), policy.rule));
        for policy in &rules {
            let kept = |window: Duration| {
                config
                    .windows
                    .iter()
                    .any(|held| held.scope == policy.scope && held.retention >= window)
            };
            let invalid = |setting| InvalidPolicy::Setting {
                rule: policy.rule.0,
                setting,
            };
            if policy.instruments.is_empty() {
                return Err(invalid("instruments"));
            }
            if policy.period.window.is_zero() || !kept(policy.period.window) {
                return Err(invalid("period.window"));
            }
            if policy.rate.window.is_zero() || !kept(policy.rate.window) {
                return Err(invalid("rate.window"));
            }
        }
        Ok(Self { version, rules })
    }

    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The number of every rule, in the order the rules apply, so a register can be checked
    /// against the rules risk enforces.
    pub fn rule_ids(&self) -> impl Iterator<Item = RuleId> + '_ {
        self.rules.iter().map(|policy| policy.rule)
    }

    /// Whether a rule of the node or of `account` covers `instrument`. Without one, an order
    /// for it is refused: a strategy or instrument rule alone admits nothing.
    #[must_use]
    pub fn has_baseline(&self, account: orders::Scope, instrument: &InstrumentId) -> bool {
        self.rules.iter().any(|policy| {
            (policy.scope == RiskScope::Node || policy.scope == RiskScope::Account(account))
                && policy.instruments.contains(instrument)
        })
    }

    pub(crate) fn rules(&self) -> impl Iterator<Item = &Policy> {
        self.rules.iter()
    }

    pub(crate) fn covering<'a>(&'a self, owner: &'a Owner) -> impl Iterator<Item = &'a Policy> {
        self.rules.iter().filter(|policy| policy.covers(owner))
    }
}
