//! Which engines receive each input and fact, fixed before the first turn.

use bus::{Subscriber, SubscriberSet, SubscriptionsBuilder, UnknownTag};

use crate::{Engine, Fact, Input};

/// The kinds of input and fact an engine can subscribe to.
///
/// Intents, proofs, commands and hold requests are not here: each has one fixed consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    MarketInput,
    VenueInput,
    TimerInput,
    OperatorInput,
    ApprovalInput,
    LifecycleInput,
    DataFact,
    RejectedFact,
    OrderFact,
    PortfolioFact,
    TimerScheduledFact,
    TimerCancelledFact,
    HoldFact,
    CommandFact,
    ReconciliationFact,
    FindingFact,
    EvidenceFact,
    ApprovalFact,
    RecheckFact,
    QueryFact,
    ReportPendingFact,
    SweepFact,
    AccountingInput,
    FeeFact,
    MovementFact,
    ConversionFact,
    AdoptionFact,
    AccountingRefusedFact,
    BookReportFact,
    BookDifferenceFact,
    BreachFact,
    UnplacedFact,
    OperatorRefusedFact,
    RiskRefusedFact,
    TimerRearmedFact,
}

const TAGS: usize = Tag::TimerRearmedFact as usize + 1;

/// Delivery order: a subscriber's place is its position here.
const ORDER: [Engine; 7] = [
    Engine::Validators,
    Engine::Data,
    Engine::Strategy,
    Engine::Risk,
    Engine::Controls,
    Engine::Execution,
    Engine::Portfolio,
];

impl Tag {
    pub(crate) fn of_input(input: &Input) -> Self {
        match input {
            Input::Market(_) => Self::MarketInput,
            Input::Venue(_) => Self::VenueInput,
            Input::Timer(_) => Self::TimerInput,
            Input::Operator(_) => Self::OperatorInput,
            Input::Approval(_) => Self::ApprovalInput,
            Input::Lifecycle(_) => Self::LifecycleInput,
            Input::Accounting(_) => Self::AccountingInput,
        }
    }

    pub(crate) fn of_fact(fact: &Fact) -> Self {
        match fact {
            Fact::Data(_) => Self::DataFact,
            Fact::Rejected(_) => Self::RejectedFact,
            Fact::Breach { .. } => Self::BreachFact,
            Fact::Order(_) => Self::OrderFact,
            Fact::Portfolio(_) => Self::PortfolioFact,
            Fact::Fee(_) => Self::FeeFact,
            Fact::Movement(_) => Self::MovementFact,
            Fact::Conversion(_) => Self::ConversionFact,
            Fact::Adoption(_) => Self::AdoptionFact,
            Fact::AccountingRefused(_) => Self::AccountingRefusedFact,
            Fact::TimerScheduled(_) => Self::TimerScheduledFact,
            Fact::TimerCancelled(_) => Self::TimerCancelledFact,
            Fact::TimerRearmed(_) => Self::TimerRearmedFact,
            Fact::Hold(_) => Self::HoldFact,
            Fact::Command { .. } => Self::CommandFact,
            Fact::Reconciliation { .. } => Self::ReconciliationFact,
            Fact::Finding(_) => Self::FindingFact,
            Fact::Evidence(_) => Self::EvidenceFact,
            Fact::Approval(_) => Self::ApprovalFact,
            Fact::ApprovalRecheckFailed { .. } => Self::RecheckFact,
            Fact::Unplaced { .. } => Self::UnplacedFact,
            Fact::VenueQuery(_) => Self::QueryFact,
            Fact::ReportPending { .. } => Self::ReportPendingFact,
            Fact::Sweep { .. } => Self::SweepFact,
            Fact::BookReport(_) => Self::BookReportFact,
            Fact::BookDifference(_) => Self::BookDifferenceFact,
            Fact::OperatorRefused { .. } => Self::OperatorRefusedFact,
            Fact::RiskRefused { .. } => Self::RiskRefusedFact,
        }
    }
}

/// A subscription the node does not allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SubscriptionError {
    /// A strategy reacts only to accepted data, accounting facts and timers.
    #[error("a strategy cannot subscribe to {tag:?}")]
    NotForStrategy { tag: Tag },
    #[error(transparent)]
    UnknownTag(#[from] UnknownTag),
    #[error("{engine:?} has no place in the delivery order")]
    UnknownEngine { engine: Engine },
}

/// The subscriptions of a node. The order of the calls does not matter: every message reaches
/// its subscribers as validators, data, strategy, risk, controls, execution, portfolio.
#[derive(Debug, Default)]
pub struct Subscriptions(SubscriptionsBuilder<TAGS>);

impl Subscriptions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&mut self, tag: Tag, engine: Engine) -> Result<(), SubscriptionError> {
        let allowed = matches!(
            tag,
            Tag::DataFact
                | Tag::PortfolioFact
                | Tag::FeeFact
                | Tag::MovementFact
                | Tag::ConversionFact
                | Tag::TimerInput
                | Tag::TimerRearmedFact
        );
        if engine == Engine::Strategy && !allowed {
            return Err(SubscriptionError::NotForStrategy { tag });
        }
        let subscriber = ORDER
            .iter()
            .zip(0..)
            .find_map(|(candidate, place)| (*candidate == engine).then_some(place))
            .and_then(Subscriber::new)
            .ok_or(SubscriptionError::UnknownEngine { engine })?;
        Ok(self.0.subscribe(tag as usize, subscriber)?)
    }

    pub(crate) fn freeze(self) -> Frozen {
        Frozen(self.0.freeze())
    }
}

#[derive(Debug)]
pub(crate) struct Frozen(bus::Subscriptions<TAGS>);

impl Frozen {
    /// The engines subscribed to `tag`, in delivery order.
    pub(crate) fn engines(&self, tag: Tag) -> impl Iterator<Item = Engine> + use<> {
        // Every tag is below `TAGS`, so the lookup does not fail.
        let set: SubscriberSet = self.0.subscribers(tag as usize).unwrap_or_default();
        set.into_iter()
            .filter_map(|subscriber| ORDER.get(usize::from(subscriber.place())).copied())
    }
}
