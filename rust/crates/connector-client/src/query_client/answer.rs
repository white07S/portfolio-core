//! One question: the reads it takes, and what the connector's records mean as venue facts.

use std::sync::Arc;
use std::time::Duration;

use clock::{Clock, Timestamp};
use connector_wire::execution::{
    AccountSummary, Execution as WireExecution, ExecutionError, Executions, OpenOrders, Order, OrderLookup,
    Position, Positions, Side,
};
use contracts::OrderSide;
use ids::{ClientOrderId, CommandId, ExecutionId, InstrumentId, PhaseId, SessionId, VenueOrderId};
use instruments::InstrumentSet;
use money::{Currency, Price, Quantity, Size};
use node::{Completeness, Query, ReconciliationRow, VenueFact};
use node_runtime::QueryAnswer;
use orders::{Execution, Fill, OrderEvent, Scope};
use portfolio::{Balance, ReportedPosition};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, Url};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use venue_contract::Behaviour;

use super::{CashCode, QueryFault, QueryFaultKind};
use crate::http::{bounded_body, route};
use crate::retry::{Failure, retrying};
use crate::settings::RetrySettings;

/// The longest answer that is read: one list of one account.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// A report being put together, kind by kind.
struct Report<P> {
    part: P,
    query: Query,
    answered: Answered,
}

impl<P: Fn(ReconciliationRow) -> QueryAnswer> Report<P> {
    /// Takes the rows of one kind from its list, a fault for each that cannot be told, and says
    /// whether the kind is complete.
    fn kind<L>(
        &mut self,
        list: Result<L, QueryFaultKind>,
        rows: impl FnOnce(&L) -> Vec<Result<ReconciliationRow, QueryFaultKind>>,
    ) -> bool {
        let query = self.query;
        let list = match list {
            Ok(list) => list,
            Err(kind) => {
                self.answered.faults.push(QueryFault { query, kind });
                return false;
            }
        };
        let mut complete = true;
        for row in rows(&list) {
            match row {
                Ok(row) => self.answered.parts.push((self.part)(row)),
                Err(kind) => {
                    complete = false;
                    self.answered.faults.push(QueryFault { query, kind });
                }
            }
        }
        complete
    }
}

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
    pub(super) contracts: BTreeMap<i32, InstrumentId>,
    /// Contract id to its ordinal in the book's report prefix.
    pub(super) left_out: BTreeMap<Scope, BTreeMap<i32, usize>>,
    /// The currencies of the program's book, for cash in a currency no instrument settles in.
    pub(super) cash_currencies: Vec<Currency>,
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

    /// Each kind is read and judged by itself: a read that fails leaves only its own kind
    /// incomplete.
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
        let mut executions_url = url("executions")?;
        executions_url
            .query_pairs_mut()
            .append_pair("since", &since.to_string());
        let account = scope.account();
        let account = account.as_str();
        let mut report = Report {
            part: |row| QueryAnswer {
                query,
                observed_at: cutoff,
                fact: VenueFact::ReconciliationRow {
                    request_id,
                    scope,
                    row,
                },
            },
            query,
            answered: Answered::default(),
        };

        let orders = self.list::<OpenOrders>(&url("open-orders")?).await;
        let orders = report.kind(orders, |list| {
            list.orders
                .iter()
                .filter(|order| order.account == account)
                .map(|order| order_row(order).ok_or(QueryFaultKind::LeftOut))
                .collect()
        });
        let executions = self.list::<Executions>(&executions_url).await;
        let executions = report.kind(executions, |list| {
            list.executions
                .iter()
                .filter(|fill| fill.account == account)
                .map(|fill| self.execution_row(scope, fill).ok_or(QueryFaultKind::LeftOut))
                .collect()
        });
        let positions = self.list::<Positions>(&url("positions")?).await;
        let left_out = self.left_out.get(&scope);
        let mut observations = Vec::new();
        let positions = report.kind(positions, |list| {
            list.positions
                .iter()
                // A closed holding is the same as one not listed.
                .filter(|held| held.account == account && !held.quantity.is_zero())
                .filter_map(|held| {
                    if let Some(&index) = left_out.and_then(|entries| entries.get(&held.conid)) {
                        let Ok(currency) = Currency::new(&held.currency, 0) else {
                            return Some(Err(QueryFaultKind::LeftOut));
                        };
                        observations.push((
                            index,
                            portfolio::LeftOut {
                                conid: held.conid,
                                quantity: held.quantity,
                                currency,
                            },
                        ));
                        None
                    } else {
                        Some(self.position(held).ok_or(QueryFaultKind::LeftOut))
                    }
                })
                .collect()
        });
        let values = self.list::<AccountSummary>(&url("account")?).await;
        let cash = report.kind(values, |summary| self.cash(account, summary));

        let mut answered = report.answered;
        // The books can check the prefix as it arrives, even across a snapshot.
        observations.sort_by_key(|(index, _)| *index);
        let prefix = observations
            .into_iter()
            .map(|(_, held)| (report.part)(ReconciliationRow::LeftOut(held)));
        answered.parts.splice(..0, prefix);
        let rows = u64::try_from(answered.parts.len()).map_err(|_| QueryFaultKind::BadAnswer)?;
        answered.parts.push(QueryAnswer {
            query,
            observed_at: cutoff,
            fact: VenueFact::ReconciliationEnd {
                request_id,
                scope,
                rows,
                cutoff,
                complete: Completeness {
                    orders,
                    executions,
                    positions,
                    cash,
                },
            },
        });
        Ok(answered)
    }

    /// One list. It has no "not found".
    async fn list<A: DeserializeOwned>(&self, url: &Url) -> Result<A, QueryFaultKind> {
        self.read(url).await?.ok_or(QueryFaultKind::Refused)
    }

    /// A holding as a report row, or `None` if its contract is not configured or its currency is
    /// not the instrument's.
    fn position(&self, held: &Position) -> Option<ReconciliationRow> {
        let instrument = *self.contracts.get(&held.conid)?;
        let currency = self.instruments.get(&instrument)?.spec.settlement();
        (currency.code() == held.currency).then_some(ReconciliationRow::Position(ReportedPosition {
            instrument,
            quantity: held.quantity,
            currency,
        }))
    }

    /// The cash rows of an account's ledger: one for each currency with a balance, each the
    /// ledger's amount exactly (no rounding, no rescaling, whatever its places), which the
    /// currency's scale only names the `Currency` for. The total cash value among the account's
    /// values is not a balance and is not read. The kind is incomplete when the answer has no
    /// ledger of the account, more than one, or a reason that the ledger is missing or short, and
    /// for a balance other than zero in a currency of unknown scale (named in its fault).
    fn cash(
        &self,
        account: &str,
        summary: &AccountSummary,
    ) -> Vec<Result<ReconciliationRow, QueryFaultKind>> {
        let mut rows = Vec::new();
        let mut ledgers = summary.ledger.iter().filter(|ledger| ledger.account == account);
        let ledger = ledgers.next();
        if ledger.is_none() || ledgers.next().is_some() || summary.ledger_unavailable.is_some() {
            rows.push(Err(QueryFaultKind::LeftOut));
        }
        for entry in ledger.map_or(&[][..], |ledger| &ledger.currencies) {
            let Some(currency) = self.cash_currency(&entry.currency) else {
                // No cash in a currency is the same as no row for it.
                if !entry.cash.is_zero() {
                    rows.push(Err(CashCode::of(&entry.currency)
                        .map_or(QueryFaultKind::LeftOut, QueryFaultKind::UnknownCashCurrency)));
                }
                continue;
            };
            rows.push(Ok(ReconciliationRow::Cash(Balance::new(entry.cash, currency))));
        }
        rows
    }

    /// The currency of a code: its scale is that of the instruments that settle in it, or else
    /// the one the program gave for its cash currencies.
    fn cash_currency(&self, code: &str) -> Option<Currency> {
        self.instruments
            .iter()
            .map(|instrument| instrument.spec.settlement())
            .chain(self.cash_currencies.iter().copied())
            .find(|currency| currency.code() == code)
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

    /// An execution as a report row, or `None` if it lacks what a row needs. The connector
    /// gives the instrument of an execution it ties to a place command: one without it (a trade
    /// made by hand, a conversion of currency, another program's order) is a row of its own that
    /// carries only its id and time. A left-out contract takes precedence over both cases.
    /// Its trade needs no attribution and cannot be excused by an execution id.
    fn execution_row(&self, scope: Scope, wire: &WireExecution) -> Option<ReconciliationRow> {
        if self.is_left_out(scope, wire.conid) {
            return Some(ReconciliationRow::LeftOutTraded);
        }
        if wire.instrument.is_none() {
            return Some(ReconciliationRow::UnattributedExecution {
                execution_id: ExecutionId::new(&wire.execution_id).ok()?,
                executed_at: executed_at(wire)?,
            });
        }
        self.execution(scope, wire).map(ReconciliationRow::Execution)
    }

    fn is_left_out(&self, scope: Scope, conid: i32) -> bool {
        self.left_out
            .get(&scope)
            .is_some_and(|entries| entries.contains_key(&conid))
    }

    /// One execution of the connector's, or `None` if it lacks what a fact needs.
    fn execution(&self, scope: Scope, wire: &WireExecution) -> Option<Execution> {
        if self.is_left_out(scope, wire.conid) {
            return None;
        }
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
                executed_at: executed_at(wire)?,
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

/// When the connector says the execution happened, if it says so exactly.
fn executed_at(wire: &WireExecution) -> Option<Timestamp> {
    Some(Timestamp::from_unix_nanos(
        i64::try_from(wire.executed_at?.as_nanosecond()).ok()?,
    ))
}
