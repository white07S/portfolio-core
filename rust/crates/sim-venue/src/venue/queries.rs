//! What the venue answers to a read-only question, from what it holds.

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId};
use ids::VenueOrderId;
use money::Size;
use node::{Completeness, ReconciliationRow, VenueFact};
use node_runtime::Query;
use orders::{OrderEvent, Scope};

use super::{Kind, Life, SimError, SimVenue, Timed};

/// The answer to one [`Query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    /// When the answer becomes visible: at once, or when a dropped link returns.
    pub at: Timestamp,
    /// The answer itself, oldest first.
    pub facts: Vec<VenueFact>,
    /// What time passing up to the question caused, as [`SimVenue::poll`] would report it.
    pub reports: Vec<Timed>,
}

impl SimVenue {
    /// Answers a question as of `now`, from everything the venue holds, reports not yet visible
    /// or lost with a dropped link included. Asking changes no order; script entries do not
    /// count it as a command.
    ///
    /// A command the venue has not received, or one for another account, is answered
    /// [`VenueFact::CommandNotFound`]. A report of another account is empty and not complete.
    pub fn on_query(&mut self, now: Timestamp, query: &Query) -> Result<Answered, SimError> {
        let mut reports = Vec::new();
        self.expire(now, &mut reports)?;
        let reports = self.deliver(now, reports);
        let facts = match *query {
            Query::Command {
                scope,
                command_id,
                client_order_id,
            } => self.command_answer(now, scope, command_id, client_order_id),
            Query::Report {
                scope,
                request_id,
                since,
            } => self.report_answer(now, scope, request_id, since)?,
        };
        Ok(Answered {
            at: self.down_until.unwrap_or(now),
            facts,
            reports,
        })
    }

    fn command_answer(
        &self,
        now: Timestamp,
        scope: Scope,
        command_id: CommandId,
        client_order_id: ClientOrderId,
    ) -> Vec<VenueFact> {
        // A repeated send is refused; what the command did is what the first taken one did.
        let sends = || {
            self.received
                .iter()
                .filter(|seen| seen.command_id == command_id && seen.client_order_id == client_order_id)
        };
        let seen = sends()
            .find(|seen| seen.refused.is_none())
            .or_else(|| sends().next());
        let Some(seen) = seen.filter(|_| scope == self.config.scope) else {
            return vec![VenueFact::CommandNotFound {
                scope,
                command_id,
                client_order_id,
                observed_at: now,
            }];
        };
        let order = |event| VenueFact::Order {
            scope,
            client_order_id,
            event,
        };
        if let (Kind::Place, Some(code)) = (seen.kind, seen.refused) {
            return vec![order(OrderEvent::Rejected { code })];
        }
        let mut facts = Vec::new();
        if let Some(entry) = self.orders.iter().find(|entry| entry.id == client_order_id) {
            facts.push(order(OrderEvent::Acknowledged));
            // Before the fills, which may be more than the order was first placed for. A
            // modify's terms are told only while they are the order's: a later modify replaced
            // them, and a filled or cancelled order takes no change.
            if seen.kind == Kind::Modify
                && seen.refused.is_none()
                && matches!(entry.life, Life::Open(_))
                && self.last_modify(client_order_id) == Some(command_id)
            {
                facts.push(order(OrderEvent::Modified {
                    quantity: entry.quantity,
                    limit_price: Some(entry.limit),
                }));
            }
            facts.extend(
                self.executions
                    .iter()
                    .filter(|execution| execution.client_order_id == client_order_id)
                    .cloned()
                    .map(VenueFact::Execution),
            );
            if matches!(entry.life, Life::Cancelled) {
                facts.push(order(OrderEvent::Cancelled));
            }
        }
        match (seen.kind, seen.refused) {
            (Kind::Place, _) => {}
            (_, None) => facts.push(order(OrderEvent::CommandConfirmed { command_id })),
            (_, Some(code)) => facts.push(order(OrderEvent::CommandRefused { command_id, code })),
        }
        facts
    }

    /// The modify whose terms the order has now.
    fn last_modify(&self, client_order_id: ClientOrderId) -> Option<CommandId> {
        self.received
            .iter()
            .rev()
            .find(|seen| {
                seen.client_order_id == client_order_id && seen.kind == Kind::Modify && seen.refused.is_none()
            })
            .map(|seen| seen.command_id)
    }

    /// The open orders, then the executions since `since`, then the end marker.
    fn report_answer(
        &self,
        now: Timestamp,
        scope: Scope,
        request_id: CommandId,
        since: Timestamp,
    ) -> Result<Vec<VenueFact>, SimError> {
        let served = scope == self.config.scope;
        let row = |row| VenueFact::ReconciliationRow {
            request_id,
            scope,
            row,
        };
        let mut facts = Vec::new();
        if served {
            for (number, entry) in (1_u64..).zip(&self.orders) {
                if !matches!(entry.life, Life::Open(_)) {
                    continue;
                }
                facts.push(row(ReconciliationRow::Order {
                    client_order_id: entry.id,
                    venue_order_id: VenueOrderId::new(format!("sim-order-{number}"))?,
                    quantity: entry.quantity,
                    filled: Size::from_decimal(entry.filled)?,
                    phase: entry.phase,
                }));
            }
            facts.extend(
                self.executions
                    .iter()
                    .filter(|execution| execution.fill.executed_at >= since)
                    .map(|execution| row(ReconciliationRow::Execution(execution.clone()))),
            );
        }
        let rows = u64::try_from(facts.len()).map_err(|_| SimError::ExecutionCounter)?;
        facts.push(VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows,
            cutoff: now,
            // It reports no holdings: it holds no cash, and takes no account's holdings over.
            complete: Completeness {
                orders: served,
                executions: served,
                positions: false,
                cash: false,
            },
        });
        Ok(facts)
    }
}
