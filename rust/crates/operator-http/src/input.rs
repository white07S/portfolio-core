//! The node's end: the node input of an operator-command envelope.

use contracts::{Envelope, Event};
use inbox::PoisonReason;
use node::{Input, SourceTag};

use crate::command::node_input;

/// The node input of the operator-command envelope delivered from `from`, for the translation
/// you give `facts_nats::FactsInbound`. `operators` is the tag of the operator endpoint's
/// publisher.
///
/// Anything else is refused: a command from another publisher, or another event from this one.
/// Controls then judges the command against the principal's roles and the node's state.
pub fn operator_input(
    operators: SourceTag,
    from: SourceTag,
    envelope: &Envelope,
) -> Result<Input, PoisonReason> {
    let Event::OperatorCommand(commanded) = &envelope.event else {
        return Err(PoisonReason::UnknownType);
    };
    if from != operators {
        return Err(PoisonReason::UnknownType);
    }
    node_input(commanded)
        .map(Input::Operator)
        .ok_or(PoisonReason::Undecodable)
}
