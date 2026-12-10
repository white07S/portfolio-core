//! The signed request, and the approval envelope it becomes. Time is an argument.

use std::fmt::Write as _;

use contracts::{ApprovalDecided, ApprovalScope, CommandId, Envelope, Event, EventId};
use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, UnparsedPublicKey};
use risk_engine::RiskScope;
use serde::Deserialize;

use crate::settings::{Checked, Principal, Settings};

/// How far ahead of this clock a signer's clock may be, in milliseconds.
const MAX_AHEAD_MS: i64 = 5_000;

/// What an operator signs: the exact bytes of this JSON object.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    request_id: CommandId,
    approved: bool,
    scope: ApprovalScope,
    /// Used once per credential.
    nonce: String,
    signed_at_ms: i64,
    /// The request is refused from this time.
    expires_at_ms: i64,
    /// The decision is void from this time.
    valid_until_ms: Option<i64>,
}

/// A request that passed every check but replay.
pub(crate) struct Accepted {
    pub(crate) credential: String,
    pub(crate) nonce: String,
    /// The last time at which the request's age lets it be accepted.
    pub(crate) acceptable_until_ms: i64,
    pub(crate) envelope: Envelope,
}

/// The envelope of `body`, if `credential` signed it, it is in time and its scope is one of the
/// credential's. Why it is not is never said.
///
/// The envelope depends on the request and the settings alone, not on `now_ms`, and its id is a
/// digest of its content: the same decision published again is the same delivery.
pub(crate) fn accept(
    settings: &Settings,
    checked: &Checked,
    credential: &str,
    signature: &[u8],
    body: &[u8],
    now_ms: i64,
) -> Option<Accepted> {
    let principal = checked
        .principals
        .iter()
        .find(|principal| principal.name == credential)?;
    UnparsedPublicKey::new(&ED25519, &principal.key)
        .verify(body, signature)
        .ok()?;
    let request: Request = serde_json::from_slice(body).ok()?;
    let max_age = i64::try_from(settings.max_age).ok()?;
    let nonce_length = request.nonce.len();
    let in_time = request.signed_at_ms <= now_ms.checked_add(MAX_AHEAD_MS)?
        && now_ms.checked_sub(request.signed_at_ms)? <= max_age
        && now_ms < request.expires_at_ms;
    if request.version != 1
        || !(16..=64).contains(&nonce_length)
        || !in_time
        || !may_name(principal, &request.scope)?
    {
        return None;
    }
    let valid_until_ms = match request.valid_until_ms {
        Some(stated) => stated,
        None => request
            .signed_at_ms
            .checked_add(i64::try_from(settings.validity).ok()?)?,
    };
    let mut envelope = Envelope {
        id: EventId::new("approval").ok()?,
        occurred_at_ms: request.signed_at_ms,
        source: checked.source.clone(),
        subject: checked.subject.clone(),
        event: Event::ApprovalDecided(ApprovalDecided {
            request_id: request.request_id,
            approved: request.approved,
            scope: request.scope,
            principal: principal.tag,
            expires_at_ns: valid_until_ms.checked_mul(1_000_000)?,
        }),
    };
    envelope.id = content_id(&envelope)?;
    Some(Accepted {
        credential: principal.name.clone(),
        nonce: request.nonce,
        acceptable_until_ms: request.signed_at_ms.checked_add(max_age)?,
        envelope,
    })
}

fn may_name(principal: &Principal, scope: &ApprovalScope) -> Option<bool> {
    let wanted = match scope {
        ApprovalScope::Node {} => RiskScope::Node,
        ApprovalScope::Account { venue, account } => {
            RiskScope::Account(orders::Scope::new(venue.as_str(), account.as_str()).ok()?)
        }
        ApprovalScope::Strategy { strategy } => RiskScope::Strategy(ids::StrategyTag(*strategy)),
        ApprovalScope::Instrument { instrument } => RiskScope::Instrument(*instrument),
    };
    Some(
        principal
            .scopes
            .iter()
            .any(|held| *held == RiskScope::Node || *held == wanted),
    )
}

fn content_id(envelope: &Envelope) -> Option<EventId> {
    let mut id = "approval-".to_owned();
    for byte in digest(&SHA256, envelope.encode().ok()?.as_bytes()).as_ref() {
        write!(id, "{byte:02x}").ok()?;
    }
    EventId::new(id).ok()
}
