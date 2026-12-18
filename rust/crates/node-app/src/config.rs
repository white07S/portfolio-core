use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, VenueId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use rust_decimal::Decimal;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use timers::{BarIntervals, BarScheduleId, Calendar, Interval, Listing, PhaseIntervals, SessionIntervals};
use zeroize::Zeroizing;

use crate::opening::Opening;
use crate::{accounting, facts, inbound, queries, relay};

pub(crate) mod chain;
#[cfg(test)]
mod opening_tests;
pub(crate) mod reader;
#[cfg(test)]
mod replay_tests;

/// A configuration failure. Diagnostics identify settings without including their values.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read the configuration document")]
    Read(std::io::ErrorKind),
    #[error("invalid configuration at {0}")]
    Document(String),
    #[error("invalid or inconsistent setting: {0}")]
    Invalid(&'static str),
    #[error("missing, empty or unprotected secret for {0}")]
    Secret(&'static str),
    /// The adoptions file is refused. Names the fault and its line, nothing of a row.
    #[error(transparent)]
    Adoptions(accounting_file::AdoptionsStartError),
}

use ConfigError::Invalid;
pub(crate) type Result<T> = std::result::Result<T, ConfigError>;

/// Validated settings. Construction reads secret references but retains no resolved credentials.
/// With `adoptions` it reads that file, once, and keeps its rows.
pub struct Config {
    document: Document,
    limits: journal::Limits,
    pub(crate) manifest: chain::Manifest,
    pub(crate) publication: Option<(contracts::Source, contracts::Subject)>,
    data: data_engine::DataConfig,
    risk: risk_engine::Config,
    controls: controls_engine::Config,
    /// The adoptions of the file in its order, the rows the manifest's digest names.
    adoptions: Vec<portfolio::Adoption>,
}

impl Config {
    /// Read a JSON document. All relative references use the process working directory.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|error| ConfigError::Read(error.kind()))?;
        Self::from_document(&bytes)
    }

    /// Check a complete document without starting any tasks or connecting to a service.
    pub fn from_document(bytes: &[u8]) -> Result<Self> {
        let mut decoder = serde_json::Deserializer::from_slice(bytes);
        let mut document: Document = serde_path_to_error::deserialize(&mut decoder).map_err(|error| {
            let path = error.path();
            let detail = error.inner().to_string();
            // Only field errors name keys alone. Other Serde errors can include the value.
            if detail.starts_with("missing field `")
                || detail.starts_with("duplicate field `")
                || detail.starts_with("unknown field `")
            {
                ConfigError::Document(format!("{path}: {detail}"))
            } else {
                ConfigError::Document(path.to_string())
            }
        })?;
        decoder
            .end()
            .map_err(|_| ConfigError::Document("document".into()))?;
        // Serde rejects duplicate struct fields, but free-form maps (e.g. parameters)
        // replace earlier entries. Check the original bytes before trusting those maps.
        serde_json::from_slice::<Unique>(bytes).map_err(|e| ConfigError::Document(e.to_string()))?;
        document.strategy.registrations.sort_by_key(|r| r.tag);
        document.validate(bytes)
    }

    /// The runner's settings for the data-only entry points.
    pub(crate) fn runtime(&self) -> Result<(node_runtime::Config, NonZeroUsize)> {
        if !self.registrations().is_empty() {
            return Err(Invalid("strategy.registrations/node.orders"));
        }
        self.drive()
    }

    /// The runner's settings for the full profile's entry points. Each registration is of one
    /// account: risk attributes a position by strategy and instrument, not by account, so one of
    /// several accounts could reduce one account's position against another's lots.
    pub(crate) fn full(&self) -> Result<(node_runtime::Config, NonZeroUsize)> {
        let registrations = self.registrations();
        if registrations.is_empty() {
            return Err(Invalid("strategy.registrations"));
        }
        if registrations.iter().any(|r| r.accounts.len() > 1) {
            return Err(Invalid("strategy.registrations.accounts"));
        }
        self.drive()
    }

    /// The runner's settings for either profile. There is no order transport: shadow only.
    pub(crate) fn drive(&self) -> Result<(node_runtime::Config, NonZeroUsize)> {
        if self.document.node.orders != Orders::Shadow {
            return Err(Invalid("strategy.registrations/node.orders"));
        }
        let n = &self.document.node;
        let runtime = node_runtime::Config {
            stream: self.manifest.stream_id(),
            manifest: self.manifest.manifest_id(),
            source: node::SourceTag::new(n.runtime_source),
            limits: self.limits,
            ingress: n.ingress.try_into().map_err(|_| Invalid("node.ingress"))?,
        };
        Ok((
            runtime,
            n.dispatch.try_into().map_err(|_| Invalid("node.dispatch"))?,
        ))
    }

    /// What the full profile admits from its publishers.
    fn admitted(&self) -> Result<facts::Admitted> {
        let d = &self.document;
        let [connector, approvals, operators] = inbound::publishers(
            d.consumer().ok_or(Invalid("facts"))?,
            d.approval.as_ref().ok_or(Invalid("approval"))?,
            d.operator.as_ref().ok_or(Invalid("operator"))?,
        )?
        .map(node::SourceTag::new);
        let scopes = d
            .portfolio
            .books
            .iter()
            .map(|book| orders::Scope::new(book.venue.as_str(), book.account.as_str()))
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| Invalid("portfolio.books"))?;
        let (instruments, cash) = self.market()?;
        Ok(facts::Admitted {
            connector,
            approvals,
            operators,
            scopes,
            instruments,
            cash,
        })
    }

    /// What the connector's records are read against: the instruments and the currencies of
    /// the books' opening cash.
    fn market(&self) -> Result<(InstrumentSet, Vec<money::Currency>)> {
        let instruments = selected_instruments(&self.data)?;
        let cash = self
            .document
            .portfolio
            .books
            .iter()
            .flat_map(|book| &book.opening_cash)
            .map(|cash| {
                money::Currency::new(&cash.currency, cash.scale)
                    .map_err(|_| Invalid("portfolio.books.opening_cash"))
            })
            .collect::<Result<_>>()?;
        Ok((instruments, cash))
    }

    pub(crate) fn left_out(&self) -> Vec<crate::LeftOutStatus> {
        self.document
            .portfolio
            .books
            .iter()
            .flat_map(|book| {
                let scope = orders::Scope::from_ids(book.venue, book.account);
                book.left_out
                    .iter()
                    .map(move |&entry| crate::LeftOutStatus::new(scope, entry))
            })
            .collect()
    }

    /// What the full profile's venue queries are started from. A data-only node asks none.
    pub(crate) fn queries(&self) -> Result<Option<queries::Bindings<'_>>> {
        let d = &self.document;
        let Some((client, source)) = d.orders_client.as_ref().zip(d.node.query_source) else {
            return Ok(None);
        };
        let (instruments, cash) = self.market()?;
        Ok(Some(queries::Bindings {
            client,
            instruments,
            cash,
            source: node::SourceTag::new(source),
        }))
    }

    /// The full profile's inbound over `broker`, and the failed attempts that park a delivery.
    pub(crate) fn facts<B: facts_nats::Broker>(
        &self,
        broker: B,
    ) -> Result<(facts_nats::FactsInbound<B, facts::Translate>, NonZeroU32)> {
        let settings = self.document.consumer().ok_or(Invalid("facts"))?;
        let admitted = self.admitted()?;
        let inbound = facts_nats::FactsInbound::new(
            settings,
            broker,
            Box::new(move |from, envelope: &contracts::Envelope| admitted.translate(from, envelope))
                as facts::Translate,
        )
        .map_err(|e| ConfigError::Document(e.to_string()))?;
        let attempts = settings
            .max_deliveries()
            .map_err(|e| ConfigError::Document(e.to_string()))?;
        Ok((inbound, attempts))
    }

    /// The full profile's broker settings. A data-only node has none.
    pub(crate) fn inbound(&self) -> Option<&facts_nats::ReaderSettings> {
        self.document.facts.as_ref()
    }

    /// The full profile's signed endpoints. A data-only node has none.
    pub(crate) fn signed(&self) -> Option<(&approval_http::Settings, &operator_http::Settings)> {
        self.document
            .approval
            .as_ref()
            .zip(self.document.operator.as_ref())
    }

    pub(crate) fn notify(&self) -> Option<&notify_http::Settings> {
        self.document.notify.as_ref()
    }

    /// What a run is assembled from, under the runner's settings of its profile.
    pub(crate) fn startup(&self, runtime: node_runtime::Config) -> Result<crate::start::Settings<'_>> {
        let d = &self.document;
        let publication = d
            .publication
            .as_ref()
            .zip(self.publication.as_ref())
            .map(|(p, (_, subject))| p.settings(subject, d.consumer()))
            .transpose()?;
        let n = &d.node;
        Ok(crate::start::Settings {
            runtime,
            inputs: crate::data::Settings {
                data: &self.data,
                client: &d.data_client,
                closes: d.closes.as_ref(),
                detectors: &d.controls.detectors,
                session: &d.session,
                session_peer_uid: n.session_peer_uid,
            },
            projections: d.projections.clone(),
            audit_source: node::SourceTag::new(n.audit_source),
            interval: n.audit_interval_secs,
            shutdown: Duration::from_secs(n.shutdown_secs.get()),
            current: n.current.resolve("node.current")?,
            audit: n.audit.resolve("node.audit")?,
            publication,
        })
    }

    /// The calendar settings carry no execution phases, without which controls clears no
    /// order. Give each session one continuous phase, its whole time, for a test that trades.
    #[cfg(test)]
    pub(crate) fn add_continuous_phases(&mut self) {
        let sessions = self.document.node.calendars.last().unwrap().schedules.iter();
        let phases = sessions
            .flat_map(|schedule| {
                schedule.bars.iter().zip(1..).map(|(bar, occurrence)| {
                    let span = bar.interval();
                    timers::PhaseIntervals {
                        id: orders::PhaseId {
                            session: SessionId::new(schedule.id),
                            occurrence,
                            phase: orders::ExecutionPhase::Continuous,
                        },
                        execution: span,
                        entry: span,
                        cut_off: span.end,
                    }
                })
            })
            .collect();
        let calendar = self.data.calendar.as_ref().clone().with_phases(phases).unwrap();
        self.data.calendar = calendar.into();
    }

    /// The files the node follows once it runs. Both are absent without their sections.
    pub(crate) fn followed(&self) -> accounting::Followed<'_> {
        accounting::Followed {
            movements: self.document.movements.as_ref(),
            classifications: self.document.classifications.as_ref(),
            portfolio: &self.document.portfolio,
        }
    }

    /// The adoptions the stream opens with, as a source. `None` without `adoptions`.
    pub(crate) fn opening(&self) -> Option<Opening> {
        let settings = self.document.adoptions.as_ref()?;
        Some(Opening::new(
            node::SourceTag::new(settings.source_tag),
            self.adoptions.clone(),
        ))
    }

    pub(crate) fn writer_url(&self) -> Result<Zeroizing<String>> {
        self.document.node.writer.resolve("node.writer")
    }

    /// The implementations and parameters the caller must supply, in ascending tag order.
    pub fn registrations(&self) -> &[strategy_engine::RegistrationSettings] {
        &self.document.strategy.registrations
    }
}

/// Each instrument as the data state selects it, the definition orders are judged by. Nothing
/// in this program selects another revision while it runs.
fn selected_instruments(config: &data_engine::DataConfig) -> Result<InstrumentSet> {
    let data = data_engine::DataState::try_new(config).map_err(|_| Invalid("data"))?;
    let instruments = data
        .revisions()
        .map(|(id, selected)| {
            config
                .revisions
                .iter()
                .find(|loaded| loaded.revision == selected)
                .and_then(|loaded| loaded.instruments.get(&id))
                .cloned()
                .ok_or(Invalid("node.instruments"))
        })
        .collect::<Result<_>>()?;
    InstrumentSet::new(instruments).map_err(|_| Invalid("node.instruments.definitions.id"))
}

struct Unique;
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(Unique)
    }
}
impl<'de> Visitor<'de> for Unique {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with unique keys")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Self, M::Error> {
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if keys.contains(&key) {
                return Err(serde::de::Error::custom(format!("duplicate key {key}")));
            }
            keys.insert(key);
            map.next_value::<Unique>()?;
        }
        Ok(self)
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> std::result::Result<Self, S::Error> {
        while seq.next_element::<Unique>()?.is_some() {}
        Ok(self)
    }
    fn visit_unit<E>(self) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E>(self, _: bool) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<Self, E> {
        Ok(self)
    }
}

// A section can be omitted. An explicit null is not a section.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    node: NodeSettings,
    data: data_engine::Settings,
    strategy: strategy_engine::Settings,
    controls: controls_engine::Settings,
    risk: risk_engine::Settings,
    execution: execution_engine::Settings,
    portfolio: portfolio_engine::Settings,
    #[serde(rename = "projections-postgres")]
    projections: projections_postgres::Settings,
    data_client: connector_client::DataClientSettings,
    session: connector_client::SessionSettings,
    #[serde(default, deserialize_with = "present")]
    notify: Option<notify_http::Settings>,
    #[serde(default, deserialize_with = "present")]
    publication: Option<Publication>,
    #[serde(default, deserialize_with = "present")]
    closes: Option<closes_file::ClosesSettings>,
    #[serde(default, deserialize_with = "present")]
    orders_client: Option<connector_client::OrdersClientSettings>,
    #[serde(default, deserialize_with = "present")]
    facts: Option<facts_nats::ReaderSettings>,
    #[serde(default, deserialize_with = "present")]
    approval: Option<approval_http::Settings>,
    #[serde(default, deserialize_with = "present")]
    operator: Option<operator_http::Settings>,
    #[serde(default, deserialize_with = "present")]
    movements: Option<accounting_file::MovementsSettings>,
    #[serde(default, deserialize_with = "present")]
    adoptions: Option<accounting_file::AdoptionsSettings>,
    #[serde(default, deserialize_with = "present")]
    classifications: Option<accounting_file::ClassificationsSettings>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub(crate) enum Orders {
    #[default]
    Shadow,
    Send,
}

/// Identity, bounds and service bindings common to both profiles.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct NodeSettings {
    /// Persistent journal stream id, sixteen bytes.
    stream: [u8; 16],
    /// Manifest id, sixteen bytes distinct from the stream id.
    manifest: [u8; 16],
    /// Linked program identity, 1 to 64 visible ASCII bytes.
    build: String,
    /// Instrument definitions grouped by revision, at least one.
    instruments: Vec<Revision>,
    /// Calendar versions in order, the last supplies the current schedules.
    calendars: Vec<CalendarSettings>,
    /// Source tag for runtime lifecycle and timer inputs.
    runtime_source: u16,
    /// Exclusive source tag for the audit monitor.
    audit_source: u16,
    /// Source tag for venue answers, required only in the full profile.
    query_source: Option<u16>,
    /// Expected connector Unix uid. Defaults to the effective uid.
    session_peer_uid: Option<u32>,
    /// Command delivery mode. Sending requires strategies and write access.
    #[serde(default)]
    orders: Orders,
    /// Message slots per turn.
    messages: NonZeroU32,
    /// Output slots per turn.
    outputs: NonZeroU32,
    /// Timer slots reserved by the node.
    timers: NonZeroU32,
    /// Maximum consecutive due timers before checking ingress.
    timer_burst_limit: NonZeroU32,
    /// Lateness threshold for timers in nanoseconds.
    timer_late_after: NonZeroU64,
    /// External inputs the runner can queue.
    ingress: NonZeroU32,
    /// Command slots for guarded dispatch.
    dispatch: NonZeroU32,
    /// Journal outputs per turn, covering both ordinary and fault turns.
    journal_outputs: NonZeroUsize,
    /// Maximum encoded manifest size in bytes.
    manifest_bytes: NonZeroUsize,
    /// Maximum encoded snapshot size in bytes.
    snapshot_bytes: NonZeroUsize,
    /// Interval between whole audit chain checks in seconds.
    audit_interval_secs: NonZeroU64,
    /// Time allowed for orderly shutdown in seconds.
    shutdown_secs: NonZeroU64,
    /// Connection for the journal writer.
    writer: Secret,
    /// Connection for current projections.
    current: Secret,
    /// Connection for audit projection and verification.
    audit: Secret,
}

/// Publish committed data facts. Omit to keep them local.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct Publication {
    /// Connection for the relay.
    relay: Secret,
    /// JetStream server URLs. Plain NATS is restricted to loopback.
    urls: Vec<String>,
    /// Publisher name in the envelope.
    publisher: String,
    /// Exclusive destination subject.
    subject: String,
    /// Broker token reference, required outside loopback.
    credential: Option<Secret>,
}

/// Exactly one environment variable name or protected file path.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(rename_all = "snake_case")]
enum Secret {
    Env(String),
    File(String),
}

impl Secret {
    fn check(&self, setting: &'static str) -> Result<()> {
        self.resolve(setting).map(drop)
    }

    fn resolve(&self, setting: &'static str) -> Result<Zeroizing<String>> {
        match self {
            Self::File(path) => read_file(path, setting),
            Self::Env(name) => {
                let value = Zeroizing::new(std::env::var(name).map_err(|_| ConfigError::Secret(setting))?);
                if value.trim().is_empty() {
                    return Err(ConfigError::Secret(setting));
                }
                Ok(value)
            }
        }
    }
}

pub(crate) fn check_file(path: &str, setting: &'static str) -> Result<()> {
    read_file(path, setting).map(drop)
}

fn read_file(path: &str, setting: &'static str) -> Result<Zeroizing<String>> {
    let bad = || ConfigError::Secret(setting);
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(bad());
    }
    let mut file = File::open(path).map_err(|_| bad())?;
    let metadata = file.metadata().map_err(|_| bad())?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o477 != 0o400 {
        return Err(bad());
    }
    let mut value = Zeroizing::new(String::new());
    file.read_to_string(&mut value).map_err(|_| bad())?;
    if value.trim().is_empty() || value.trim().contains(char::is_control) {
        return Err(bad());
    }
    Ok(value)
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct Revision {
    /// Unique revision number selected by data streams.
    revision: u32,
    /// Instruments available at this revision.
    definitions: Vec<Definition>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct Definition {
    /// Instrument identifier.
    #[cfg_attr(test, schemars(with = "String"))]
    id: InstrumentId,
    /// Positive price tick as normalized decimal text.
    #[serde(with = "journal::wire::decimal")]
    #[cfg_attr(test, schemars(with = "String"))]
    tick: Decimal,
    /// Positive quantity step as normalized decimal text.
    #[serde(with = "journal::wire::decimal")]
    #[cfg_attr(test, schemars(with = "String"))]
    lot: Decimal,
    /// Settlement currency code.
    currency: String,
    /// Decimal places in the settlement currency.
    scale: u32,
}

impl Revision {
    fn validate(&self) -> Result<data_engine::Revision> {
        if self.definitions.is_empty() {
            return Err(Invalid("node.instruments.definitions"));
        }
        let entries = self
            .definitions
            .iter()
            .map(|d| {
                let currency = money::Currency::new(&d.currency, d.scale)
                    .map_err(|_| Invalid("node.instruments.definitions.currency/scale"))?;
                let spec = InstrumentSpec::new(d.tick, d.lot, Decimal::ZERO, currency, PriceSign::Positive)
                    .map_err(|_| Invalid("node.instruments.definitions.tick/lot"))?;
                let tick_table =
                    TickTable::flat(d.tick).map_err(|_| Invalid("node.instruments.definitions.tick"))?;
                Ok(Instrument {
                    id: d.id,
                    spec,
                    tick_table,
                })
            })
            .collect::<Result<_>>()?;
        Ok(data_engine::Revision {
            revision: self.revision,
            instruments: InstrumentSet::new(entries)
                .map_err(|_| Invalid("node.instruments.definitions.id"))?,
        })
    }
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct Span {
    /// Inclusive UTC start in Unix nanoseconds.
    start: i64,
    /// Exclusive UTC end in Unix nanoseconds.
    end: i64,
}

impl Span {
    fn interval(&self) -> Interval {
        Interval {
            start: Timestamp::from_unix_nanos(self.start),
            end: Timestamp::from_unix_nanos(self.end),
        }
    }
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct CalendarSettings {
    /// Increasing version number of this calendar.
    version: u64,
    /// Time range over which the calendar is complete.
    coverage: Span,
    /// Daily bar schedules on the session venue.
    schedules: Vec<Schedule>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct Schedule {
    /// Schedule and session identifier, unique within a calendar.
    id: u64,
    /// Instruments listed for this session.
    #[cfg_attr(test, schemars(with = "Vec<String>"))]
    instruments: Vec<InstrumentId>,
    /// Expected daily bars in time order, each spanning one open session.
    bars: Vec<Span>,
    /// Execution phases of these sessions. An order clears only in a phase listed here.
    #[serde(default)]
    phases: Vec<Phase>,
}

/// One phase of one occurrence of a session.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, Debug, PartialEq))]
#[serde(deny_unknown_fields)]
struct Phase {
    /// The number a strategy names, such as a trading date. A later occurrence has a higher one.
    occurrence: u64,
    /// `continuous` or `closing_auction`.
    #[cfg_attr(test, schemars(with = "String"))]
    phase: ExecutionPhase,
    /// When orders of this phase may execute.
    execution: Span,
    /// When the venue takes orders for it.
    entry: Span,
    /// No order is submitted at or after this time, UTC in Unix nanoseconds.
    cut_off: i64,
}

// Both bar adapters address a close by its date. Two bars on one date
// would make a history request or a closes row ambiguous.
fn daily(calendar: &Calendar, schedule: u64, minutes: i32) -> Result<()> {
    const BAD: ConfigError = Invalid("node.calendars.schedules.bars/data_client.streams.date_offset_minutes");
    let offset = i64::from(minutes).checked_mul(60_000_000_000).ok_or(BAD)?;
    let schedule = calendar
        .bar_schedule(BarScheduleId::new(schedule))
        .ok_or(Invalid("data.streams.bar_schedule"))?;
    let mut previous = None;
    for bar in schedule.intervals() {
        let nanos = bar.end.unix_nanos().checked_add(offset).ok_or(BAD)?;
        let date = jiff::Timestamp::from_nanosecond(i128::from(nanos))
            .map_err(|_| BAD)?
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date();
        if previous == Some(date) {
            return Err(BAD);
        }
        previous = Some(date);
    }
    Ok(())
}

impl CalendarSettings {
    fn validate(&self, venue: VenueId, revisions: &[data_engine::Revision]) -> Result<Calendar> {
        let mut sessions = Vec::new();
        let mut listings = Vec::new();
        let mut bars = Vec::new();
        let mut phases = Vec::new();
        for schedule in &self.schedules {
            let session = SessionId::new(schedule.id);
            if schedule.instruments.is_empty() || schedule.bars.is_empty() {
                return Err(Invalid("node.calendars.schedules.instruments/bars"));
            }
            for &instrument in &schedule.instruments {
                if !revisions.iter().any(|r| r.instruments.get(&instrument).is_some()) {
                    return Err(Invalid("node.calendars.schedules.instruments"));
                }
                listings.push(Listing {
                    venue,
                    instrument,
                    session,
                });
            }
            let intervals: Vec<_> = schedule.bars.iter().map(Span::interval).collect();
            sessions.push(SessionIntervals {
                id: session,
                intervals: intervals.clone(),
            });
            phases.extend(schedule.phases.iter().map(|phase| PhaseIntervals {
                id: PhaseId {
                    session,
                    occurrence: phase.occurrence,
                    phase: phase.phase,
                },
                execution: phase.execution.interval(),
                entry: phase.entry.interval(),
                cut_off: Timestamp::from_unix_nanos(phase.cut_off),
            }));
            bars.push(BarIntervals {
                id: BarScheduleId::new(schedule.id),
                session,
                intervals,
            });
        }
        Calendar::new(self.version, self.coverage.interval(), sessions, listings)
            .and_then(|calendar| calendar.with_bars(bars))
            .map_err(|_| Invalid("node.calendars.coverage/schedules"))?
            .with_phases(phases)
            .map_err(|_| Invalid("node.calendars.schedules.phases"))
    }
}

#[derive(Default)]
pub(crate) struct Sources(BTreeMap<u16, &'static str>);
impl Sources {
    pub(crate) fn bind(&mut self, tag: u16, key: &'static str) -> Result<()> {
        if let Some(previous) = self.0.insert(tag, key) {
            return Err(ConfigError::Document(format!(
                "{key} reuses the source of {previous}"
            )));
        }
        Ok(())
    }
}

impl Document {
    fn consumer(&self) -> Option<&facts_nats::Settings> {
        self.facts.as_ref().map(|reader| &reader.settings)
    }

    fn validate(mut self, bytes: &[u8]) -> Result<Config> {
        let n = &self.node;
        if n.stream == n.manifest {
            return Err(Invalid("node.manifest"));
        }
        let build = journal::BuildId::new(&n.build).map_err(|_| Invalid("node.build"))?;
        let limits = journal::Limits::new(
            n.journal_outputs.get(),
            n.manifest_bytes.get(),
            n.snapshot_bytes.get(),
        )
        .map_err(|_| Invalid("node.journal_outputs"))?;
        // Node::output_room reserves three fault records even for smaller turns.
        if limits.max_outputs() < (n.outputs.get() as usize).max(3) {
            return Err(Invalid("node.journal_outputs"));
        }
        self.validate_supervision()?;
        let venue = self.validate_session()?;
        let mut sources = Sources::default();
        sources.bind(n.runtime_source, "node.runtime_source")?;
        sources.bind(n.audit_source, "node.audit_source")?;
        sources.bind(self.session.source, "session.source")?;
        if let Some(client) = &self.orders_client {
            if self.strategy.registrations.is_empty() && !client.left_out.is_empty() {
                return Err(Invalid("orders_client.left_out"));
            }
            for (scope, entries) in client.left_out_by_book().map_err(Invalid)? {
                if entries
                    .iter()
                    .any(|entry| self.data_client.streams.iter().any(|s| s.conid == entry.conid))
                {
                    return Err(Invalid("orders_client.left_out.conid"));
                }
                let book = self
                    .portfolio
                    .books
                    .iter_mut()
                    .find(|b| orders::Scope::from_ids(b.venue, b.account) == scope)
                    .ok_or(Invalid("orders_client.left_out.book"))?;
                book.left_out = entries;
            }
        }
        let data = self.validate_data(venue, &mut sources)?;
        let (risk, controls) = self.validate_engines(venue)?;
        self.validate_profile(&controls, &mut sources)?;
        self.validate_currency_scales()?;
        let publication = self
            .publication
            .as_ref()
            .map(|p| p.validate(self.consumer()))
            .transpose()?;
        self.validate_broker_accounts()?;
        n.writer.check("node.writer")?;
        n.current.check("node.current")?;
        n.audit.check("node.audit")?;
        check_file(&self.data_client.auth.token_file, "data_client.auth.token_file")?;
        let (adoptions, digest) = match &self.adoptions {
            Some(settings) => {
                let instruments = selected_instruments(&data)?;
                let (rows, digest) =
                    accounting::opening_positions(settings, &self.portfolio, &self.strategy, &instruments)?;
                (rows, Some(digest))
            }
            None => (Vec::new(), None),
        };
        Ok(Config {
            manifest: self.manifest(bytes, build, limits, digest)?,
            adoptions,
            limits,
            document: self,
            publication,
            data,
            risk,
            controls,
        })
    }

    /// The broker accounts of a configuration are those of `facts`, `approval.broker`,
    /// `operator.broker` and `publication`. No two have the same secret, compared by content as
    /// a connection reads it, since a token names its account by itself. No two have the same
    /// user name.
    fn validate_broker_accounts(&self) -> Result<()> {
        let facts = self.consumer();
        let approval = self.approval.as_ref().map(|a| &a.broker);
        let operator = self.operator.as_ref().map(|o| &o.broker);
        let mut users = BTreeSet::new();
        for (user, setting) in [
            (facts.and_then(|f| f.user.as_deref()), "facts.user"),
            (approval.and_then(|b| b.user.as_deref()), "approval.broker.user"),
            (operator.and_then(|b| b.user.as_deref()), "operator.broker.user"),
        ] {
            if user.is_some_and(|user| !users.insert(user)) {
                return Err(Invalid(setting));
            }
        }
        let mut secrets: Vec<Zeroizing<String>> = Vec::new();
        let mut own = |secret: Zeroizing<String>, setting| {
            if secrets.iter().any(|other| other.trim() == secret.trim()) {
                return Err(Invalid(setting));
            }
            secrets.push(secret);
            Ok(())
        };
        for (path, setting) in [
            (facts.and_then(|f| f.secret_file.as_deref()), "facts.secret_file"),
            (
                approval.and_then(|b| b.secret_file.as_deref()),
                "approval.broker.secret_file",
            ),
            (
                operator.and_then(|b| b.secret_file.as_deref()),
                "operator.broker.secret_file",
            ),
        ] {
            if let Some(path) = path {
                own(read_file(path, setting)?, setting)?;
            }
        }
        if let Some(secret) = self.publication.as_ref().and_then(|p| p.credential.as_ref()) {
            let setting = "publication.credential";
            own(secret.resolve(setting)?, setting)?;
        }
        Ok(())
    }

    fn validate_engines(&self, venue: VenueId) -> Result<(risk_engine::Config, controls_engine::Config)> {
        let risk = self
            .risk
            .config()
            .map_err(|e| ConfigError::Document(e.to_string()))?;
        risk_engine::RiskState::try_new(&risk).map_err(|e| ConfigError::Document(e.to_string()))?;
        let policies = self.risk.policies().map_err(|e| match e {
            risk_engine::PolicyError::Config(e) => ConfigError::Document(e.to_string()),
            risk_engine::PolicyError::Policy(risk_engine::InvalidPolicy::Setting { setting, .. }) => {
                ConfigError::Document(format!("risk.policies.{setting}"))
            }
            risk_engine::PolicyError::Policy(_) => Invalid("risk.policies"),
        })?;
        if self.strategy.registrations.is_empty() {
            for book in &self.portfolio.books {
                let scope = orders::Scope::new(book.venue.as_str(), book.account.as_str())
                    .map_err(|_| Invalid("portfolio.books"))?;
                if !self
                    .data
                    .references
                    .iter()
                    .all(|r| policies.has_baseline(scope, &r.instrument))
                {
                    return Err(Invalid("risk.policies.instruments"));
                }
            }
        }
        let controls = self.controls.config(&policies, &[]).map_err(|e| {
            use controls_engine::InvalidSettings::*;
            Invalid(match e {
                Register(_) | Period { .. } | Config(_) => "controls.register",
                Principals(_) | BadScope { .. } => "controls.principals",
                Detector(_) | BadDetectorScope { .. } | BadComparison { .. } | DetectorCapacity { .. } => {
                    "controls.detectors"
                }
                ZeroHolds => "controls.capacity.holds",
                ZeroCommands => "controls.capacity.commands",
                ZeroCommandLifetime => "controls.command_lifetime_ms",
                Approvals(_) | BadApprovalScope => "controls.approval_policy/approval_ttl/capacity.approvals",
            })
        })?;
        portfolio_engine::PortfolioState::try_new(&self.portfolio).map_err(|e| match e {
            portfolio_engine::SettingsError::ConfirmationNotAlone { .. } => {
                Invalid("portfolio.books.accounting_sources")
            }
            portfolio_engine::SettingsError::Book { .. } => {
                Invalid("portfolio.books.limits/accounting_capacity/waiting_fee_capacity")
            }
            other @ (portfolio_engine::SettingsError::NoBooks
            | portfolio_engine::SettingsError::DuplicateBook { .. }
            | portfolio_engine::SettingsError::Scope { .. }
            | portfolio_engine::SettingsError::Cash { .. }
            | portfolio_engine::SettingsError::ZeroGrace
            | portfolio_engine::SettingsError::ZeroReportAge
            | portfolio_engine::SettingsError::ZeroReportCapacity
            | portfolio_engine::SettingsError::Sources { .. }
            | portfolio_engine::SettingsError::Memory) => ConfigError::Document(other.to_string()),
        })?;
        execution_engine::ExecutionState::try_new(&self.execution)
            .map_err(|e| ConfigError::Document(e.to_string()))?;
        strategy_engine::StrategyState::try_new(&self.strategy)
            .map_err(|e| ConfigError::Document(e.to_string()))?;
        if self.portfolio.books.len() > node::MAX_PRODUCTION_BOOKS
            || self.portfolio.books.iter().any(|b| b.venue != venue)
        {
            return Err(Invalid("portfolio.books.venue/session.venue"));
        }
        if self
            .execution
            .venues
            .iter()
            .any(|v| v.venue != self.session.venue)
        {
            return Err(Invalid("execution.venues"));
        }
        Ok((risk, controls))
    }

    /// A currency has one scale wherever the document states it.
    fn validate_currency_scales(&self) -> Result<()> {
        let instruments = self
            .node
            .instruments
            .iter()
            .flat_map(|revision| &revision.definitions)
            .map(|d| {
                (
                    &d.currency,
                    d.scale,
                    "node.instruments.definitions.currency/scale",
                )
            });
        let cash = self
            .portfolio
            .books
            .iter()
            .flat_map(|book| &book.opening_cash)
            .map(|c| (&c.currency, c.scale, "portfolio.books.opening_cash.scale"));
        let caps = self
            .risk
            .policies
            .iter()
            .flat_map(|p| {
                p.max_order_notional
                    .iter()
                    .chain(&p.period.notional)
                    .chain(&p.max_exposure.notional)
            })
            .map(|c| (&c.currency, c.scale, "risk.policies.notional.scale"));
        let mut stated = BTreeMap::new();
        for (currency, scale, setting) in instruments.chain(cash).chain(caps) {
            if *stated.entry(currency).or_insert(scale) != scale {
                return Err(Invalid(setting));
            }
        }
        Ok(())
    }

    fn validate_profile(&self, controls: &controls_engine::Config, sources: &mut Sources) -> Result<()> {
        let n = &self.node;
        let full = !self.strategy.registrations.is_empty();
        let files = self.movements.is_some() || self.adoptions.is_some() || self.classifications.is_some();
        if full {
            sources.bind(
                n.query_source.ok_or(Invalid("node.query_source"))?,
                "node.query_source",
            )?;
            queries::validate(
                self.orders_client.as_ref().ok_or(Invalid("orders_client"))?,
                n.orders,
                &self.execution,
                &self.portfolio.books,
                &self.strategy.registrations,
                &self.data_client,
                controls.policies(),
            )?;
            let connector = inbound::validate(
                self.consumer().ok_or(Invalid("facts"))?,
                self.approval.as_ref().ok_or(Invalid("approval"))?,
                self.operator.as_ref().ok_or(Invalid("operator"))?,
                controls,
                &self.controls.approval_policy,
                sources,
            )?;
            accounting::validate(
                &self.portfolio.books,
                connector,
                self.movements.as_ref(),
                self.adoptions.as_ref(),
                self.classifications.as_ref(),
                sources,
            )?;
        } else {
            if n.orders != Orders::Shadow {
                return Err(Invalid("node.orders/strategy.registrations"));
            }
            if self.orders_client.is_some()
                || self.facts.is_some()
                || self.approval.is_some()
                || self.operator.is_some()
                || n.query_source.is_some()
                || files
            {
                return Err(Invalid(
                    "strategy.registrations required for orders_client, facts, approval, operator, node.query_source, movements, adoptions or classifications",
                ));
            }
            if self
                .portfolio
                .books
                .iter()
                .any(|b| !b.accounting_sources.is_empty())
            {
                return Err(Invalid("portfolio.books.accounting_sources"));
            }
        }
        Ok(())
    }

    fn validate_supervision(&self) -> Result<()> {
        let p = &self.projections;
        if !p.enabled {
            return Err(Invalid("projections-postgres.enabled"));
        }
        if !p.audit.enabled {
            return Err(Invalid("projections-postgres.audit.enabled"));
        }
        if p.audit.max_lag.is_none() {
            return Err(Invalid("projections-postgres.audit.max_lag"));
        }
        if p.audit.kinds.len() != projections_postgres::AuditKind::ALL.len() {
            return Err(Invalid("projections-postgres.audit.kinds"));
        }
        if p.statement_timeout_ms.get() > i32::MAX as u32 {
            return Err(Invalid("projections-postgres.statement_timeout_ms"));
        }
        if let Some(notify) = &self.notify {
            queries::endpoint(&notify.url, "notify.url")?;
            notify_http::Notifier::new(notify).map_err(|e| ConfigError::Document(e.to_string()))?;
        }
        Ok(())
    }

    fn validate_session(&self) -> Result<VenueId> {
        let s = &self.session;
        if s.endpoint.trim().is_empty() {
            return Err(Invalid("session.endpoint"));
        }
        if s.venue == node::AUDIT_LOG_VENUE {
            return Err(Invalid("session.venue"));
        }
        let heartbeat = session::Heartbeat::new(Duration::from_millis(s.heartbeat))
            .map_err(|_| Invalid("session.heartbeat"))?;
        let timeouts = session::Timeouts::default()
            .with_logon(Duration::from_millis(s.timeout))
            .map_err(|_| Invalid("session.timeout"))?;
        let target = session::CompId::new(&s.connector_id).map_err(|_| Invalid("session.connector_id"))?;
        let me = session::CompId::new(&s.node_id).map_err(|_| Invalid("session.node_id"))?;
        session::Config::new(me, session::Role::Initiator { target, heartbeat }, timeouts)
            .map_err(|_| Invalid("session.node_id/connector_id"))?;
        VenueId::new(&s.venue).map_err(|_| Invalid("session.venue"))
    }

    fn validate_data(&self, venue: VenueId, sources: &mut Sources) -> Result<data_engine::DataConfig> {
        let client = &self.data_client;
        queries::endpoint(&client.endpoint, "data_client.endpoint")?;
        queries::retry(client.retry, "data_client.retry")?;
        if client.request_timeout == 0 || client.deadline == 0 {
            return Err(Invalid("data_client.request_timeout/deadline"));
        }
        if client.streams.is_empty() {
            return Err(Invalid("data_client.streams"));
        }
        let revisions = self
            .node
            .instruments
            .iter()
            .map(Revision::validate)
            .collect::<Result<Vec<_>>>()?;
        if revisions.is_empty() {
            return Err(Invalid("node.instruments"));
        }
        let mut current: Option<Calendar> = None;
        for version in &self.node.calendars {
            if current.as_ref().is_some_and(|c| c.version() >= version.version)
                || version.schedules.is_empty()
            {
                return Err(Invalid("node.calendars.version/schedules"));
            }
            current = Some(version.validate(venue, &revisions)?);
        }
        let calendar = current.ok_or(Invalid("node.calendars"))?;
        let mut bound = BTreeSet::new();
        for stream in &client.streams {
            sources.bind(stream.source, "data_client.streams.source")?;
            if !(1..=connector_client::MAX_HISTORY).contains(&stream.history) {
                return Err(Invalid("data_client.streams.history"));
            }
            if stream.conid <= 0 || stream.symbol.trim().is_empty() || stream.exchange.trim().is_empty() {
                return Err(Invalid("data_client.streams.conid/symbol/exchange"));
            }
            if !self.data.streams.iter().any(|s| {
                s.source == stream.source
                    && s.instrument == stream.instrument
                    && s.revision == stream.revision
                    && s.bar_interval == Some(stream.bar_interval)
                    && s.bar_schedule == Some(stream.bar_schedule)
            }) {
                return Err(Invalid("data_client.streams"));
            }
            daily(&calendar, stream.bar_schedule, stream.date_offset_minutes)?;
            bound.insert((stream.source, stream.instrument));
        }
        if let Some(c) = &self.closes {
            sources.bind(c.source_tag, "closes.source_tag")?;
            if c.path.trim().is_empty()
                || c.max_rows == 0
                || c.poll_interval == 0
                || ["", "instrument", "date", "volume"].contains(&c.field.as_str())
                || c.instruments.is_empty()
            {
                return Err(Invalid("closes.path/max_rows/poll_interval/field/instruments"));
            }
            if self.data.references.iter().any(|r| r.source == c.source_tag) {
                return Err(Invalid("data.references.source"));
            }
            for &instrument in c.instruments.values() {
                if !bound.insert((c.source_tag, instrument)) {
                    return Err(Invalid("closes.instruments"));
                }
            }
        }
        for stream in &self.data.streams {
            if !bound.remove(&(stream.source, stream.instrument))
                || !matches!(stream.kind, data_engine::KindSetting::Bar)
                || !matches!(stream.continuity, data_engine::ContinuitySetting::IngressCounter)
                || calendar
                    .schedule_for(&venue, &stream.instrument)
                    .is_none_or(|s| Some(s.id().get()) != stream.bar_schedule)
            {
                return Err(Invalid("data.streams.source/kind/continuity/bar_schedule"));
            }
            if self
                .closes
                .as_ref()
                .is_some_and(|c| c.source_tag == stream.source)
            {
                daily(
                    &calendar,
                    stream.bar_schedule.ok_or(Invalid("data.streams.bar_schedule"))?,
                    0,
                )?;
            }
            if !self
                .data
                .references
                .iter()
                .any(|r| r.instrument == stream.instrument)
            {
                return Err(Invalid("data.references"));
            }
        }
        if !bound.is_empty() {
            return Err(Invalid("data.streams"));
        }
        let data = data_engine::DataConfig {
            settings: self.data.clone(),
            revisions: revisions.into(),
            calendar: calendar.into(),
        };
        data_engine::DataState::try_new(&data).map_err(|e| {
            use data_engine::SettingsError::*;
            Invalid(match e {
                Capacity | Memory => "data.capacity",
                DuplicateRevision { .. } => "node.instruments.revision",
                Bounds { .. } => "data.streams.bounds",
                UnknownReference { .. } | DuplicateReference { .. } => "data.references",
                NoStreams
                | UnknownDefinition { .. }
                | BarInterval { .. }
                | DuplicateStream { .. }
                | RevisionDisagrees { .. }
                | Freshness { .. }
                | Calendar { .. } => "data.streams",
            })
        })?;
        Ok(data)
    }
}

impl Publication {
    fn settings<'a>(
        &self,
        subject: &'a contracts::Subject,
        inbound: Option<&'a facts_nats::Settings>,
    ) -> Result<relay::Settings<'a>> {
        Ok(relay::Settings {
            database: self.relay.resolve("publication.relay")?,
            urls: self.urls.clone(),
            token: self
                .credential
                .as_ref()
                .map(|secret| secret.resolve("publication.credential"))
                .transpose()?,
            subject,
            inbound,
        })
    }

    fn validate(
        &self,
        facts: Option<&facts_nats::Settings>,
    ) -> Result<(contracts::Source, contracts::Subject)> {
        let route = signed_http::check_publisher(&self.publisher, &self.subject)
            .map_err(|_| Invalid("publication.publisher/subject"))?;
        if let Some(facts) = facts {
            for p in &facts.publishers {
                if p.name == self.publisher
                    || self.subject == p.subject
                    || self.subject.starts_with(&format!("{}.", p.subject))
                    || p.subject.starts_with(&format!("{}.", self.subject))
                {
                    return Err(Invalid("publication.publisher/subject"));
                }
            }
        }
        inbound::broker(
            &self.urls,
            self.credential.is_some(),
            "publication.urls/credential",
        )?;
        // `credential` is read once, with the other broker accounts.
        self.relay.check("publication.relay")?;
        Ok(route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;

    #[test]
    fn committed_schema_matches_settings() {
        // Other sections have schemas in the crates that own their settings.
        #[derive(schemars::JsonSchema)]
        #[allow(dead_code, reason = "only the schema is used")]
        struct Sections {
            node: NodeSettings,
            publication: Option<Publication>,
        }
        let generated = serde_json::to_string_pretty(&schemars::schema_for!(Sections)).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config-schema.json");
        if std::env::var_os("UPDATE_CONFIG_SCHEMA").is_some() {
            fs::write(path, &generated).unwrap();
        }
        assert_eq!(fs::read_to_string(path).unwrap(), generated);
    }

    fn rejected(bytes: &[u8], key: &str) {
        let path = "bad.json";
        fs::write(path, bytes).unwrap();
        let memory = Config::from_document(bytes)
            .err()
            .expect("invalid document accepted");
        assert_eq!(Config::load(path).err(), Some(memory.clone()));
        assert!(memory.to_string().contains(key), "{key}: {memory}");
        assert!(!format!("{memory:?}").contains("private-value"));
    }

    fn change(base: &Value, pointer: &str, value: Value, key: &str) {
        let mut bad = base.clone();
        *bad.pointer_mut(pointer).expect(pointer) = value;
        rejected(&serde_json::to_vec(&bad).unwrap(), key);
    }

    // Isolate relative paths and environment variables from all other tests. The
    // documents live outside the working directory and are read byte for byte.
    pub(super) fn with_examples(check: impl FnOnce()) {
        if std::env::var_os("NODE_APP_EXAMPLE_CHILD").is_none() {
            let dir = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .current_dir(dir.path())
                .env("NODE_APP_EXAMPLE_CHILD", "1")
                .env("JOURNAL_URL", "private-value")
                .env("RELAY_URL", "private-value")
                .env_remove("MISSING_EXAMPLE_VARIABLE")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        fs::write("adoptions.csv", include_str!("../examples/adoptions.csv")).unwrap();
        fs::create_dir("secrets").unwrap();
        for file in [
            "connector",
            "current",
            "audit",
            "facts",
            "approval",
            "operator",
            "relay",
        ] {
            let path = format!("secrets/{file}");
            fs::write(&path, format!("private-value-{file}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::write(
            "secrets/approval.pub",
            "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=",
        )
        .unwrap();
        fs::write(
            "secrets/operator.pub",
            "PUAXw+hDiVqStwqnTRt+vJyYLM8uxJaMwM1V8Sr0Zgw=",
        )
        .unwrap();
        for key in ["secrets/approval.pub", "secrets/operator.pub"] {
            fs::set_permissions(key, fs::Permissions::from_mode(0o644)).unwrap();
        }
        check();
    }

    #[test]
    fn left_out_requires_a_disjoint_contract_and_a_book_that_gets_reports() {
        with_examples(|| {
            let full = example("full.json", 1);
            let mut minimal = example("minimal.json", 0);
            let mut doc = full.clone();
            let entry = json!({
                "conid": 2002, "book":{"venue":"XNAS", "account":"main"},
                "currency":"USD", "quantity":"-12.5"
            });
            doc["orders_client"]["left_out"] = json!([entry]);
            let loaded = Config::from_document(&serde_json::to_vec(&doc).unwrap()).unwrap();
            let expected = &loaded.document.portfolio.books[0].left_out;
            assert_eq!(expected.len(), 1);
            assert_eq!(expected[0].conid, 2002);
            assert_eq!(expected[0].quantity.to_string(), "-12.5");

            let refuse = |doc: &Value, key| {
                let bytes = serde_json::to_vec(doc).unwrap();
                rejected(&bytes, key);
                assert_eq!(Config::load("bad.json").err(), Some(Invalid(key)));
            };
            for (field, value, key) in [
                ("conid", json!(0), "orders_client.left_out.conid"),
                ("conid", json!(-5), "orders_client.left_out.conid"),
                ("conid", json!(1001), "orders_client.left_out.conid"),
                (
                    "currency",
                    json!("private-value"),
                    "orders_client.left_out.currency",
                ),
                ("quantity", json!("-0.00"), "orders_client.left_out.quantity"),
                (
                    "quantity",
                    json!("private-value"),
                    "orders_client.left_out.quantity",
                ),
                (
                    "book",
                    json!({"venue":"XNAS","account":"other"}),
                    "orders_client.left_out.book",
                ),
            ] {
                let mut bad = doc.clone();
                bad["orders_client"]["left_out"][0][field] = value;
                refuse(&bad, key);
            }
            let mut stream = doc.clone();
            stream["data_client"]["streams"][0]["conid"] = json!(2002);
            refuse(&stream, "orders_client.left_out.conid");
            let mut twice = doc.clone();
            twice["orders_client"]["left_out"] = json!([entry, entry]);
            refuse(&twice, "orders_client.left_out.conid");
            minimal["orders_client"] = doc["orders_client"].clone();
            refuse(&minimal, "orders_client.left_out");
            let mut absent = full;
            absent.as_object_mut().unwrap().remove("orders_client");
            refuse(&absent, "orders_client");
            let mut misplaced = absent.clone();
            misplaced["portfolio"]["books"][0]["left_out"] = json!([entry]);
            rejected(&serde_json::to_vec(&misplaced).unwrap(), "left_out");
            absent["left_out"] = json!([entry]);
            rejected(&serde_json::to_vec(&absent).unwrap(), "left_out");
            change(&doc, "/orders_client/left_out/0/quantity", json!(12), "quantity");
            doc["orders_client"]["left_out"][0]["ignore"] = json!("private-value");
            rejected(&serde_json::to_vec(&doc).unwrap(), "ignore");
        });
    }

    #[test]
    fn examples_and_rejections() {
        with_examples(|| {
            let minimal = example("minimal.json", 0);
            let full = example("full.json", 1);
            profile_checks(&minimal, &full);
            fs::set_permissions("secrets/current", fs::Permissions::from_mode(0o644)).unwrap();
            rejected(&serde_json::to_vec(&minimal).unwrap(), "current");
        });
    }

    #[test]
    fn invalid_inbox_prefixes_name_the_connection() {
        with_examples(|| {
            let full: Value = serde_json::from_slice(include_bytes!("../examples/full.json")).unwrap();
            for (path, key) in [
                ("/facts", "facts.inbox_prefix"),
                ("/approval/broker", "approval.broker.inbox_prefix"),
                ("/operator/broker", "operator.broker.inbox_prefix"),
            ] {
                let mut doc = full.clone();
                doc.pointer_mut(path).unwrap()["inbox_prefix"] = Value::Null;
                rejected(&serde_json::to_vec(&doc).unwrap(), key);
                for prefix in [
                    "", ".a", "a.", "a..b", "a b", "a\t", "a\n", "a\u{a0}", "a*b", "a>", "a\0",
                ] {
                    doc.pointer_mut(path).unwrap()["inbox_prefix"] = json!(prefix);
                    rejected(&serde_json::to_vec(&doc).unwrap(), key);
                }
            }
        });
    }

    /// Every pair of the broker accounts, with the secret files of `with_examples`.
    fn broker_account_rejections(full: &Value) {
        let accounts = [
            ("facts", "/facts", "facts.secret_file"),
            ("approval", "/approval/broker", "approval.broker.secret_file"),
            ("operator", "/operator/broker", "operator.broker.secret_file"),
            ("relay", "/publication", "publication.credential"),
        ];
        let secret = |doc: &mut Value, at: &str, value: Value| {
            let key = if at == "/publication" {
                "credential"
            } else {
                "secret_file"
            };
            doc.pointer_mut(at).unwrap()[key] = value;
        };
        let file = |at: &str, path: &str| match at {
            "/publication" => json!({ "file": path }),
            _ => json!(path),
        };
        let mut rest = &accounts[..];
        while let Some((&(first, first_at, _), later)) = rest.split_first() {
            rest = later;
            for &(second, second_at, setting) in later {
                // The other account's file, and a copy of it.
                fs::write("secrets/copy", format!("  private-value-{first}")).unwrap();
                fs::set_permissions("secrets/copy", fs::Permissions::from_mode(0o600)).unwrap();
                for path in [format!("secrets/{first}"), "secrets/copy".into()] {
                    let mut same = full.clone();
                    secret(&mut same, second_at, file(second_at, &path));
                    rejected(&serde_json::to_vec(&same).unwrap(), setting);
                }
                // Publication has no user name.
                if second != "relay" {
                    let mut same = full.clone();
                    same.pointer_mut(first_at).unwrap()["user"] = json!("shared");
                    same.pointer_mut(second_at).unwrap()["user"] = json!("shared");
                    let setting = setting.replace("secret_file", "user");
                    rejected(&serde_json::to_vec(&same).unwrap(), &setting);
                }
            }
        }
        for (_, at, setting) in accounts {
            let mut unreadable = full.clone();
            secret(&mut unreadable, at, file(at, "secrets/missing"));
            rejected(&serde_json::to_vec(&unreadable).unwrap(), setting);
        }
        // A variable is compared by what it holds.
        let mut same = full.clone();
        secret(&mut same, "/publication", json!({"env": "JOURNAL_URL"}));
        fs::write("secrets/facts", "private-value\n").unwrap();
        rejected(&serde_json::to_vec(&same).unwrap(), "publication.credential");
        fs::write("secrets/facts", "private-value-facts\n").unwrap();
        Config::from_document(&serde_json::to_vec(&same).unwrap()).unwrap();
    }

    #[test]
    fn deliveries_are_read_by_the_selected_revision() {
        with_examples(|| {
            let mut full = example("full.json", 1);
            // A later definition is loaded, and every stream still selects the first.
            let mut later = full["node"]["instruments"][0].clone();
            later["revision"] = json!(2);
            later["definitions"][0]["currency"] = json!("EUR");
            full["node"]["instruments"].as_array_mut().unwrap().push(later);
            let config = Config::from_document(&serde_json::to_vec(&full).unwrap()).unwrap();
            let admitted = config.admitted().unwrap();
            let fill = |currency: &str| {
                let envelope = serde_json::to_vec(&json!({
                    "id": "fill-1", "version": 2, "type": "order.filled", "occurred_at_ms": 1,
                    "source": "connector", "subject": "orders.main",
                    "data": {
                        "venue": "XNAS", "account": "main", "instrument": "ACME", "side": "buy",
                        "currency": currency, "client_order_id": "order-1", "execution_id": "exec-1",
                        "quantity": "10", "price": "10", "executed_at_ns": 1
                    }
                }));
                let envelope = contracts::Envelope::decode(&envelope.unwrap()).unwrap();
                admitted.translate(admitted.connector, &envelope)
            };
            assert!(fill("USD").is_ok(), "{:?}", fill("USD"));
            assert_eq!(fill("EUR").err(), Some(inbox::PoisonReason::Undecodable));
        });
    }

    fn example(name: &str, count: usize) -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join(name);
        let bytes = fs::read(&path).unwrap();
        let disk = Config::load(&path).unwrap();
        let memory = Config::from_document(&bytes).unwrap();
        assert_eq!(memory.manifest, disk.manifest);
        assert_eq!(memory.document.node, disk.document.node);
        assert_eq!(memory.document.publication, disk.document.publication);
        assert_eq!(disk.registrations().len(), count);
        assert_eq!(disk.document.node.orders, Orders::Shadow);
        assert_eq!(disk.document.session.venue, memory.document.session.venue);
        let text = String::from_utf8(bytes).unwrap();
        for key in [
            "node",
            "data",
            "session",
            "strategy",
            "portfolio",
            "execution",
            "risk",
            "controls",
            "data_client",
            "projections-postgres",
        ] {
            let mut missing: Value = serde_json::from_str(&text).unwrap();
            missing.as_object_mut().unwrap().remove(key);
            rejected(&serde_json::to_vec(&missing).unwrap(), key);
        }
        rejected(
            text.replacen("\"messages\":", "\"messages\":1,\"messages\":", 1)
                .as_bytes(),
            "messages",
        );
        rejected(
            text.replacen("\"node\":", "\"unknown\":\"private-value\",\"node\":", 1)
                .as_bytes(),
            "unknown",
        );
        let mut doc: Value = serde_json::from_str(&text).unwrap();
        doc["node"]["orders"] = json!("shadow");
        change(&doc, "/node/writer", json!("private-value"), "writer");
        change(
            &doc,
            "/node/current",
            json!({"env":"JOURNAL_URL","file":"secrets/current"}),
            "current",
        );
        change(
            &doc,
            "/data_client/auth",
            json!({"token":"private-value"}),
            "token",
        );
        change(&doc, "/node/orders", json!("private-value"), "orders");
        change(&doc, "/node/orders", json!("send"), "orders");
        change(&doc, "/node/messages", json!(0), "messages");
        change(&doc, "/node/timer_late_after", json!(0), "timer_late_after");
        change(&doc, "/node/instruments", json!([]), "instruments");
        change(&doc, "/node/calendars", json!([]), "calendars");
        change(
            &doc,
            "/node/calendars/0/schedules/0/bars",
            json!([{"start":1,"end":2},{"start":3,"end":4}]),
            "bars",
        );
        change(&doc, "/portfolio/books", json!([]), "books");
        change(&doc, "/execution/command_ttl", json!(0), "command_ttl");
        change(&doc, "/risk/capacity/windows/0/entries", json!(0), "entries");
        change(
            &doc,
            "/data_client/streams/0/date_offset_minutes",
            json!(i32::MAX),
            "date_offset_minutes",
        );
        change(
            &doc,
            "/data_client/auth/token_file",
            json!({"env":"JOURNAL_URL"}),
            "token_file",
        );
        change(&doc, "/node/manifest", doc["node"]["stream"].clone(), "manifest");
        change(&doc, "/node/journal_outputs", json!(1), "journal_outputs");
        change(&doc, "/node/manifest_bytes", json!(1), "manifest_bytes");
        change(&doc, "/node/audit_source", json!(1), "audit_source");
        change(&doc, "/node/audit_source", json!(10), "audit_source");
        change(&doc, "/data_client/streams/0/history", json!(0), "history");
        change(&doc, "/session/venue", json!("audit-log"), "venue");
        change(
            &doc,
            "/controls/register/0/trigger",
            json!("per_order"),
            "register",
        );
        change(
            &doc,
            "/projections-postgres/audit/kinds",
            json!(["notice"]),
            "kinds",
        );
        change(
            &doc,
            "/projections-postgres/audit/enabled",
            json!(false),
            "enabled",
        );
        change(&doc, "/projections-postgres/enabled", json!(false), "enabled");
        change(
            &doc,
            "/projections-postgres/audit/max_lag",
            Value::Null,
            "max_lag",
        );
        change(
            &doc,
            "/node/writer",
            json!({"env":"MISSING_EXAMPLE_VARIABLE"}),
            "writer",
        );
        change(&doc, "/node/current", json!({"file":"missing"}), "current");
        change(
            &doc,
            "/notify/url",
            json!("https://user:private-value@example.com"),
            "notify.url",
        );
        doc
    }

    fn profile_checks(minimal: &Value, full: &Value) {
        for key in ["orders_client", "facts", "approval", "operator"] {
            let mut missing = full.clone();
            missing.as_object_mut().unwrap().remove(key);
            rejected(&serde_json::to_vec(&missing).unwrap(), key);
        }
        let text = full
            .to_string()
            .replace("\"depth\":", "\"depth\":\"private-value\",\"depth\":");
        rejected(text.as_bytes(), "depth");
        change(full, "/strategy/registrations", json!([]), "registrations");
        change(full, "/orders_client/access", json!("read_write"), "access");
        change(full, "/facts/unknown_source_tag", json!(11), "unknown_source_tag");
        change(
            full,
            "/approval/principals/0/key_file",
            json!("secrets/operator.pub"),
            "principals",
        );
        change(full, "/movements/source_tag", json!(12), "source_tag");
        change(full, "/publication/urls", json!(["nats://example.com"]), "urls");
        broker_account_rejections(full);
        change(
            full,
            "/publication/subject",
            json!("facts.connector.bars"),
            "subject",
        );
        change(full, "/orders_client/contracts", json!([]), "contracts");
        let mut shadow = full.clone();
        shadow["controls"]["principals"][1]["roles"] = json!(["approve_order"]);
        change(
            &shadow,
            "/controls/approval_policy/0/policy",
            json!("each_activation"),
            "principals",
        );
        shadow.as_object_mut().unwrap().remove("publication");
        let mut second = shadow["strategy"]["registrations"][0].clone();
        second["tag"] = json!(2);
        shadow["strategy"]["registrations"]
            .as_array_mut()
            .unwrap()
            .insert(0, second);
        let config = Config::from_document(&serde_json::to_vec(&shadow).unwrap()).unwrap();
        assert_eq!(
            config.registrations().iter().map(|r| r.tag).collect::<Vec<_>>(),
            [1, 2]
        );
        let mut send = full.clone();
        send["node"]["orders"] = json!("send");
        send["orders_client"]["access"] = json!("read_write");
        Config::from_document(&serde_json::to_vec(&send).unwrap()).unwrap();
        let mut data = minimal.clone();
        data.as_object_mut().unwrap().remove("notify");
        data["publication"] = full["publication"].clone();
        Config::from_document(&serde_json::to_vec(&data).unwrap()).unwrap();
    }
}
