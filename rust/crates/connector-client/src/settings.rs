//! The `orders_client`, `data_client` and `session` sections of a node's manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use connector_wire::data::BarsOf;
use ids::{AccountId, InstrumentId, VenueId};
use money::Currency;
use orders::Scope;
use portfolio::LeftOut;
use rust_decimal::Decimal;
use serde::Deserialize;
use venue_access::Access;
use venue_contract::{Behaviour, DuplicateSend};

/// The sections this crate reads. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct ConnectorClientSettings {
    /// The client of the connector's order interface.
    pub orders_client: OrdersClientSettings,
    /// The client of the connector's data interface; absent if the node reads no bars from it.
    #[serde(default)]
    pub data_client: Option<DataClientSettings>,
    /// The liveness link to the connector; absent if the node watches none.
    #[serde(default)]
    pub session: Option<SessionSettings>,
}

/// The `session` settings: the liveness link to the connector. Unknown keys are refused.
/// Durations are in milliseconds.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct SessionSettings {
    /// The Unix socket the connector accepts the session on.
    pub endpoint: String,
    /// Milliseconds between heartbeats, in whole seconds from 1000 to 3600000.
    pub heartbeat: u64,
    /// Milliseconds bounding the logon of each connection, from 1000 to 300000.
    pub timeout: u64,
    /// The venue whose status the facts report.
    pub venue: String,
    /// The source tag the facts carry.
    pub source: u16,
    /// The node's session id.
    #[serde(default = "node_id")]
    pub node_id: String,
    /// The connector's session id.
    #[serde(default = "connector_id")]
    pub connector_id: String,
}

fn node_id() -> String {
    "node".to_owned()
}

fn connector_id() -> String {
    "connector".to_owned()
}

/// The `orders_client` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct OrdersClientSettings {
    /// Where the connector's order interface is.
    pub endpoint: String,
    /// How the client authenticates.
    pub auth: Auth,
    /// Milliseconds bounding one place, modify or cancel call, and the access check at start.
    pub send_timeout: u64,
    /// The access the connector is expected to run with.
    pub access: AccessSetting,
    /// Milliseconds bounding everything done for one query, retries and `busy` waits included.
    pub query_timeout: u64,
    /// The most queries outstanding at the connector at once; above zero. Further ones wait, and
    /// `query_timeout` starts when one is asked of the connector.
    #[serde(default = "query_limit")]
    pub query_limit: NonZeroUsize,
    /// Where the connector's execution interface, which queries read, is; `endpoint` if absent.
    #[serde(default)]
    pub query_endpoint: Option<String>,
    /// How a failed read of a query is tried again. A send is never tried again.
    #[serde(default)]
    pub query_retry: RetrySettings,
    /// What the venue behind the connector guarantees.
    pub behaviour: BehaviourSetting,
    /// The instrument of each contract the account may hold, by which queries name the
    /// connector's positions. A holding listed in neither contracts nor left_out leaves a report's positions
    /// incomplete. A cash balance needs no entry: the scale of its currency is that of the
    /// instruments that settle in it, or of the cash currencies the program gives
    /// `QueryClient::start`.
    #[serde(default)]
    pub contracts: Vec<ContractSetting>,
    /// Holdings checked against the venue but never listed or traded. Full profile only.
    #[serde(default)]
    pub left_out: Vec<LeftOutSetting>,
}

/// One holding expected outside the book. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct LeftOutSetting {
    /// Positive contract id, unique per book and absent from contracts and data streams.
    #[cfg_attr(test, schemars(range(min = 1)))]
    pub conid: i32,
    /// The configured portfolio book whose account holds the contract.
    pub book: LeftOutBook,
    /// The currency code the venue must report.
    pub currency: String,
    /// Signed, nonzero quantity as exact decimal text.
    pub quantity: String,
}

/// A venue and account in portfolio.books.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct LeftOutBook {
    /// Venue id.
    #[cfg_attr(test, schemars(with = "String"))]
    pub venue: VenueId,
    /// Account id.
    #[cfg_attr(test, schemars(with = "String"))]
    pub account: AccountId,
}

impl OrdersClientSettings {
    /// The holdings in report order for each account. Errors name only the invalid key.
    pub fn left_out_by_book(&self) -> Result<BTreeMap<Scope, Vec<LeftOut>>, &'static str> {
        let mut books = BTreeMap::<Scope, Vec<LeftOut>>::new();
        let mut seen = BTreeSet::new();
        for entry in &self.left_out {
            let scope = Scope::from_ids(entry.book.venue, entry.book.account);
            let conid = entry.conid;
            if conid <= 0 || !seen.insert((scope, conid)) || self.contracts.iter().any(|c| c.conid == conid) {
                return Err("orders_client.left_out.conid");
            }
            let currency =
                Currency::new(&entry.currency, 0).map_err(|_| "orders_client.left_out.currency")?;
            let quantity = Decimal::from_str_exact(&entry.quantity)
                .ok()
                .filter(|q| !q.is_zero())
                .ok_or("orders_client.left_out.quantity")?;
            books.entry(scope).or_default().push(LeftOut {
                conid,
                currency,
                quantity,
            });
        }
        Ok(books)
    }
}

fn query_limit() -> NonZeroUsize {
    node_runtime::DEFAULT_QUERY_LIMIT
}

/// One entry of `orders_client.contracts`. Unknown keys are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct ContractSetting {
    /// The connector's contract id.
    pub conid: i32,
    /// The node's instrument.
    #[cfg_attr(test, schemars(with = "String"))]
    pub instrument: InstrumentId,
}

/// [`venue_contract::Behaviour`] as the manifest writes it. Unknown keys are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct BehaviourSetting {
    /// How a command sent again under the same command id is answered.
    pub duplicate_send: DuplicateSendSetting,
    /// The connector's lookup sees every order it ever accepted, so one it does not find can
    /// never take effect.
    #[serde(default)]
    pub absence_is_final: bool,
}

/// [`venue_contract::DuplicateSend`] as the manifest writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum DuplicateSendSetting {
    Idempotent,
    Refused,
}

impl From<BehaviourSetting> for Behaviour {
    fn from(setting: BehaviourSetting) -> Self {
        let behaviour = Behaviour::new(match setting.duplicate_send {
            DuplicateSendSetting::Idempotent => DuplicateSend::Idempotent,
            DuplicateSendSetting::Refused => DuplicateSend::Refused,
        });
        if setting.absence_is_final {
            behaviour.with_final_absence()
        } else {
            behaviour
        }
    }
}

/// The `data_client` settings. Unknown keys are refused. Durations are in milliseconds.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct DataClientSettings {
    /// Where the connector's data interface is.
    pub endpoint: String,
    /// How the client authenticates.
    pub auth: Auth,
    /// Milliseconds bounding one call; above zero.
    pub request_timeout: u64,
    /// Milliseconds bounding everything done for one read of one stream, a single bar or a whole
    /// catch-up of however many requests: calls, backoff and busy waits. Above zero.
    pub deadline: u64,
    /// How a failed read is tried again.
    #[serde(default)]
    pub retry: RetrySettings,
    /// The bar streams to ask for; at least one.
    pub streams: Vec<DataStreamSettings>,
}

/// How a failed read is tried again. A `busy` answer is waited out and is no attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(default, deny_unknown_fields)]
pub struct RetrySettings {
    /// Calls of one read, the first included; `busy` answers are not counted. Above zero.
    pub max_attempts: u32,
    /// Milliseconds no backoff or `busy` wait is shorter than; the backoff doubles from it, with
    /// jitter. Above zero.
    pub min_backoff: u64,
    /// Milliseconds no backoff exceeds; at least `min_backoff`.
    pub max_backoff: u64,
}

impl RetrySettings {
    /// Whether there is an attempt and the backoff bounds are in order.
    pub(crate) fn is_valid(self) -> bool {
        self.max_attempts > 0 && self.min_backoff > 0 && self.min_backoff <= self.max_backoff
    }
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            min_backoff: 1000,
            max_backoff: 30_000,
        }
    }
}

/// One bar stream of the `data_client`.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct DataStreamSettings {
    /// The source tag the stream's bars carry.
    pub source: u16,
    /// The node's id of the instrument.
    #[cfg_attr(test, schemars(with = "String"))]
    #[cfg_attr(test, serde(serialize_with = "id_text"))]
    pub instrument: InstrumentId,
    /// The instrument definition the bars are built under.
    pub revision: u32,
    /// The bar interval's identity in the node's data streams.
    pub bar_interval: u16,
    /// The calendar's expected-bar schedule: when to ask.
    pub bar_schedule: u64,
    /// Milliseconds after a bar's close before it is asked for.
    #[serde(default)]
    pub delay: u64,
    /// The connector's contract id.
    pub conid: i32,
    /// The symbol the connector must report for that contract.
    pub symbol: String,
    /// The exchange asked.
    #[serde(default = "smart")]
    pub exchange: String,
    /// What the bars report.
    #[serde(default)]
    pub bars_of: BarsOfSetting,
    /// Minutes added to a bar's close before its UTC date is taken as the connector's date of
    /// the bar.
    #[serde(default)]
    pub date_offset_minutes: i32,
    /// How many expected bars before its next one the client fetches when the node's stream
    /// stands before them, at start and again after a bar could not be delivered. At most 500,
    /// asked for in requests of at most 100 expected bars; 0, the default, fetches none.
    #[serde(default)]
    #[cfg_attr(test, schemars(range(max = MAX_HISTORY)))]
    pub history: u16,
}

/// The most expected bars `history` may ask for.
pub const MAX_HISTORY: u16 = 500;

fn smart() -> String {
    "SMART".to_owned()
}

#[cfg(test)]
fn id_text<S: serde::Serializer>(id: &InstrumentId, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(id.as_str())
}

/// [`connector_wire::data::BarsOf`] as the manifest writes it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum BarsOfSetting {
    #[default]
    AdjustedLast,
    Trades,
    Midpoint,
}

impl From<BarsOfSetting> for BarsOf {
    fn from(setting: BarsOfSetting) -> Self {
        match setting {
            BarsOfSetting::AdjustedLast => Self::AdjustedLast,
            BarsOfSetting::Trades => Self::Trades,
            BarsOfSetting::Midpoint => Self::Midpoint,
        }
    }
}

/// The credential of a connector link.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct Auth {
    /// A file holding the bearer token the connector expects. It is read once, when the client
    /// connects; surrounding whitespace is dropped.
    pub token_file: String,
}

/// [`venue_access::Access`] as the manifest writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum AccessSetting {
    ReadOnly,
    ReadWrite,
}

impl From<AccessSetting> for Access {
    fn from(setting: AccessSetting) -> Self {
        match setting {
            AccessSetting::ReadOnly => Self::ReadOnly,
            AccessSetting::ReadWrite => Self::ReadWrite,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ConnectorClientSettings;

    // A manifest copies `orders_client.behaviour` into `execution.venues[].behaviour`.
    #[test]
    fn the_execution_engine_reads_every_behaviour_table_as_written() {
        use super::{BehaviourSetting, DuplicateSendSetting};
        use crate::ListedVenue;
        use crate::declared::check_declared_behaviour;

        for duplicate_send in [DuplicateSendSetting::Idempotent, DuplicateSendSetting::Refused] {
            for absence_is_final in [false, true] {
                let written = BehaviourSetting {
                    duplicate_send,
                    absence_is_final,
                };
                let full = serde_json::to_value(written).unwrap();
                let mut tables = vec![full.clone()];
                // A manifest may leave out what is false.
                if !absence_is_final {
                    let mut short = full;
                    short.as_object_mut().unwrap().remove("absence_is_final").unwrap();
                    tables.push(short);
                }
                for table in tables {
                    let entry = serde_json::json!({"venue": "V1", "behaviour": table});
                    let engine: execution_engine::VenueSettings =
                        serde_json::from_value(entry.clone()).unwrap();
                    let guarantees = execution_engine::VenueGuarantees::from(engine.behaviour);
                    assert_eq!(guarantees.absence_is_final, absence_is_final, "{entry}");
                    assert_eq!(
                        guarantees.idempotent_resend,
                        duplicate_send == DuplicateSendSetting::Idempotent,
                        "{entry}"
                    );
                    // The start-up check reads the same entry as the same declaration.
                    let listed: ListedVenue = serde_json::from_value(entry).unwrap();
                    assert_eq!(check_declared_behaviour("V1", written, &[listed]), Ok(()));
                }
            }
        }
    }

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(ConnectorClientSettings);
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
    }
}
