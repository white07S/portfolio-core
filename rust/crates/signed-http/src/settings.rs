//! The checks of the settings both endpoints have.

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use contracts::{Source, Subject};
use facts_nats::{ConnectError, InboxPrefix, NatsPublisher};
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
    #[error("no credential, or two with one name or one key")]
    BadPrincipals,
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

/// The encodings of the points of Ed25519's small-order subgroup, canonical and not. A public key
/// that is one of them (the all-zero key among them) verifies a signature for some bodies
/// without any secret.
const LOW_ORDER: [[u8; 32]; 14] = [
    point(0x00, 0x00, 0x00),
    point(0x00, 0x00, 0x80),
    point(0x01, 0x00, 0x00),
    point(0x01, 0x00, 0x80),
    point(0xec, 0xff, 0x7f),
    point(0xec, 0xff, 0xff),
    point(0xed, 0xff, 0x7f),
    point(0xed, 0xff, 0xff),
    point(0xee, 0xff, 0x7f),
    point(0xee, 0xff, 0xff),
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67, 0x0f, 0x2a,
        0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac, 0x03, 0x7a,
    ],
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67, 0x0f, 0x2a,
        0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac, 0x03, 0xfa,
    ],
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98, 0xf0, 0xd5,
        0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53, 0xfc, 0x05,
    ],
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98, 0xf0, 0xd5,
        0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53, 0xfc, 0x85,
    ],
];

/// The encoding whose first byte is `first`, last byte `last` and others all `middle`.
const fn point(first: u8, middle: u8, last: u8) -> [u8; 32] {
    let mut bytes = [middle; 32];
    bytes[0] = first;
    bytes[31] = last;
    bytes
}

/// The 32-byte Ed25519 public key in `path`, as base64. A key of small order is refused.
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
    if key.len() != 32 || LOW_ORDER.iter().any(|low| low.as_slice() == key) {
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
    /// Reply subject prefix (omit for `_INBOX`). Use nonempty dot-separated tokens without
    /// whitespace, control characters, `*` or `>`. Like `urls` and `secret_file`, this belongs
    /// to the stream manifest. Adding, changing or removing it requires a new stream.
    #[serde(
        default,
        deserialize_with = "InboxPrefix::read",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub inbox_prefix: Option<InboxPrefix>,
}

impl BrokerSettings {
    /// Connect the endpoint's publisher with its own reply permissions.
    pub async fn connect(&self) -> Result<NatsPublisher, ConnectError> {
        NatsPublisher::connect_with_inbox_prefix(
            &self.urls,
            self.user.as_deref(),
            self.secret_file.as_deref(),
            self.inbox_prefix.as_ref(),
        )
        .await
    }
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
