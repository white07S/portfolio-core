//! The result mapping: what the client saw of one write, as the node's [`Transport`]. This is the
//! unknown-outcome rule, and the only place it is decided.

use connector_wire::orders::{CommandAccepted, CommandError};
use contracts::CommandId;
use node::Code;
use node_runtime::Transport;
use orders::CommandOutcome;

/// What one write call came to.
#[derive(Debug)]
pub(crate) enum Seen {
    /// No connection was made, so no byte of the request left.
    NotConnected,
    /// The call failed after the request may have been written: a timeout, a reset, a body that
    /// could not be read or was too long.
    Lost,
    /// A whole answer.
    Answer { status: u16, body: Vec<u8> },
}

/// Only two answers are definite, and both must name the command asked about: status 200 with
/// [`CommandAccepted`], and a 4xx with [`CommandError::Refused`]. Everything else after the
/// request may have been written is unknown. That includes a conflict, because an earlier command
/// of the same id may be at the broker, and `unauthorised`, which names no command.
pub(crate) fn transport(command_id: CommandId, seen: &Seen) -> Transport {
    let outcome = match seen {
        Seen::NotConnected => return Transport::NotSent(Code::VenueUnreachable),
        Seen::Lost => CommandOutcome::Unknown,
        Seen::Answer { status: 200, body } => match serde_json::from_slice::<CommandAccepted>(body) {
            Ok(accepted) if accepted.command_id == command_id => CommandOutcome::Success,
            Ok(_) | Err(_) => CommandOutcome::Unknown,
        },
        Seen::Answer {
            status: 400..=499,
            body,
        } => match serde_json::from_slice::<CommandError>(body) {
            Ok(CommandError::Refused {
                command_id: refused,
                code,
            }) if refused == command_id => CommandOutcome::Refused { code },
            Ok(
                CommandError::Refused { .. }
                | CommandError::Conflict { .. }
                | CommandError::Unknown { .. }
                | CommandError::Unauthorised {},
            )
            | Err(_) => CommandOutcome::Unknown,
        },
        Seen::Answer { .. } => CommandOutcome::Unknown,
    };
    Transport::Called(outcome)
}

#[cfg(test)]
mod tests {
    use contracts::RejectCode;

    use super::*;

    #[test]
    fn every_transport_event_maps_as_the_table_says() {
        let called = Transport::Called;
        let unknown = || called(CommandOutcome::Unknown);
        let answer = |status, body: &str| Seen::Answer {
            status,
            body: body.as_bytes().to_vec(),
        };
        let ours = r#"{"command_id":"CMD-1"}"#;
        let refused = r#"{"error":"refused","command_id":"CMD-1","code":"invalid_price"}"#;
        let table = [
            (Seen::NotConnected, Transport::NotSent(Code::VenueUnreachable)),
            (Seen::Lost, unknown()),
            (answer(200, ours), called(CommandOutcome::Success)),
            (
                answer(422, refused),
                called(CommandOutcome::Refused {
                    code: RejectCode::InvalidPrice,
                }),
            ),
            (answer(200, r#"{"command_id":"CMD-2"}"#), unknown()),
            (answer(200, "accepted"), unknown()),
            (answer(200, r#"{"command_id":"CMD-1","x":1}"#), unknown()),
            (answer(201, ours), unknown()),
            (answer(422, &refused.replace("CMD-1", "CMD-2")), unknown()),
            (answer(500, refused), unknown()),
            (
                answer(409, r#"{"error":"conflict","command_id":"CMD-1"}"#),
                unknown(),
            ),
            (answer(401, r#"{"error":"unauthorised"}"#), unknown()),
            (answer(404, ""), unknown()),
            (
                answer(503, r#"{"error":"unknown","command_id":"CMD-1"}"#),
                unknown(),
            ),
            (answer(302, ""), unknown()),
        ];
        let command_id = CommandId::new("CMD-1").unwrap();
        for (seen, expected) in table {
            assert_eq!(transport(command_id, &seen), expected, "{seen:?}");
        }
    }
}
