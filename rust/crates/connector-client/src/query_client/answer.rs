//! One question: the reads it takes, and what the connector's records mean as venue facts.

use std::sync::Arc;
use std::time::Duration;

use clock::{Clock, Timestamp};
use connector_wire::execution::{
    Execution as WireExecution, ExecutionError, Executions, OpenOrders, Order, OrderLookup, Side,
};
use contracts::OrderSide;
use ids::{ClientOrderId, CommandId, ExecutionId, PhaseId, SessionId, VenueOrderId};
use instruments::InstrumentSet;
use money::{Price, Quantity, Size};
use node::{Query, ReconciliationRow, VenueFact};
use node_runtime::QueryAnswer;
use orders::{Execution, Fill, OrderEvent, Scope};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, Url};
use serde::de::DeserializeOwned;
use venue_contract::Behaviour;

use super::{QueryFault, QueryFaultKind};
use crate::http::{bounded_body, route};
use crate::retry::{Failure, retrying};
use crate::settings::RetrySettings;

/// The longest answer that is read: the open orders or recent executions of one account.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// What one question came to.
#[derive(Debug, Default)]
pub(super) struct Answered {
    pub(super) parts: Vec<QueryAnswer>,
    pub(super) faults: Vec<QueryFault>,
}

impl Answered {
    pub(super) fn fault(query: Query, kind: QueryFaultKind) -> Self {
        Self {
            parts: Vec::new(),
            faults: vec![QueryFault { query, kind }],
        }
    }
}

pub(super) struct Link {
    pub(super) http: Client,
    pub(super) endpoint: Url,
    pub(super) authorization: HeaderValue,
    pub(super) retry: RetrySettings,
    pub(super) behaviour: Behaviour,
    pub(super) instruments: Arc<InstrumentSet>,
    pub(super) clock: Arc<dyn Clock + Send + Sync>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link").finish_non_exhaustive()
    }
}

impl Link {
    pub(super) async fn answer(&self, query: Query) -> Answered {
        // Taken before the first read: the venue looked no earlier than this.
        let asked_at = self.clock.now();
        let answered = match query {
            Query::Command {
                scope,
                command_id,
                client_order_id,
            } => {
                self.command(query, asked_at, scope, command_id, client_order_id)
                    .await
            }
            Query::Report {
                scope,
                request_id,
                since,
            } => self.report(query, asked_at, scope, request_id, since).await,
        };
        answered.unwrap_or_else(|kind| Answered::fault(query, kind))
    }

    async fn command(
        &self,
        query: Query,
        observed_at: Timestamp,
        scope: Scope,
        command_id: CommandId,
        client_order_id: ClientOrderId,
    ) -> Result<Answered, QueryFaultKind> {
        let url = self.lookup_url(client_order_id)?;
        let mut answered = Answered::default();
        let part = |fact| QueryAnswer {
            query,
            observed_at,
            fact,
        };
        let Some(found) = self.read::<OrderLookup>(&url).await? else {
            // The absence-proof rule: only a venue that declares it proves absence.
            if !self.behaviour.absence_is_final {
                return Err(QueryFaultKind::NotSeen);
            }
            answered.parts.push(part(VenueFact::CommandNotFound {
                scope,
                command_id,
                client_order_id,
                observed_at,
            }));
            return Ok(answered);
        };
        let ours =
            |id: &str, account: &str| id == client_order_id.as_str() && account == scope.account().as_str();
        let about_it = found
            .order
            .iter()
            .all(|order| ours(&order.client_order_id, &order.account))
            && found
                .executions
                .iter()
                .all(|fill| ours(&fill.client_order_id, &fill.account));
        if !about_it || (found.order.is_none() && found.executions.is_empty()) {
            return Err(QueryFaultKind::BadAnswer);
        }
        let event = |event| VenueFact::Order {
            scope,
            client_order_id,
            event,
        };
        let status = found.order.as_ref().map(|order| standing(&order.status));
        let left_out = QueryFault {
            query,
            kind: QueryFaultKind::LeftOut,
        };
        match status {
            Some(Standing::Accepted | Standing::Cancelled) => {
                answered.parts.push(part(event(OrderEvent::Acknowledged)));
            }
            Some(Standing::Unsettled) => answered.faults.push(left_out),
            None => {}
        }
        for fill in &found.executions {
            match self.execution(scope, fill) {
                Some(execution) => answered.parts.push(part(VenueFact::Execution(execution))),
                None => answered.faults.push(left_out),
            }
        }
        // After the fills, which came before it, and only with all of them: an end told without
        // a fill would close the order with less filled than the venue says.
        if status == Some(Standing::Cancelled) && answered.faults.is_empty() {
            answered.parts.push(part(event(OrderEvent::Cancelled)));
        }
        Ok(answered)
    }

    async fn report(
        &self,
        query: Query,
        cutoff: Timestamp,
        scope: Scope,
        request_id: CommandId,
        since: Timestamp,
    ) -> Result<Answered, QueryFaultKind> {
        let url = |name| route(&self.endpoint, name).map_err(|_| QueryFaultKind::Refused);
        let since = jiff::Timestamp::from_nanosecond(i128::from(since.unix_nanos()))
            .map_err(|_| QueryFaultKind::Refused)?;
        let mut executions = url("executions")?;
        executions
            .query_pairs_mut()
            .append_pair("since", &since.to_string());
        // A list has no "not found".
        let open: OpenOrders = self
            .read(&url("open-orders")?)
            .await?
            .ok_or(QueryFaultKind::Refused)?;
        let done: Executions = self.read(&executions).await?.ok_or(QueryFaultKind::Refused)?;
        let account = scope.account();
        let orders = open
            .orders
            .iter()
            .filter(|order| order.account == account.as_str())
            .map(order_row);
        let executions = done
            .executions
            .iter()
            .filter(|fill| fill.account == account.as_str())
            .map(|fill| self.execution(scope, fill).map(ReconciliationRow::Execution));

        let mut answered = Answered::default();
        let part = |fact| QueryAnswer {
            query,
            observed_at: cutoff,
            fact,
        };
        let mut rows = 0_u64;
        for row in orders.chain(executions) {
            let Some(row) = row else {
                answered.faults.push(QueryFault {
                    query,
                    kind: QueryFaultKind::LeftOut,
                });
                continue;
            };
            rows = rows.saturating_add(1);
            answered.parts.push(part(VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            }));
        }
        let complete = answered.faults.is_empty();
        answered.parts.push(part(VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows,
            cutoff,
            complete,
        }));
        Ok(answered)
    }

    /// `/v1/orders/by-client-id/{id}`.
    fn lookup_url(&self, id: ClientOrderId) -> Result<Url, QueryFaultKind> {
        // A URL path cannot hold these as a segment: they would ask about something else.
        if matches!(id.as_str(), "." | "..") {
            return Err(QueryFaultKind::Refused);
        }
        let mut url = route(&self.endpoint, "orders").map_err(|_| QueryFaultKind::Refused)?;
        url.path_segments_mut()
            .map_err(|()| QueryFaultKind::Refused)?
            .extend(["by-client-id", id.as_str()]);
        Ok(url)
    }

    /// One execution of the connector's, or `None` if it lacks what a fact needs.
    fn execution(&self, scope: Scope, wire: &WireExecution) -> Option<Execution> {
        let instrument = wire.instrument?;
        let currency = self.instruments.get(&instrument)?.spec.settlement();
        Some(Execution {
            scope,
            instrument,
            client_order_id: ClientOrderId::new(&wire.client_order_id).ok()?,
            side: match wire.side? {
                Side::Buy => OrderSide::Buy,
                Side::Sell => OrderSide::Sell,
            },
            fill: Fill {
                execution_id: ExecutionId::new(&wire.execution_id).ok()?,
                quantity: Quantity::from_decimal(wire.shares).ok()?,
                price: Price::from_decimal(wire.price).ok()?,
                executed_at: Timestamp::from_unix_nanos(
                    i64::try_from(wire.executed_at?.as_nanosecond()).ok()?,
                ),
            },
            currency,
        })
    }

    /// One read, retried. `None` is the connector's "no such order".
    async fn read<A: DeserializeOwned>(&self, url: &Url) -> Result<Option<A>, QueryFaultKind> {
        retrying(self.retry, || self.call(url)).await
    }

    async fn call<A: DeserializeOwned>(&self, url: &Url) -> Result<Option<A>, Failure<QueryFaultKind>> {
        let response = self
            .http
            .get(url.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .send()
            .await
            .map_err(|_| Failure::Again(QueryFaultKind::Unavailable))?;
        let status = response.status().as_u16();
        // A body that is cut off or too long reads as none.
        let body = bounded_body(response, MAX_ANSWER).await;
        if status == 200 {
            return body
                .and_then(|body| serde_json::from_slice(&body).ok())
                .map(Some)
                .ok_or(Failure::Final(QueryFaultKind::BadAnswer));
        }
        let error = body.and_then(|body| serde_json::from_slice::<ExecutionError>(&body).ok());
        match error {
            // Only the connector's own answer, not any 404.
            Some(ExecutionError::NotFound {}) if status == 404 => Ok(None),
            Some(ExecutionError::Busy { retry_after_ms }) if status == 429 => Err(Failure::Busy(
                // Never sooner than asked, and never at once.
                Duration::from_millis(retry_after_ms.max(self.retry.min_backoff)),
            )),
            _ if matches!(status, 500 | 503 | 504) => Err(Failure::Again(QueryFaultKind::Unavailable)),
            _ => Err(Failure::Final(QueryFaultKind::Refused)),
        }
    }
}

/// An open order as a report row, or `None` if it lacks what a row needs.
fn order_row(order: &Order) -> Option<ReconciliationRow> {
    // The broker's permanent id, or its session id while there is none yet.
    let venue_order_id = match order.perm_id {
        0 => i64::from(order.broker_order_id),
        permanent => permanent,
    };
    let phase = order.phase?;
    Some(ReconciliationRow::Order {
        client_order_id: ClientOrderId::new(&order.client_order_id).ok()?,
        venue_order_id: VenueOrderId::new(venue_order_id.to_string()).ok()?,
        quantity: Quantity::from_decimal(order.quantity).ok()?,
        filled: Size::from_decimal(order.filled?).ok()?,
        phase: PhaseId {
            session: SessionId::new(phase.session),
            occurrence: phase.occurrence,
            phase: phase.phase,
        },
    })
}

/// What the broker's status word says of an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Accepted,
    Cancelled,
    /// Not yet taken, held back or a word not listed here: nothing is concluded.
    Unsettled,
}

fn standing(status: &str) -> Standing {
    match status {
        "PreSubmitted" | "Submitted" | "PendingCancel" | "Filled" => Standing::Accepted,
        "Cancelled" | "ApiCancelled" => Standing::Cancelled,
        _ => Standing::Unsettled,
    }
}
