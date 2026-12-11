//! What recovery asks of the venue, and whether an unknown command may be sent again. Values and
//! one pure rule; the partition's side is in `state`.

use clock::Timestamp;
use ids::{ClientOrderId, CommandId, PhaseId};
use money::{Quantity, Size};
use orders::{Execution, Scope};

/// How far a command's delivery is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SendState {
    /// Staged; no result of sending it has come back.
    #[default]
    Staged,
    /// The venue has it, or has answered for it definitively.
    Delivered,
    /// It may or may not have taken effect. `since` is when that was recorded.
    Unknown { since: Timestamp },
}

/// A question that changes nothing at the venue. It is recorded with the turn; the port that
/// asks it is the composition's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// What became of one command, under its original ids.
    Command {
        scope: Scope,
        command_id: CommandId,
        client_order_id: ClientOrderId,
    },
    /// The open orders of an account and its executions since `since`.
    Report {
        scope: Scope,
        request_id: CommandId,
        since: Timestamp,
    },
}

/// What a venue guarantees about its answers and about repeated sends. By default, nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VenueGuarantees {
    /// A command the venue says it has not seen can never take effect later.
    pub absence_is_final: bool,
    /// The same command id sent again takes effect at most once.
    pub idempotent_resend: bool,
}

/// Whether a command the venue has not seen may be sent again, under its own id and payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    /// Safe, once it has been cleared again on current state.
    Resend,
    /// Its deadline has passed. It stays unknown.
    Expired,
    /// The venue gives no guarantee that makes a second send safe. It stays unknown.
    Unproven,
    /// The venue looked before the outcome was recorded as unknown. It stays unknown.
    EarlyObservation,
    /// Its outcome is not unknown, so there is nothing to retry.
    NotUnknown,
}

impl Retry {
    /// The decision for a command in state `send` with `deadline_ms`, after the venue answered
    /// at `observed_at` that it has not seen it. The observation is compared with the time the
    /// outcome was recorded as it stands; the deadline in whole milliseconds.
    #[must_use]
    pub fn decide(
        send: SendState,
        deadline_ms: i64,
        observed_at: Timestamp,
        now: Timestamp,
        venue: VenueGuarantees,
    ) -> Self {
        let SendState::Unknown { since } = send else {
            return Self::NotUnknown;
        };
        if crate::state::millis(now) >= deadline_ms {
            Self::Expired
        } else if observed_at < since {
            Self::EarlyObservation
        } else if venue.absence_is_final || venue.idempotent_resend {
            Self::Resend
        } else {
            Self::Unproven
        }
    }
}

/// One open order as a report lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportOrder {
    pub client_order_id: ClientOrderId,
    pub quantity: Quantity,
    pub filled: Size,
    pub phase: PhaseId,
}

/// One row of an order report that execution compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportRow {
    Order(ReportOrder),
    Execution(Execution),
}

/// The end marker of a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportEnd {
    /// How many rows the report has, those execution does not compare included.
    pub rows: u64,
    /// The venue asserts that the report holds every open order and every execution asked for.
    pub complete: bool,
    /// When the venue observed what the report says.
    pub cutoff: Timestamp,
}

/// How a report compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportResult {
    Agreed,
    Differs,
    /// Rows are missing, repeated or not asserted complete, or the venue looked before the
    /// report was asked for. What was unknown stays unknown.
    Incomplete,
}

/// The report being staged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingReport {
    pub request_id: CommandId,
    pub scope: Scope,
    /// The rows seen so far.
    pub received: u64,
    /// A row did not fit `execution.capacity.report_rows`.
    pub overflowed: bool,
    /// When it was asked for.
    pub requested_at: Timestamp,
    /// How far the comparison has come; `None` until the end marker arrives.
    pub comparison: Option<Comparison>,
}

/// A report that ended complete and agreed with the partition, kept for its account until the
/// next report of that account is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportAgreement {
    pub scope: Scope,
    /// The report that agreed.
    pub request_id: CommandId,
    /// When it was asked for.
    pub requested_at: Timestamp,
    /// The cutoff its end marker gave.
    pub cutoff: Timestamp,
}

/// The cursor of a comparison, which takes as many turns as the report needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparison {
    /// The report holds all it was asked for.
    pub complete: bool,
    /// The cutoff the end marker gave.
    pub cutoff: Timestamp,
    /// Command ids made when the comparison began. Orders placed later are not part of it.
    pub issued: u64,
    /// Staged rows compared: the orders first, then the executions.
    pub rows: usize,
    /// The last of the partition's orders compared, in client order id order.
    pub after: Option<ClientOrderId>,
    /// Something differed, and the halt was asked for.
    pub differs: bool,
}
