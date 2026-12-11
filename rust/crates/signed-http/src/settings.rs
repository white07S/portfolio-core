//! The checks of the settings both endpoints have.

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use contracts::{Source, Subject};
use risk_engine::{RiskScope, ScopeKind, scope_of};
use serde::{Deserialize, Serialize};

/// Largest `max_age` and `validity`, so that times computed from them stay representable.
const MAX_PERIOD_MS: u64 = 365 * 24 * 60 * 60 * 1_000;

/// Which common setting was refused. Each endpoint names it by its own option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SettingError {
    #[error("not an address and a port")]
    BadListen,
    #[error("not a loopback address")]
    PlaintextNotLoopback,
    #[error("an unreadable, writable-by-others or non-base64 key file")]
    BadKey,
    #[error("not a positive period of at most 365 days")]
    BadDuration,
    #[error("not a publisher and one subject")]
    BadPublisher,
    #[error("not nats:// or tls:// addresses, tls:// unless loopback")]
    BadBroker,
}

/// The address of a listen setting. Only loopback is accepted: the endpoints speak plain HTTP.
pub fn check_listen(listen: &str) -> Result<SocketAddr, SettingError> {
    let listen: SocketAddr = listen.parse().map_err(|_| SettingError::BadListen)?;
    if !listen.ip().is_loopback() {
        return Err(SettingError::PlaintextNotLoopback);
    }
    Ok(listen)
}

/// `milliseconds` as a period of 1 millisecond to 365 days.
pub fn period(milliseconds: u64) -> Result<i64, SettingError> {
    i64::try_from(milliseconds)
        .ok()
        .filter(|_| (1..=MAX_PERIOD_MS).contains(&milliseconds))
        .ok_or(SettingError::BadDuration)
}

/// The publisher and the one subject (no empty part, no wildcard) envelopes are published on.
pub fn check_publisher(publisher: &str, subject: &str) -> Result<(Source, Subject), SettingError> {
    let source = Source::new(publisher).map_err(|_| SettingError::BadPublisher)?;
    let subject = Subject::new(subject).map_err(|_| SettingError::BadPublisher)?;
    if subject.as_str().split('.').any(str::is_empty) {
        return Err(SettingError::BadPublisher);
    }
    Ok((source, subject))
}

/// The broker's addresses are acceptable, and a user comes with a secret.
pub fn check_broker(
    urls: &[String],
    user: Option<&str>,
    secret_file: Option<&str>,
) -> Result<(), SettingError> {
    facts_nats::requires_tls(urls).map_err(|_| SettingError::BadBroker)?;
    if user.is_some() && secret_file.is_none() {
        return Err(SettingError::BadBroker);
    }
    Ok(())
}

/// A credential name a header can carry: not empty, printable ASCII.
#[must_use]
pub fn credential_name_ok(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The 32-byte Ed25519 public key in `path`, as base64.
pub fn read_key(path: &str) -> Result<Vec<u8>, SettingError> {
    // A public key is no secret, but whoever can write it can sign.
    let mode = std::fs::metadata(path)
        .map_err(|_| SettingError::BadKey)?
        .permissions()
        .mode();
    if mode & 0o022 != 0 {
        return Err(SettingError::BadKey);
    }
    let text = std::fs::read_to_string(path).map_err(|_| SettingError::BadKey)?;
    let key = STANDARD.decode(text.trim()).map_err(|_| SettingError::BadKey)?;
    if key.len() != 32 {
        return Err(SettingError::BadKey);
    }
    Ok(key)
}

/// How to reach the message broker; for [`facts_nats::NatsPublisher::connect`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BrokerSettings {
    /// The broker's addresses.
    pub urls: Vec<String>,
    /// The user name; without it the secret is used as a token.
    pub user: Option<String>,
    /// A file holding the password of `user`, or the token, readable by its owner only.
    pub secret_file: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ScopeName {
    Node,
    Account,
    Strategy,
    Instrument,
}

/// A scope, written as in `controls.principals`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ScopeSettings {
    /// What the scope covers; it needs the fields named for it, and no others.
    pub scope: ScopeName,
    /// Venue id; for `account`.
    pub venue: Option<String>,
    /// Account id; for `account`.
    pub account: Option<String>,
    /// Strategy registration number; for `strategy`.
    pub strategy: Option<u16>,
    /// Instrument id; for `instrument`.
    pub instrument: Option<String>,
}

impl ScopeSettings {
    /// The scope, or `None` when a field is missing, extra or not a valid id.
    #[must_use]
    pub fn checked(&self) -> Option<RiskScope> {
        let kind = match self.scope {
            ScopeName::Node => ScopeKind::Node,
            ScopeName::Account => ScopeKind::Account,
            ScopeName::Strategy => ScopeKind::Strategy,
            ScopeName::Instrument => ScopeKind::Instrument,
        };
        scope_of(kind, &self.venue, &self.account, self.strategy, &self.instrument)
    }
}

/// Whether a credential holding `held` may name `wanted`: `node` lets it name any scope.
#[must_use]
pub fn covers(held: &[RiskScope], wanted: &RiskScope) -> bool {
    held.iter().any(|held| *held == RiskScope::Node || held == wanted)
}
