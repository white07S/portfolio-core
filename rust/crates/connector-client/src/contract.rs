//! The contract a connector must meet, as checks its author runs against their own connector.
//!
//! Implement [`ConnectorUnderTest`] over the connector and a test broker. Then:
//!
//! - [`check_connector`] checks the write interface: idempotency on the command id, a record that
//!   survives a restart, and no write route when read-only;
//! - [`ConnectorVenue`] is the [`VenueHarness`] of [`OrdersClient`] and [`QueryClient`] over the
//!   connector, for `venue_contract::run_all`, `run_faults` and `run_recovery`.
//!
//! The facts a connector publishes are taken from [`ConnectorUnderTest::drain`], as no client of
//! this crate carries them. Like any test, these panic when the connector cannot be driven.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test support: a harness that cannot be driven fails the test"
)]

use std::collections::HashSet;
use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::task::{Context, Waker};
use std::time::Duration;

use clock::{Clock, Timestamp};
use connector_wire::orders::{AccessReport, CommandAccepted, CommandError, CommandRequest};
use contracts::{ClientOrderId, CommandId, ExecutionPhase, OrderSide, RejectCode};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use journal::RecordSeq;
use node::{ReconciliationRow, VenueFact};
use node_runtime::{OrdersPort, Transport, VenueQueries as _};
use orders::{Command, CommandOutcome, PlaceOrder};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use rust_decimal::Decimal;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::Receiver;
use venue_access::Access;
use venue_contract::{Answer, Behaviour, Burst, Fact, Fault, Query, Setup, Unsupported, VenueHarness};

use crate::http::{bounded_body, checked_endpoint, client, read_token, route};
use crate::orders_client::request;
use crate::{ListedVenue, OrdersClient, OrdersClientSettings, QueryClient, QueryFault, QueryFaultKind};

/// The price step of the suite's instrument.
const TICK: Decimal = Decimal::from_parts(1, 0, 0, false, 2);

/// A connector and the test broker behind it, as the checks drive them.
pub trait ConnectorUnderTest: Sized {
    /// Starts the connector with `access` over a broker showing `setup`'s market, with a price
    /// step of 0.01. A connector that runs inside the test process is spawned on `runtime`,
    /// which only makes progress while a check blocks on it.
    fn start(setup: &Setup, access: Access, runtime: &Runtime) -> Self;

    /// `orders_client` settings that reach it as it runs now, with its declared behaviour and
    /// the access it was started with.
    fn settings(&self) -> OrdersClientSettings;

    /// Kills the connector, without a clean shutdown, and starts it again. Only what it stored
    /// durably is kept; the broker keeps running.
    fn restart(&mut self, runtime: &Runtime);

    /// Moves the broker's time forward to `to`.
    fn advance(&mut self, to: Timestamp);

    /// The facts the connector published since the last call, in order.
    fn drain(&mut self) -> Vec<Fact>;

    /// Arms the broker so that the next command it is given meets `fault`.
    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        let _ = fault;
        Err(Unsupported)
    }

    /// Called before `query` is put to the connector, for a test double that has to be told
    /// what its broker holds. A connector that follows its broker itself needs nothing here.
    fn before_query(&mut self, query: node::Query, runtime: &Runtime) {
        let _ = (query, runtime);
    }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// The query client's clock: the suite's time.
#[derive(Debug)]
struct SuiteClock(AtomicI64);

impl Clock for SuiteClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.load(Ordering::SeqCst))
    }
}

fn instrument_set(setup: &Setup) -> Arc<InstrumentSet> {
    let spec = InstrumentSpec::new(
        TICK,
        setup.lot.to_decimal(),
        Decimal::ZERO,
        setup.currency,
        PriceSign::Positive,
    )
    .unwrap();
    let instrument = Instrument {
        id: setup.instrument,
        spec,
        tick_table: TickTable::new(vec![(Decimal::ZERO, TICK)]).unwrap(),
    };
    Arc::new(InstrumentSet::new(vec![instrument]).unwrap())
}

/// The orders and query clients over a connector, as the venue contract suite drives a venue.
#[derive(Debug)]
pub struct ConnectorVenue<C> {
    connector: C,
    orders: OrdersClient,
    queries: QueryClient,
    faults: Receiver<QueryFault>,
    behaviour: Behaviour,
    query_limit: NonZeroUsize,
    /// The commands sent that were places.
    placed: HashSet<CommandId>,
    clock: Arc<SuiteClock>,
    setup: Setup,
    runtime: Runtime,
}

impl<C: ConnectorUnderTest> VenueHarness for ConnectorVenue<C> {
    fn start(setup: &Setup) -> Self {
        let runtime = runtime();
        let connector = C::start(setup, Access::ReadWrite, &runtime);
        let settings = connector.settings();
        let clock = Arc::new(SuiteClock(AtomicI64::new(setup.start.unix_nanos())));
        let venue = setup.scope.venue();
        let listed = [ListedVenue {
            venue: venue.as_str().to_owned(),
            behaviour: settings.behaviour,
        }];
        let (orders, queries, faults) = runtime.block_on(async {
            let orders = OrdersClient::connect(&settings, venue.as_str(), &listed)
                .await
                .unwrap();
            let (queries, faults) =
                QueryClient::start(&settings, instrument_set(setup), &[], clock.clone()).unwrap();
            (orders, queries, faults)
        });
        Self {
            connector,
            orders,
            queries,
            faults,
            behaviour: Behaviour::from(settings.behaviour),
            query_limit: settings.query_limit,
            placed: HashSet::new(),
            clock,
            setup: setup.clone(),
            runtime,
        }
    }

    fn behaviour(&self) -> Behaviour {
        self.behaviour
    }

    fn send(&mut self, command: Command) -> CommandOutcome {
        if let Command::Place(place) = &command {
            self.placed.insert(place.command_id);
        }
        let orders = &mut self.orders;
        let result = self.runtime.block_on(async {
            orders.start(RecordSeq::FIRST, &command);
            poll_fn(|context| OrdersPort::<Command>::poll_result(orders, context)).await
        });
        match result.transport {
            Transport::Called(outcome) => outcome,
            Transport::NotSent(code) => panic!("not sent: {code:?}"),
            Transport::Withheld(_) => panic!("a connector's port withholds nothing"),
        }
    }

    fn advance(&mut self, to: Timestamp) {
        self.clock.0.store(to.unix_nanos(), Ordering::SeqCst);
        self.connector.advance(to);
    }

    fn drain(&mut self) -> Vec<Fact> {
        self.connector.drain()
    }

    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        self.connector.inject(fault)
    }

    fn ask(&mut self, query: Query) -> Result<Vec<Answer>, Unsupported> {
        let scope = self.setup.scope;
        let query = match query {
            // The execution interface looks an order up; it does not say what became of a
            // modify or cancel command, so those cannot be asked about.
            Query::Command { command_id, .. } if !self.placed.contains(&command_id) => {
                return Err(Unsupported);
            }
            Query::Command {
                command_id,
                client_order_id,
            } => node::Query::Command {
                scope,
                command_id,
                client_order_id,
            },
            Query::Report { request_id, since } => node::Query::Report {
                scope,
                request_id,
                since,
            },
        };
        self.connector.before_query(query, &self.runtime);
        let observed_at = self.clock.now();
        let (queries, faults) = (&mut self.queries, &mut self.faults);
        Ok(self.runtime.block_on(async {
            queries.ask(query);
            let first = tokio::select! {
                biased;
                part = poll_fn(|context| queries.poll_answer(context)) => part,
                fault = faults.recv() => {
                    let fault = fault.unwrap();
                    // "Not seen" is this venue's "not found" where that proves nothing.
                    let node::Query::Command { command_id, client_order_id, .. } = fault.query else {
                        panic!("a report failed: {fault:?}");
                    };
                    assert_eq!(fault.kind, QueryFaultKind::NotSeen);
                    return vec![Answer::NotFound { command_id, client_order_id, observed_at }];
                }
            };
            let mut context = Context::from_waker(Waker::noop());
            let mut parts = vec![answer(first)];
            while let std::task::Poll::Ready(part) = queries.poll_answer(&mut context) {
                parts.push(answer(part));
            }
            assert_eq!(faults.try_recv().ok(), None);
            parts
        }))
    }

    fn query_limit(&self) -> Option<NonZeroUsize> {
        Some(self.query_limit)
    }

    // The runtime runs on this thread only, so no question is answered before all are asked.
    fn ask_together(&mut self, queries: &[Query]) -> Result<Burst, Unsupported> {
        let scope = self.setup.scope;
        // Only reports: the suite asks nothing else together.
        let queries = queries
            .iter()
            .map(|query| match *query {
                Query::Report { request_id, since } => Ok(node::Query::Report {
                    scope,
                    request_id,
                    since,
                }),
                Query::Command { .. } => Err(Unsupported),
            })
            .collect::<Result<Vec<_>, _>>()?;
        for &query in &queries {
            self.connector.before_query(query, &self.runtime);
        }
        let (client, faults) = (&mut self.queries, &mut self.faults);
        Ok(self.runtime.block_on(async {
            for &query in &queries {
                client.ask(query);
            }
            let waiting = client.waiting();
            let mut answers = Vec::new();
            let mut ended = 0;
            while ended < queries.len() {
                let part = poll_fn(|context| client.poll_answer(context)).await;
                let part = answer(part);
                ended = ended.saturating_add(usize::from(matches!(part, Answer::End { .. })));
                answers.push(part);
            }
            assert_eq!(faults.try_recv().ok(), None);
            Burst { waiting, answers }
        }))
    }
}

/// One part of the query client's answer, as the suite reads it.
fn answer(part: node_runtime::QueryAnswer) -> Answer {
    let observed_at = part.observed_at;
    match (part.query, part.fact) {
        (
            _,
            VenueFact::CommandNotFound {
                command_id,
                client_order_id,
                observed_at,
                ..
            },
        ) => Answer::NotFound {
            command_id,
            client_order_id,
            observed_at,
        },
        (
            node::Query::Command { command_id, .. },
            VenueFact::Order {
                client_order_id,
                event,
                ..
            },
        ) => Answer::Fact {
            command_id,
            observed_at,
            fact: Fact::Order {
                client_order_id,
                event,
            },
        },
        (node::Query::Command { command_id, .. }, VenueFact::Execution(execution)) => Answer::Fact {
            command_id,
            observed_at,
            fact: Fact::Execution(execution),
        },
        (_, VenueFact::ReconciliationRow { request_id, row, .. }) => match row {
            ReconciliationRow::Order {
                client_order_id,
                quantity,
                filled,
                phase,
                ..
            } => Answer::OpenOrder {
                request_id,
                client_order_id,
                quantity,
                filled,
                phase,
            },
            ReconciliationRow::Execution(execution) => Answer::Execution {
                request_id,
                execution,
            },
            ReconciliationRow::LeftOut(_) | ReconciliationRow::Position(_) | ReconciliationRow::Cash(_) => {
                Answer::Holding { request_id }
            }
            ReconciliationRow::LeftOutTraded | ReconciliationRow::UnattributedExecution { .. } => {
                Answer::Unattributed { request_id }
            }
        },
        (
            _,
            VenueFact::ReconciliationEnd {
                request_id,
                rows,
                cutoff,
                complete,
                ..
            },
        ) => Answer::End {
            request_id,
            rows,
            complete: complete.orders && complete.executions,
            cutoff,
        },
        (query, fact) => panic!("{query:?} was answered {fact:?}"),
    }
}

/// What the connector answered one write with.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reply {
    Accepted(CommandAccepted),
    Error(CommandError),
    /// Anything else.
    Other(u16),
}

/// A connector under the write checks.
struct Writes<C> {
    connector: C,
    now: Timestamp,
    violations: Vec<String>,
    runtime: Runtime,
}

impl<C: ConnectorUnderTest> Writes<C> {
    fn start(setup: &Setup, access: Access) -> Self {
        let runtime = runtime();
        Self {
            connector: C::start(setup, access, &runtime),
            now: setup.start,
            violations: Vec::new(),
            runtime,
        }
    }

    /// One write as the orders client makes it, with the connector's own answer.
    fn write(&self, command: &CommandRequest) -> Reply {
        let settings = self.connector.settings();
        let url = route(&checked_endpoint(&settings.endpoint).unwrap(), "commands").unwrap();
        let token = read_token(&settings.auth.token_file).unwrap();
        let http = client(Duration::from_millis(settings.send_timeout)).unwrap();
        let body = serde_json::to_vec(command).unwrap();
        self.runtime.block_on(async {
            let call = http
                .post(url)
                .header(AUTHORIZATION, token)
                .header(CONTENT_TYPE, "application/json")
                .body(body);
            let Ok(response) = call.send().await else {
                return Reply::Other(0);
            };
            let status = response.status().as_u16();
            let body = bounded_body(response, 4096).await.unwrap_or_default();
            if status == 200 {
                serde_json::from_slice(&body).map_or(Reply::Other(status), Reply::Accepted)
            } else {
                serde_json::from_slice(&body).map_or(Reply::Other(status), Reply::Error)
            }
        })
    }

    /// The access the connector reports.
    fn access(&self) -> Option<String> {
        let settings = self.connector.settings();
        let url = route(&checked_endpoint(&settings.endpoint).unwrap(), "access").unwrap();
        let token = read_token(&settings.auth.token_file).unwrap();
        let http = client(Duration::from_millis(settings.send_timeout)).unwrap();
        self.runtime.block_on(async {
            let response = http.get(url).header(AUTHORIZATION, token).send().await.ok()?;
            let body = bounded_body(response, 4096).await?;
            let report: AccessReport = serde_json::from_slice(&body).ok()?;
            Some(report.access)
        })
    }

    /// The order facts and executions of the next second.
    fn effects(&mut self) -> Vec<Fact> {
        self.now = self.now.plus(Duration::from_secs(1));
        self.connector.advance(self.now);
        let mut facts = self.connector.drain();
        facts.retain(|fact| !matches!(fact, Fact::Session { .. }));
        facts
    }

    /// Writes `command` and requires `expected` and no further effect at the broker.
    fn replayed(&mut self, what: &str, command: &CommandRequest, expected: &Reply) {
        let reply = self.write(command);
        if reply != *expected {
            self.violations
                .push(format!("{what}: answered {reply:?}, expected {expected:?}"));
        }
        let effects = self.effects();
        if !effects.is_empty() {
            self.violations
                .push(format!("{what}: reached the broker again: {effects:?}"));
        }
    }
}

/// A resting buy of one lot.
fn resting(setup: &Setup, command: &str, order: &str) -> PlaceOrder {
    let below = setup.bid.to_decimal().checked_sub(TICK).unwrap();
    PlaceOrder::new(
        CommandId::new(command).unwrap(),
        ClientOrderId::new(order).unwrap(),
        setup.scope,
        setup.instrument,
        OrderSide::Buy,
        setup.lot,
        Some(money::Price::from_decimal(below).unwrap()),
        setup.phase,
        setup.start.unix_millis().checked_add(3_600_000).unwrap(),
    )
}

/// The same command ids as `place`, with twice the quantity.
fn altered(place: &PlaceOrder) -> CommandRequest {
    let mut other = place.clone();
    let twice = place.quantity.to_decimal().checked_mul(Decimal::TWO).unwrap();
    other.quantity = money::Quantity::from_decimal(twice).unwrap();
    request(&Command::Place(other))
}

/// Checks the write interface of a connector and returns what it broke, nothing if it holds the
/// contract:
///
/// - the same command id and body gets the first answer, an acceptance or a refusal, and does
///   not reach the broker again; another body under that id is refused with `conflict`;
/// - both still hold after [`ConnectorUnderTest::restart`], so an answer was given only once the
///   command was durably recorded;
/// - started read-only, it reports so and has no write route.
///
/// The refusal is only checked where the broker can be told to refuse.
#[must_use]
pub fn check_connector<C: ConnectorUnderTest>(setup: &Setup) -> Vec<String> {
    assert!(
        setup.phase.phase == ExecutionPhase::Continuous,
        "the checks place continuous orders"
    );
    let mut writes = Writes::<C>::start(setup, Access::ReadWrite);
    let place = resting(setup, "connector-1", "connector-order-1");
    let first = request(&Command::Place(place.clone()));
    let command_id = place.command_id;
    let accepted = Reply::Accepted(CommandAccepted { command_id });
    let conflict = Reply::Error(CommandError::Conflict { command_id });

    let reply = writes.write(&first);
    if reply != accepted {
        writes.violations.push(format!("first write: answered {reply:?}"));
    }
    if writes.effects().is_empty() {
        writes
            .violations
            .push("first write: the broker reported nothing".to_owned());
    }
    writes.replayed("resend", &first, &accepted);
    writes.replayed("another body", &altered(&place), &conflict);

    let code = RejectCode::InvalidPrice;
    let refused = writes.connector.inject(Fault::Reject(code)).ok().map(|()| {
        let place = resting(setup, "connector-2", "connector-order-2");
        let command = request(&Command::Place(place.clone()));
        let command_id = place.command_id;
        let refusal = Reply::Error(CommandError::Refused { command_id, code });
        let reply = writes.write(&command);
        if reply != refusal {
            writes
                .violations
                .push(format!("refused write: answered {reply:?}"));
        }
        writes.effects();
        writes.replayed("resend of a refused write", &command, &refusal);
        (command, refusal)
    });

    writes.connector.restart(&writes.runtime);
    writes.effects();
    // The altered body first: a connector that lost the record would carry it out.
    writes.replayed("another body after a restart", &altered(&place), &conflict);
    writes.replayed("resend after a restart", &first, &accepted);
    if let Some((command, refusal)) = refused {
        writes.replayed("resend of a refused write after a restart", &command, &refusal);
    }

    let mut read_only = Writes::<C>::start(setup, Access::ReadOnly);
    let reported = read_only.access();
    if reported.as_deref() != Some(Access::ReadOnly.to_string().as_str()) {
        read_only
            .violations
            .push(format!("read-only: reports the access {reported:?}"));
    }
    read_only.replayed("write while read-only", &first, &Reply::Other(404));

    writes.violations.append(&mut read_only.violations);
    writes.violations
}
