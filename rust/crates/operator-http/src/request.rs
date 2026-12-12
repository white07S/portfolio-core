//! The signed request, and the operator-command envelope it becomes. Time is an argument.

use contracts::{CommandId, Envelope, Event, EventId, OperatorCommand, OperatorCommanded};
use serde::Deserialize;
use signed_http::{Accepted, Principal, acceptable_until, authenticate, content_id, covers};

use crate::command::{Naming, naming, node_input};
use crate::settings::Checked;

/// What an operator signs: the exact bytes of this JSON object.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    command_id: CommandId,
    /// Used once per credential.
    nonce: String,
    signed_at_ms: i64,
    /// The request is refused from this time.
    expires_at_ms: i64,
    command: OperatorCommand,
}

/// The envelope of `body`, if `credential` signed it, it is in time, the node can read its
/// command and the command's scope is one of the credential's. Why it is not is never said.
///
/// The envelope depends on the request and the settings alone, not on `now_ms`, and its id is a
/// digest of its content. The envelope holds the signing time but no nonce: the same request sent
/// again is the same delivery, a command signed again at another time is another, and one signed
/// again with a new nonce at the same signing time is the same envelope.
pub(crate) fn accept(
    checked: &Checked,
    credential: &str,
    signature: &[u8],
    body: &[u8],
    now_ms: i64,
) -> Option<Accepted> {
    let principal = authenticate(&checked.principals, credential, signature, body)?;
    let request: Request = serde_json::from_slice(body).ok()?;
    let acceptable_until_ms = acceptable_until(
        checked.max_age_ms,
        now_ms,
        &request.nonce,
        request.signed_at_ms,
        request.expires_at_ms,
    )?;
    let commanded = OperatorCommanded {
        command_id: request.command_id,
        principal: principal.tag,
        expires_at_ms: request.expires_at_ms,
        command: request.command,
    };
    if request.version != 1 || !may_name(principal, &commanded)? {
        return None;
    }
    let mut envelope = Envelope {
        id: EventId::new("operator").ok()?,
        occurred_at_ms: request.signed_at_ms,
        source: checked.source.clone(),
        subject: checked.subject.clone(),
        event: Event::OperatorCommand(commanded),
    };
    envelope.id = content_id("operator", &envelope)?;
    Some(Accepted {
        credential: principal.name.clone(),
        nonce: request.nonce,
        acceptable_until_ms,
        envelope,
    })
}

/// `None` when the node cannot read the command; `Some(false)` when it names a scope the
/// credential does not hold. A cancel names an order, not a scope: the node decides whether the
/// principal holds the role in the order's scope.
fn may_name(principal: &Principal, commanded: &OperatorCommanded) -> Option<bool> {
    node_input(commanded)?;
    match naming(&commanded.command) {
        Naming::Scope(scope) => Some(covers(&principal.scopes, &node::risk_scope(scope))),
        Naming::NoScope => Some(true),
        Naming::Unreadable => None,
    }
}
