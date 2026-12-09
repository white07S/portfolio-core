//! The order interface: commands that place, change and cancel orders, and the access the
//! connector runs with. It is a third port of the connector, apart from the read-only ones.
//!
//! | request                  | answer                                                     |
//! |--------------------------|------------------------------------------------------------|
//! | `GET /v1/access`         | [`AccessReport`]                                           |
//! | `POST /v1/commands`      | [`CommandAccepted`] with status 200, or a [`CommandError`] |
//!
//! A connector started read-only has no `/v1/commands` route: it answers 404.
//!
//! A write is idempotent on `command_id`: the same id with the same body returns the first
//! answer, and the same id with another body is a [`CommandError::Conflict`], never executed. The
//! connector answers a command only after it has durably recorded it, and answers
//! [`CommandError::Unknown`] when it cannot say what became of it. An accepted command says only
//! that it was taken for delivery: what the broker makes of the order arrives separately.

use crate::decimal::{self, option as decimal_option};
use crate::execution::Side;
use contracts::{AccountId, ClientOrderId, CommandId, ExecutionPhase, InstrumentId, RejectCode, VenueId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// The body of `POST /v1/commands`. `deadline_ms` (Unix epoch, UTC) is when the command stops
/// being worth sending to the broker. `session` and `occurrence` name the one session occurrence
/// whose `phase` the order is for.
///
/// A place names the venue, account and instrument it is for: a connector acts on those, never on
/// its own configuration alone, and refuses a place for one it does not serve. A modify or cancel
/// names none of them: its `client_order_id` ties it to the order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandRequest {
    Place {
        command_id: CommandId,
        /// The order reference the order is given at the broker.
        client_order_id: ClientOrderId,
        venue: VenueId,
        account: AccountId,
        instrument: InstrumentId,
        side: Side,
        #[serde(with = "decimal")]
        quantity: Decimal,
        /// `None` is a market order.
        #[serde(default, with = "decimal_option")]
        limit_price: Option<Decimal>,
        phase: ExecutionPhase,
        session: u64,
        occurrence: u64,
        deadline_ms: i64,
    },
    /// A `None` amount stays as it is.
    Modify {
        command_id: CommandId,
        client_order_id: ClientOrderId,
        #[serde(default, with = "decimal_option")]
        quantity: Option<Decimal>,
        #[serde(default, with = "decimal_option")]
        limit_price: Option<Decimal>,
        phase: ExecutionPhase,
        session: u64,
        occurrence: u64,
        deadline_ms: i64,
    },
    Cancel {
        command_id: CommandId,
        client_order_id: ClientOrderId,
        deadline_ms: i64,
    },
}

impl CommandRequest {
    /// The idempotency key of the write.
    #[must_use]
    pub fn command_id(&self) -> &CommandId {
        match self {
            Self::Place { command_id, .. }
            | Self::Modify { command_id, .. }
            | Self::Cancel { command_id, .. } => command_id,
        }
    }
}

/// The command is durably recorded and will be delivered to the broker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandAccepted {
    pub command_id: CommandId,
}

/// Why a request of the order interface was not accepted. The HTTP status is
/// [`CommandError::status`]; the body is this value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "error", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandError {
    /// Refused for good before any broker call: this command never reaches the broker.
    #[error("the command is refused")]
    Refused { command_id: CommandId, code: RejectCode },
    /// The command id is already used by a different body. This body is never executed.
    #[error("the command id is used by another command")]
    Conflict { command_id: CommandId },
    /// The connector cannot say what became of the command.
    #[error("the outcome of the command is unknown")]
    Unknown { command_id: CommandId },
    /// The credential is missing or not accepted; one answer for every cause.
    #[error("unauthorised")]
    Unauthorised {},
}

impl CommandError {
    /// The HTTP status that goes with this error.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Refused { .. } => 422,
            Self::Conflict { .. } => 409,
            Self::Unknown { .. } => 503,
            Self::Unauthorised {} => 401,
        }
    }
}

/// The answer of `/v1/access`: `read_only` or `read_write`, as the connector was started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessReport {
    pub access: String,
}
