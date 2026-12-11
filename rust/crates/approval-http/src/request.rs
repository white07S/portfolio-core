//! The signed request, and the approval envelope it becomes. Time is an argument.

use contracts::{ApprovalDecided, ApprovalScope, CommandId, Envelope, Event, EventId};
use risk_engine::RiskScope;
use serde::Deserialize;

use signed_http::{Accepted, acceptable_until, content_id, covers, verify};

use crate::settings::{Checked, Principal};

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

/// The envelope of `body`, if `credential` signed it, it is in time and its scope is one of the
/// credential's. Why it is not is never said.
///
/// The envelope depends on the request and the settings alone, not on `now_ms`, and its id is a
/// digest of its content: the same decision published again is the same delivery.
pub(crate) fn accept(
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
    if !verify(&principal.key, body, signature) {
        return None;
    }
    let request: Request = serde_json::from_slice(body).ok()?;
    let acceptable_until_ms = acceptable_until(
        checked.max_age_ms,
        now_ms,
        &request.nonce,
        request.signed_at_ms,
        request.expires_at_ms,
    )?;
    if request.version != 1 || !may_name(principal, &request.scope)? {
        return None;
    }
    let valid_until_ms = match request.valid_until_ms {
        Some(stated) => stated,
        None => request.signed_at_ms.checked_add(checked.validity_ms)?,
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
    envelope.id = content_id("approval", &envelope)?;
    Some(Accepted {
        credential: principal.name.clone(),
        nonce: request.nonce,
        acceptable_until_ms,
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
    Some(covers(&principal.scopes, &wanted))
}
