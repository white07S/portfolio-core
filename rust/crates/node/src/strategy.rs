//! The node's mapping of the strategy engine: its output over the strategy emitter, the codes of
//! its refusals and the saved form of its partition.

use bus::QueueFull;
use clock::Timestamp;
use ids::ClientOrderId;
use journal::wire::timestamp;
use orders::Status;
use serde::{Deserialize, Serialize};
use strategy_engine::{
    DecisionRecord, Hold, Intent, NoticeLevel, OrderFact, Output, Refusal, Saved, StrategyState, StrategyTag,
    timer_number,
};

use crate::wire::StatusDef;
use crate::{
    Chain, Code, Correlation, Persist, Reason, Restriction, Scope, Severity, StateRefused, StrategyEmitter,
};

/// The code a refusal is published under.
#[must_use]
pub const fn refusal_code(refusal: Refusal) -> Code {
    match refusal {
        Refusal::StrategyScope => Code::StrategyScope,
        Refusal::UnsupportedIntent => Code::UnsupportedIntent,
        Refusal::TradingHalted => Code::TradingHalted,
        Refusal::InvalidTimer => Code::InvalidTimer,
        Refusal::IntentExpired => Code::IntentExpired,
        Refusal::RecordDisabled => Code::RecordDisabled,
    }
}

/// The strategy's intents go on the bus as the chain's own intent type, which you convert from
/// the engine's. Its timers are the strategy timers of the node, numbered by
/// [`strategy_engine::timer_number`], and a hold or refusal is scoped to the strategy.
impl<C: Chain> Output for StrategyEmitter<'_, C>
where
    C::Intent: From<Intent>,
{
    type Error = QueueFull;

    fn intent(&mut self, intent: Intent) -> Result<(), QueueFull> {
        StrategyEmitter::intent(self, intent.into())
    }

    fn schedule_timer(
        &mut self,
        strategy: StrategyTag,
        local: u16,
        deadline: Timestamp,
    ) -> Result<(), QueueFull> {
        StrategyEmitter::schedule_timer(self, timer_number(strategy, local), deadline)
    }

    fn cancel_timer(&mut self, strategy: StrategyTag, local: u16) -> Result<(), QueueFull> {
        StrategyEmitter::cancel_timer(self, timer_number(strategy, local))
    }

    fn hold(&mut self, strategy: StrategyTag, hold: Hold) -> Result<(), QueueFull> {
        let restriction = match hold {
            Hold::ReduceOnly => Restriction::ReduceOnly,
            Hold::Halt => Restriction::Halt,
        };
        self.request_hold(Scope::Strategy(strategy), Reason::Strategy, restriction)
    }

    fn notice(
        &mut self,
        strategy: StrategyTag,
        level: NoticeLevel,
        order: Option<ClientOrderId>,
    ) -> Result<(), QueueFull> {
        let severity = match level {
            NoticeLevel::Info => Severity::Info,
            NoticeLevel::Warning => Severity::Warning,
        };
        self.notice(
            severity,
            Code::StrategyNotice,
            Scope::Strategy(strategy),
            Correlation {
                client_order_id: order,
                ..Correlation::default()
            },
        )
    }

    fn record(&mut self, strategy: StrategyTag, decision: DecisionRecord) -> Result<(), QueueFull> {
        self.strategy_record(crate::StrategyRecord { strategy, decision })
    }

    fn refused(
        &mut self,
        strategy: StrategyTag,
        refusal: Refusal,
        order: Option<ClientOrderId>,
    ) -> Result<(), QueueFull> {
        self.notice(
            Severity::Warning,
            refusal_code(refusal),
            Scope::Strategy(strategy),
            Correlation {
                client_order_id: order,
                ..Correlation::default()
            },
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedFact {
    client_order_id: ClientOrderId,
    #[serde(with = "StatusDef")]
    status: Status,
}

impl From<SavedFact> for OrderFact {
    fn from(fact: SavedFact) -> Self {
        Self {
            client_order_id: fact.client_order_id,
            status: fact.status,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
struct Deadline(#[serde(with = "timestamp")] Timestamp);

/// An optional deadline, `null` when there is none.
mod optional {
    use clock::Timestamp;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Deadline;

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Timestamp>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Deadline).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Timestamp>, D::Error> {
        Ok(Option::<Deadline>::deserialize(deserializer)?.map(|deadline| deadline.0))
    }
}

/// One optional deadline per timer.
mod each {
    use clock::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    use super::Deadline;

    pub(super) fn serialize<S: Serializer>(
        value: &[Option<Timestamp>],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(|timer| timer.map(Deadline)))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Option<Timestamp>>, D::Error> {
        Ok(Vec::<Option<Deadline>>::deserialize(deserializer)?
            .into_iter()
            .map(|timer| timer.map(|deadline| deadline.0))
            .collect())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedStrategy {
    tag: u16,
    state_schema_version: u32,
    state: Vec<u8>,
    #[serde(with = "each")]
    timers: Vec<Option<Timestamp>>,
    #[serde(with = "optional")]
    notification: Option<Timestamp>,
    /// Oldest first.
    pending: Vec<SavedFact>,
}

/// The strategy partition as plain data.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategySnapshot {
    strategies: Vec<SavedStrategy>,
}

fn saved(strategy: &SavedStrategy) -> Saved<'_, SavedFact> {
    Saved {
        tag: StrategyTag(strategy.tag),
        state_schema_version: strategy.state_schema_version,
        state: &strategy.state,
        timers: &strategy.timers,
        notification: strategy.notification,
        pending: &strategy.pending,
    }
}

impl Persist for StrategyState {
    type Data = StrategySnapshot;

    fn empty_data(&self) -> StrategySnapshot {
        StrategySnapshot {
            strategies: self
                .strategies()
                .map(|view| SavedStrategy {
                    tag: view.tag.0,
                    state_schema_version: view.state_schema_version,
                    state: Vec::with_capacity(view.state.len()),
                    timers: Vec::with_capacity(view.timers.len()),
                    notification: None,
                    pending: Vec::with_capacity(view.pending_capacity()),
                })
                .collect(),
        }
    }

    fn save(&self, data: &mut StrategySnapshot) {
        for (saved, view) in data.strategies.iter_mut().zip(self.strategies()) {
            saved.tag = view.tag.0;
            saved.state_schema_version = view.state_schema_version;
            saved.state.clear();
            saved.state.extend_from_slice(view.state);
            saved.timers.clear();
            saved.timers.extend_from_slice(view.timers);
            saved.notification = view.notification;
            saved.pending.clear();
            saved.pending.extend(view.pending().map(|fact| SavedFact {
                client_order_id: fact.client_order_id,
                status: fact.status,
            }));
        }
    }

    fn restore(&mut self, data: &StrategySnapshot) -> Result<(), StateRefused> {
        StrategyState::restore(self, data.strategies.iter().map(saved)).map_err(|_| StateRefused)
    }
}
