//! What a node of a run is built from, in the form the journal's manifest keeps it.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use clock::Timestamp;
use controls_engine::Detector;
use data_engine::{DataConfig, Revision};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, StrategyTag, VenueId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use journal::{BuildId, Journal, Manifest, ManifestData, ManifestId, Snapshots, StreamId};
use market_data::SourceTag;
use money::Currency;
use node::{Node, NodeConfig, Production, ProductionChain, StateConfig};
use node_runtime::{RestoreFailure, RestoreFrom, restore};
use risk_engine::Policies;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strategy_engine::Strategy;
use timers::{BarIntervals, BarScheduleId, Calendar, Interval, Listing, PhaseIntervals, SessionIntervals};

/// The manifest of a run's journal: the settings the node was built from.
pub type RunManifest = Manifest<NodeSettings, Vec<RevisionSettings>, CalendarSettings, (), ()>;

/// A setting that no node can be built from. `setting` names it.
#[derive(Debug, thiserror::Error)]
#[error("{setting}: {source}")]
pub struct SetupError {
    pub setting: &'static str,
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

/// Why a journal was not replayed.
#[derive(Debug, thiserror::Error)]
pub enum ReplayRefused {
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error(transparent)]
    Restore(#[from] RestoreFailure),
}

pub(crate) trait Setting<T> {
    fn setting(self, setting: &'static str) -> Result<T, SetupError>;
}

impl<T, E: Into<Box<dyn std::error::Error + Send + Sync>>> Setting<T> for Result<T, E> {
    fn setting(self, setting: &'static str) -> Result<T, SetupError> {
        self.map_err(|source| SetupError {
            setting,
            source: source.into(),
        })
    }
}

/// An engine's section, read by that engine's own settings type, which refuses unknown keys.
pub(crate) fn section<T: DeserializeOwned>(value: &Value, setting: &'static str) -> Result<T, SetupError> {
    T::deserialize(value).setting(setting)
}

/// The capacities and timer settings of the node itself, as `node::NodeConfig` and
/// `node::StateConfig` take them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeCapacities {
    pub messages: usize,
    pub outputs: usize,
    pub timers: usize,
    pub timer_burst_limit: Option<NonZeroU32>,
    /// Nanoseconds.
    pub timer_late_after: u64,
}

/// What the node and its chain are composed with. Each engine's section is kept exactly as it
/// was given, and is read by that engine's own settings type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSettings {
    pub node: NodeCapacities,
    /// The source tag of the audit log's monitor; `None` while the audit log is off. A run has
    /// no monitor, so with one the start-up hold is never released.
    pub audit_monitor: Option<u16>,
    pub data: Value,
    pub strategy: Value,
    /// The risk policies are part of this section.
    pub risk: Value,
    pub controls: Value,
    pub execution: Value,
    pub portfolio: Value,
}

/// One instrument definition. Amounts are decimal numbers as text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstrumentSettings {
    pub id: String,
    #[serde(with = "journal::wire::decimal")]
    pub tick: Decimal,
    #[serde(with = "journal::wire::decimal")]
    pub lot: Decimal,
    #[serde(with = "journal::wire::decimal")]
    pub min_notional: Decimal,
    pub currency: String,
    /// Decimal places the currency settles in.
    pub scale: u32,
    /// Whether the price may be zero or negative.
    pub any_price_sign: bool,
    /// The tiered grid, as `TickTable::parse` reads it, such as `0:0.01`.
    pub ticks: String,
}

/// The instrument definitions of one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionSettings {
    pub revision: u32,
    pub instruments: Vec<InstrumentSettings>,
}

/// The half-open interval `[start, end)`, in nanoseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Span {
    pub start: i64,
    pub end: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSettings {
    pub id: u64,
    pub intervals: Vec<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListingSettings {
    pub venue: String,
    pub instrument: String,
    pub session: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarScheduleSettings {
    pub id: u64,
    pub session: u64,
    pub bars: Vec<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseSettings {
    pub session: u64,
    pub occurrence: u64,
    pub phase: ExecutionPhase,
    pub execution: Span,
    pub entry: Span,
    pub cut_off: i64,
}

/// The trading calendar, as `timers::Calendar` takes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalendarSettings {
    pub version: u64,
    pub coverage: Span,
    pub sessions: Vec<SessionSettings>,
    pub listings: Vec<ListingSettings>,
    pub bar_schedules: Vec<BarScheduleSettings>,
    pub phases: Vec<PhaseSettings>,
}

fn interval(span: Span) -> Interval {
    Interval {
        start: Timestamp::from_unix_nanos(span.start),
        end: Timestamp::from_unix_nanos(span.end),
    }
}

fn intervals(spans: &[Span]) -> Vec<Interval> {
    spans.iter().copied().map(interval).collect()
}

impl CalendarSettings {
    pub(crate) fn calendar(&self) -> Result<Calendar, SetupError> {
        let sessions = self
            .sessions
            .iter()
            .map(|session| SessionIntervals {
                id: SessionId::new(session.id),
                intervals: intervals(&session.intervals),
            })
            .collect();
        let listings = self
            .listings
            .iter()
            .map(|listing| {
                Ok(Listing {
                    venue: VenueId::new(&listing.venue).setting("calendar.listings.venue")?,
                    instrument: InstrumentId::new(&listing.instrument)
                        .setting("calendar.listings.instrument")?,
                    session: SessionId::new(listing.session),
                })
            })
            .collect::<Result<_, SetupError>>()?;
        let bars = self
            .bar_schedules
            .iter()
            .map(|schedule| BarIntervals {
                id: BarScheduleId::new(schedule.id),
                session: SessionId::new(schedule.session),
                intervals: intervals(&schedule.bars),
            })
            .collect();
        let phases = self
            .phases
            .iter()
            .map(|phase| PhaseIntervals {
                id: PhaseId {
                    session: SessionId::new(phase.session),
                    occurrence: phase.occurrence,
                    phase: phase.phase,
                },
                execution: interval(phase.execution),
                entry: interval(phase.entry),
                cut_off: Timestamp::from_unix_nanos(phase.cut_off),
            })
            .collect();
        Calendar::new(self.version, interval(self.coverage), sessions, listings)
            .and_then(|calendar| calendar.with_bars(bars))
            .and_then(|calendar| calendar.with_phases(phases))
            .setting("calendar")
    }
}

impl RevisionSettings {
    pub(crate) fn revision(&self) -> Result<Revision, SetupError> {
        let instruments = self
            .instruments
            .iter()
            .map(|given| {
                let currency = Currency::new(&given.currency, given.scale).setting("definitions.currency")?;
                let sign = if given.any_price_sign {
                    PriceSign::Any
                } else {
                    PriceSign::Positive
                };
                Ok(Instrument {
                    id: InstrumentId::new(&given.id).setting("definitions.id")?,
                    spec: InstrumentSpec::new(given.tick, given.lot, given.min_notional, currency, sign)
                        .setting("definitions")?,
                    tick_table: TickTable::parse(&given.ticks).setting("definitions.ticks")?,
                })
            })
            .collect::<Result<_, SetupError>>()?;
        Ok(Revision {
            revision: self.revision,
            instruments: InstrumentSet::new(instruments).setting("definitions")?,
        })
    }
}

/// Everything a node of a run is built from. [`Self::manifest`] is what its journal records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSetup {
    pub settings: NodeSettings,
    pub definitions: Vec<RevisionSettings>,
    pub calendar: CalendarSettings,
}

impl NodeSetup {
    /// The setup a journal's manifest recorded.
    #[must_use]
    pub fn from_manifest(manifest: &RunManifest) -> Self {
        let data = manifest.data();
        Self {
            settings: data.configuration.clone(),
            definitions: data.definitions.clone(),
            calendar: data.calendar.clone(),
        }
    }

    /// The manifest of a journal written by a node of this setup. `strategy_id` names the
    /// strategy implementations and their version, `build_id` the program.
    #[must_use]
    pub fn manifest(
        &self,
        stream: StreamId,
        manifest: ManifestId,
        strategy_id: BuildId,
        build_id: BuildId,
    ) -> RunManifest {
        Manifest::new(
            stream,
            manifest,
            ManifestData {
                configuration: self.settings.clone(),
                definitions: self.definitions.clone(),
                calendar: self.calendar.clone(),
                initial_balances: (),
                strategy_id,
                build_id,
                initial_counters: (),
            },
        )
    }

    pub(crate) fn data(&self) -> Result<data_engine::Settings, SetupError> {
        section(&self.settings.data, "data")
    }

    pub(crate) fn portfolio(&self) -> Result<portfolio_engine::Settings, SetupError> {
        section(&self.settings.portfolio, "portfolio")
    }

    /// The one book of a run and its venue and account.
    pub(crate) fn book(&self) -> Result<(orders::Scope, portfolio_engine::BookSettings), SetupError> {
        let [book]: [_; 1] = self
            .portfolio()?
            .books
            .try_into()
            .map_err(|_| "a run has exactly one book")
            .setting("portfolio.books")?;
        let scope =
            orders::Scope::new(book.venue.as_str(), book.account.as_str()).setting("portfolio.books")?;
        Ok((scope, book))
    }

    fn policies(&self) -> Result<(risk_engine::Config, Policies), SetupError> {
        let risk: risk_engine::Settings = section(&self.settings.risk, "risk")?;
        Ok((risk.config().setting("risk")?, risk.policies().setting("risk")?))
    }

    /// Replays a run's journal on a node of this setup, up to its committed end. The manifest
    /// the journal must record is made from the same setup the node and chain are composed
    /// from, so a journal of other settings does not start. `strategies` and `detectors` are as
    /// [`crate::Backtest`] takes them; `runtime`, `strategy_id` and `build_id` are the run's.
    ///
    /// # Errors
    /// A setting that an engine or the node refuses, or a journal that
    /// [`node_runtime::restore`] refuses: another manifest, or a turn that comes out
    /// differently.
    #[allow(clippy::too_many_arguments, reason = "what a manifest and a node are made of")]
    pub async fn replay<S: Strategy, J: Journal + Snapshots>(
        &self,
        journal: &mut J,
        strategies: Vec<(StrategyTag, S)>,
        detectors: &[Arc<dyn Detector>],
        runtime: &node_runtime::Config,
        strategy_id: BuildId,
        build_id: BuildId,
        from: RestoreFrom,
    ) -> Result<(Node<ProductionChain>, Production<S>), ReplayRefused> {
        let (node, chain) = self.compose(strategies, detectors)?;
        let expected = self.manifest(runtime.stream, runtime.manifest, strategy_id, build_id);
        Ok(restore(node, chain, journal, &expected, runtime, from).await?)
    }

    /// A new node and its production chain.
    pub(crate) fn compose<S: Strategy>(
        &self,
        strategies: Vec<(StrategyTag, S)>,
        detectors: &[Arc<dyn Detector>],
    ) -> Result<(Node<ProductionChain>, Production<S>), SetupError> {
        let calendar = self.calendar.calendar()?;
        let revisions = self
            .definitions
            .iter()
            .map(RevisionSettings::revision)
            .collect::<Result<Vec<_>, _>>()?;
        let (risk, policies) = self.policies()?;
        let controls: controls_engine::Settings = section(&self.settings.controls, "controls")?;
        let (controls, emitters) = controls
            .config(&policies, detectors)
            .setting("controls")?
            .issue_emitters();
        let capacities = &self.settings.node;
        let state = StateConfig {
            timers: capacities.timers,
            calendars: vec![calendar.clone()].into(),
            data: DataConfig {
                settings: self.data()?,
                revisions: revisions.into(),
                calendar: Arc::new(calendar),
            },
            strategy: section(&self.settings.strategy, "strategy")?,
            risk,
            controls,
            execution: section(&self.settings.execution, "execution")?,
            portfolio: self.portfolio()?,
        };
        let chain = Production::try_new(
            &state,
            emitters,
            policies,
            strategies,
            self.settings.audit_monitor.map(SourceTag::new),
        )
        .setting("node")?;
        let node = Node::try_new(NodeConfig {
            messages: capacities.messages,
            outputs: capacities.outputs,
            timer_burst_limit: capacities.timer_burst_limit,
            timer_late_after: Duration::from_nanos(capacities.timer_late_after),
            subscriptions: Production::<S>::subscriptions().setting("node")?,
            state,
        })
        .setting("node")?;
        Ok((node, chain))
    }
}
