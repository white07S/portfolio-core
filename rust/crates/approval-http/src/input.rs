//! The node's end: the node input of an approval envelope.

use clock::Timestamp;
use contracts::{ApprovalDecided, ApprovalScope, Envelope, Event};
use inbox::PoisonReason;
use node::{Approval, Input, PrincipalTag, Scope, SourceTag};

/// The node input of the approval envelope delivered from `from`, for the translation you give
/// `facts_nats::FactsInbound`. `approvals` is the tag of the approval endpoint's publisher.
///
/// Anything else is refused: an approval from another publisher, or another event from this one.
/// Controls then judges the decision against its current state.
pub fn approval_input(
    approvals: SourceTag,
    from: SourceTag,
    envelope: &Envelope,
) -> Result<Input, PoisonReason> {
    let Event::ApprovalDecided(decided) = &envelope.event else {
        return Err(PoisonReason::UnknownType);
    };
    if from != approvals {
        return Err(PoisonReason::UnknownType);
    }
    let ApprovalDecided {
        request_id,
        approved,
        scope,
        principal,
        expires_at_ns,
    } = decided;
    let scope = match scope {
        ApprovalScope::Node {} => Scope::Node,
        ApprovalScope::Account { venue, account } => Scope::Account(
            orders::Scope::new(venue.as_str(), account.as_str()).map_err(|_| PoisonReason::Undecodable)?,
        ),
        ApprovalScope::Strategy { strategy } => Scope::Strategy(ids::StrategyTag(*strategy)),
        ApprovalScope::Instrument { instrument } => Scope::Instrument(*instrument),
    };
    Ok(Input::Approval(Approval {
        request_id: *request_id,
        approved: *approved,
        scope,
        principal: PrincipalTag(*principal),
        expires_at: Timestamp::from_unix_nanos(*expires_at_ns),
    }))
}
