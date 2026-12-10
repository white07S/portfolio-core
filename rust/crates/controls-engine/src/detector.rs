//! Read-only detectors that can only find: the trait an application implements, the closed set of
//! inputs it is given and the bounded findings it returns. Nothing here can place or release a
//! hold, build a clearance or send an order; controls validates each finding and owns what follows.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use clock::Timestamp;
use data_engine::{Admitted, DataState, QualityChange, Stream, StreamKey, Unusable};
use ids::{ClientOrderId, InstrumentId};
use money::{Price, Size};
use orders::Status;
use portfolio_engine::PortfolioChange;
use risk_engine::{Owner, RiskScope};
use rust_decimal::Decimal;
use timers::BarSchedule;

use crate::comparison::{Comparison, PriceComparison};
use crate::hold::{Hold, ReleaseRule, Restriction};
use crate::register::ControlId;

/// The facts a detector can subscribe to. Its own timer firings need no subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactKind {
    Data,
    Quality,
    Accounting,
    Order,
    Control,
}

impl FactKind {
    pub(crate) const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// A change of one order, with whose order it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderFact {
    pub owner: Owner,
    pub client_order_id: ClientOrderId,
    pub status: Status,
    pub filled: Size,
}

/// One input of a detector. The set is closed.
#[derive(Debug, Clone, Copy)]
pub enum Fact<'a> {
    /// An accepted observation.
    Data(&'a Admitted),
    /// A stream's quality changed with time.
    Quality(&'a QualityChange),
    /// A booked fill.
    Accounting(&'a PortfolioChange),
    Order(&'a OrderFact),
    /// A hold was placed, updated or released.
    Control(&'a Hold),
    /// The detector's own timer fired; `scheduled_at` is the deadline it was armed for.
    Timer {
        scheduled_at: Timestamp,
    },
}

impl Fact<'_> {
    pub(crate) fn kind(&self) -> Option<FactKind> {
        match self {
            Self::Data(_) => Some(FactKind::Data),
            Self::Quality(_) => Some(FactKind::Quality),
            Self::Accounting(_) => Some(FactKind::Accounting),
            Self::Order(_) => Some(FactKind::Order),
            Self::Control(_) => Some(FactKind::Control),
            Self::Timer { .. } => None,
        }
    }

    /// Whether the fact concerns something one of `scopes` covers. Market data belongs to an
    /// instrument, so only the node's or that instrument's scope sees it.
    pub(crate) fn is_in(&self, scopes: &[RiskScope]) -> bool {
        let covered = |matches: &dyn Fn(RiskScope) -> bool| {
            scopes
                .iter()
                .any(|scope| *scope == RiskScope::Node || matches(*scope))
        };
        match self {
            Self::Data(admitted) => {
                let instrument = admitted.observation.value.header().instrument;
                covered(&|scope| scope == RiskScope::Instrument(instrument))
            }
            Self::Quality(change) => {
                covered(&|scope| scope == RiskScope::Instrument(change.stream.instrument))
            }
            Self::Accounting(change) => covered(&|scope| {
                scope == RiskScope::Account(change.scope) || scope == RiskScope::Instrument(change.instrument)
            }),
            Self::Order(fact) => covered(&|scope| fact.owner.is_in(scope)),
            Self::Control(hold) => {
                hold.key.scope() == RiskScope::Node || covered(&|scope| scope == hold.key.scope())
            }
            Self::Timer { .. } => true,
        }
    }
}

/// The market data of the instruments a detector's scopes cover, to read.
#[derive(Debug, Clone, Copy)]
pub struct ScopedData<'a> {
    data: &'a DataState,
    scopes: &'a [RiskScope],
}

impl<'a> ScopedData<'a> {
    pub(crate) fn new(data: &'a DataState, scopes: &'a [RiskScope]) -> Self {
        Self { data, scopes }
    }

    fn covers(&self, instrument: InstrumentId) -> bool {
        self.scopes
            .iter()
            .any(|scope| *scope == RiskScope::Node || *scope == RiskScope::Instrument(instrument))
    }

    /// The stream, if its instrument is within the detector's scopes.
    #[must_use]
    pub fn stream(&self, key: &StreamKey) -> Option<Stream<'a>> {
        self.covers(key.instrument)
            .then(|| self.data.stream(key))
            .flatten()
    }

    /// The bars the calendar expects of a bar stream within the detector's scopes.
    #[must_use]
    pub fn expected_bars(&self, key: &StreamKey) -> Option<&'a BarSchedule> {
        self.covers(key.instrument)
            .then(|| self.data.expected_bars(key))
            .flatten()
    }

    /// The instrument's reference price at `now`; `None` outside the detector's scopes.
    #[must_use]
    pub fn reference(&self, instrument: &InstrumentId, now: Timestamp) -> Option<Result<Price, Unusable>> {
        self.covers(*instrument)
            .then(|| self.data.reference(instrument, now))
    }
}

/// What a detector sees. It has no write handle, proof constructor, port, clock or strategy
/// emitter. Only the engine builds one.
#[derive(Debug)]
#[non_exhaustive]
pub struct Context<'a> {
    pub now: Timestamp,
    /// The immutable parameters of the registration.
    pub parameters: &'a BTreeMap<String, String>,
    pub scopes: &'a [RiskScope],
    pub data: ScopedData<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

/// A condition found at a scope, with its evidence. All of it is fixed-size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finding {
    pub scope: RiskScope,
    pub severity: Severity,
    /// The detector's own stable reason number.
    pub reason: u16,
    /// The restriction asked for; at most the one registered.
    pub restriction: Restriction,
    /// The values observed, `None` where one was missing.
    pub observed: [Option<Decimal>; 2],
    /// The limit they were judged against.
    pub limit: Option<Decimal>,
    /// What was compared, when the finding is about a pair of bars.
    pub comparison: Option<Comparison>,
}

/// What one evaluation concluded about a scope and reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Found(Finding),
    /// A reevaluation no longer finds it. This is evidence for a condition release, never
    /// permission to release an operator's hold.
    ConditionCleared {
        scope: RiskScope,
        reason: u16,
    },
}

/// The bounded list a detector writes its outcomes to.
#[derive(Debug)]
pub struct Findings<'a> {
    outcomes: &'a mut Vec<Outcome>,
    limit: usize,
    full: bool,
}

impl<'a> Findings<'a> {
    pub(crate) fn new(outcomes: &'a mut Vec<Outcome>, limit: usize) -> Self {
        outcomes.clear();
        Self {
            outcomes,
            limit,
            full: false,
        }
    }

    /// Adds an outcome.
    ///
    /// # Errors
    /// [`DetectorFault`] past the registered maximum. The turn fails even if it is ignored.
    pub fn push(&mut self, outcome: Outcome) -> Result<(), DetectorFault> {
        if self.outcomes.len() >= self.limit {
            self.full = true;
            return Err(DetectorFault);
        }
        self.outcomes.push(outcome);
        Ok(())
    }

    /// How many more outcomes this evaluation may add.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.outcomes.len())
    }

    pub(crate) fn is_full(&self) -> bool {
        self.full
    }
}

/// A detector gave up. The turn is rolled back; a control is never silently skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the detector failed")]
pub struct DetectorFault;

/// A detector implementation: code only. Its state is the bytes the partition keeps for it, so an
/// evaluation depends on its context, input and those bytes alone.
///
/// The compiler does not keep an implementation from reading a clock or the network; contract
/// tests and review do.
///
/// It has nothing to write through:
///
/// ```compile_fail,E0609
/// fn hold(context: &controls_engine::Context<'_>) {
///     let _ = context.emitter;
/// }
/// ```
pub trait Detector: Send + Sync {
    /// The stable name it is registered by.
    fn name(&self) -> &str;
    /// The implementation version, which its register entry names.
    fn version(&self) -> u32;
    fn evaluate(
        &self,
        context: &Context<'_>,
        fact: Fact<'_>,
        state: &mut [u8],
        out: &mut Findings<'_>,
    ) -> Result<(), DetectorFault>;

    /// When the detector's timer should next fire, for a detector driven by its own deadlines
    /// instead of a register period. It is asked when no timer is armed and after each
    /// evaluation of a detector without a period; a later answer replaces the armed timer. The
    /// time must not be earlier than `context.now`. `None` asks for nothing.
    fn deadline(&self, context: &Context<'_>, state: &mut [u8]) -> Result<Option<Timestamp>, DetectorFault> {
        let _ = (context, state);
        Ok(None)
    }
}

/// One detector as the application registers it. Its id is that of its register entry, which
/// holds the version, the owner, the test evidence and the timer period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub control: ControlId,
    pub implementation: String,
    pub scopes: Vec<RiskScope>,
    pub subscriptions: Vec<FactKind>,
    pub parameters: BTreeMap<String, String>,
    pub state_schema_version: u32,
    /// The most restrictive hold its findings may ask for.
    pub restriction: Restriction,
    /// How the holds of its findings are released.
    pub release: ReleaseRule,
    /// Zero for the built-in price comparison, which sizes its own.
    pub state_bytes: usize,
    pub max_findings: usize,
    /// The parameters of the built-in [`crate::CROSS_SOURCE`] detector; `None` for any other.
    pub price_comparison: Option<PriceComparison>,
}

/// A registration that cannot be activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidDetector {
    #[error("detector {} is registered twice", .0.0)]
    Duplicate(ControlId),
    #[error("detector {} needs a detective register entry that controls enforces", .0.0)]
    NotRegistered(ControlId),
    #[error("detector {} has no implementation of the registered name and version", .0.0)]
    NoImplementation(ControlId),
    #[error("detector {} needs a scope, a subscription or timer, and a finding capacity", .0.0)]
    Incomplete(ControlId),
    /// The built-in price comparison and its parameters go together, and need: two distinct
    /// sources, a nonnegative threshold, room for a pending pair and two findings, a scope that
    /// covers the instrument, a `data` subscription and an `on_fact` register entry of its
    /// version.
    #[error("detector {} is not a valid price comparison", .0.0)]
    Comparison(ControlId),
}

#[derive(Clone)]
pub(crate) struct Entry {
    pub(crate) control: ControlId,
    pub(crate) version: u32,
    pub(crate) period: Option<std::time::Duration>,
    pub(crate) scopes: Arc<[RiskScope]>,
    pub(crate) subscriptions: u8,
    pub(crate) parameters: Arc<BTreeMap<String, String>>,
    pub(crate) state_schema_version: u32,
    pub(crate) restriction: Restriction,
    pub(crate) release: ReleaseRule,
    pub(crate) state_bytes: usize,
    pub(crate) max_findings: usize,
    pub(crate) code: Arc<dyn Detector>,
}

impl fmt::Debug for Entry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Entry")
            .field("control", &self.control)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}
