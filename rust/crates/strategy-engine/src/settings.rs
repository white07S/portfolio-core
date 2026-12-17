//! The `strategy` section of the configuration and the tables built from it.

use std::collections::BTreeMap;

use ids::InstrumentId;
use orders::Scope;
use serde::Deserialize;

use crate::{NOTIFICATION_TIMER, StrategyTag};

/// One account a strategy may trade in.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AccountSettings {
    /// Venue id.
    pub venue: String,
    /// Account id.
    pub account: String,
}

/// What a strategy may hold, all reserved when the state is built.
#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapacitySettings {
    /// Bytes of the strategy's own state.
    pub state_bytes: u32,
    /// Order facts waiting for a deferred callback.
    pub pending: u32,
    /// Timers the strategy owns, not counting the notification timer.
    pub timers: u16,
    /// Maximum emissions per callback, including notices and decision records.
    pub emissions: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RegistrationSettings {
    /// The compact identity of the strategy; unique.
    pub tag: u16,
    /// The name of the implementation the application composes for this tag.
    pub implementation: String,
    /// The version of the implementation.
    pub version: u32,
    /// Version of the layout of the strategy's state bytes; a snapshot of another version is
    /// refused.
    pub state_schema_version: u32,
    /// The venue and account pairs the strategy may trade in; not empty.
    pub accounts: Vec<AccountSettings>,
    /// The ids of the instruments the strategy may trade and receives data for; not empty.
    pub instruments: Vec<String>,
    /// Whether the strategy may propose closing-auction orders.
    #[serde(default)]
    pub closing_auction: bool,
    /// Whether the strategy may record decisions in the journal. When off, the callback
    /// receives `Refused(RecordDisabled)` and the node commits nothing for that request.
    #[serde(default)]
    pub record: bool,
    /// Immutable text parameters of the implementation.
    #[serde(default)]
    pub parameters: BTreeMap<String, String>,
    pub capacity: CapacitySettings,
}

/// The `strategy` section. An empty list is observation-only operation.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The registered strategies, in ascending tag order; empty is observation-only operation.
    pub registrations: Vec<RegistrationSettings>,
}

/// A configuration refused at startup. `registration` is a position in the list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("strategy.registrations[{registration}]: the tag is used twice")]
    DuplicateTag { registration: usize },
    #[error("strategy.registrations[{registration}]: the implementation name is empty")]
    Implementation { registration: usize },
    #[error(
        "strategy.registrations[{registration}].capacity: every count must be positive and the timers fewer than 65535"
    )]
    Capacity { registration: usize },
    #[error(
        "strategy.registrations[{registration}]: an account or instrument is not valid, or is listed twice"
    )]
    Scope { registration: usize },
    #[error("strategy.registrations[{registration}]: no accounts or no instruments")]
    NoScope { registration: usize },
    #[error("the memory of the strategy partition cannot be reserved")]
    Memory,
}

/// A strategy's immutable parameters.
#[derive(Debug, Clone, Default)]
pub struct Parameters(BTreeMap<String, String>);

impl Parameters {
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

/// One validated registration with where its storage starts.
#[derive(Debug)]
pub(crate) struct Registration {
    pub(crate) tag: StrategyTag,
    pub(crate) implementation: String,
    pub(crate) version: u32,
    pub(crate) schema_version: u32,
    pub(crate) accounts: Box<[Scope]>,
    pub(crate) instruments: Box<[InstrumentId]>,
    pub(crate) closing_auction: bool,
    pub(crate) record: bool,
    pub(crate) parameters: Parameters,
    pub(crate) emissions: u32,
    pub(crate) state: std::ops::Range<usize>,
    pub(crate) timers: std::ops::Range<usize>,
    pub(crate) pending: std::ops::Range<usize>,
}

/// The immutable side of the partition, shared by both banks.
#[derive(Debug)]
pub(crate) struct Tables {
    /// In ascending tag order.
    pub(crate) registrations: Box<[Registration]>,
    pub(crate) state_bytes: usize,
    pub(crate) timer_slots: usize,
    pub(crate) pending_slots: usize,
}

impl Tables {
    pub(crate) fn index(&self, tag: StrategyTag) -> Option<usize> {
        self.registrations.binary_search_by_key(&tag, |r| r.tag).ok()
    }
}

type Scopes = (Box<[Scope]>, Box<[InstrumentId]>);

fn scope_lists(registration: usize, settings: &RegistrationSettings) -> Result<Scopes, SettingsError> {
    let bad = || SettingsError::Scope { registration };
    let mut accounts = Vec::new();
    accounts
        .try_reserve_exact(settings.accounts.len())
        .map_err(|_| SettingsError::Memory)?;
    for account in &settings.accounts {
        accounts.push(Scope::new(&account.venue, &account.account).map_err(|_| bad())?);
    }
    let mut instruments = Vec::new();
    instruments
        .try_reserve_exact(settings.instruments.len())
        .map_err(|_| SettingsError::Memory)?;
    for instrument in &settings.instruments {
        instruments.push(InstrumentId::new(instrument).map_err(|_| bad())?);
    }
    if accounts.is_empty() || instruments.is_empty() {
        return Err(SettingsError::NoScope { registration });
    }
    accounts.sort_unstable();
    instruments.sort_unstable();
    if accounts.windows(2).any(|pair| matches!(pair, [a, b] if a == b))
        || instruments
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a == b))
    {
        return Err(bad());
    }
    Ok((accounts.into_boxed_slice(), instruments.into_boxed_slice()))
}

impl Tables {
    pub(crate) fn build(settings: &Settings) -> Result<Self, SettingsError> {
        let mut order: Vec<usize> = Vec::new();
        order
            .try_reserve_exact(settings.registrations.len())
            .map_err(|_| SettingsError::Memory)?;
        order.extend(0..settings.registrations.len());
        order.sort_by_key(|&index| settings.registrations.get(index).map(|r| r.tag));
        let mut registrations = Vec::new();
        registrations
            .try_reserve_exact(order.len())
            .map_err(|_| SettingsError::Memory)?;
        let (mut state_at, mut timer_at, mut pending_at) = (0_usize, 0_usize, 0_usize);
        for index in order {
            let Some(registration) = settings.registrations.get(index) else {
                continue;
            };
            let capacity = registration.capacity;
            if registrations
                .last()
                .is_some_and(|last: &Registration| last.tag.0 == registration.tag)
            {
                return Err(SettingsError::DuplicateTag { registration: index });
            }
            if registration.implementation.is_empty() {
                return Err(SettingsError::Implementation { registration: index });
            }
            if capacity.state_bytes == 0
                || capacity.pending == 0
                || capacity.timers == 0
                || capacity.timers == NOTIFICATION_TIMER
                || capacity.emissions == 0
            {
                return Err(SettingsError::Capacity { registration: index });
            }
            let (accounts, instruments) = scope_lists(index, registration)?;
            let take = |at: &mut usize, count: usize| {
                let start = *at;
                *at = at.checked_add(count).ok_or(SettingsError::Memory)?;
                Ok::<_, SettingsError>(start..*at)
            };
            let state = take(&mut state_at, capacity.state_bytes as usize)?;
            let timers = take(&mut timer_at, usize::from(capacity.timers))?;
            let pending = take(&mut pending_at, capacity.pending as usize)?;
            registrations.push(Registration {
                tag: StrategyTag(registration.tag),
                implementation: registration.implementation.clone(),
                version: registration.version,
                schema_version: registration.state_schema_version,
                accounts,
                instruments,
                closing_auction: registration.closing_auction,
                record: registration.record,
                parameters: Parameters(registration.parameters.clone()),
                emissions: capacity.emissions,
                state,
                timers,
                pending,
            });
        }
        Ok(Self {
            registrations: registrations.into_boxed_slice(),
            state_bytes: state_at,
            timer_slots: timer_at,
            pending_slots: pending_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;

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
}
