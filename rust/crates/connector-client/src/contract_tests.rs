//! The venue contract suite against the orders and query clients, talking to the fake connector
//! with the simulated venue as its broker.
//!
//! Commands go out through [`OrdersClient`] and questions through [`QueryClient`]; the broker
//! acts on what the connector received. Facts are read from the broker directly, as no client of
//! this crate carries them. A [`node_runtime::Dispatch`] is made only by the runtime, so these
//! call the body of `send` with a record of their own.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

use std::collections::HashMap;
use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::task::{Context, Poll, Waker};

use clock::{Clock, Timestamp};
use connector_wire::execution::{Execution as WireExecution, Order, OrderPhase, Side};
use connector_wire::orders::CommandRequest;
use contracts::{ClientOrderId, CommandId, OrderSide};
use ids::{PhaseId, SessionId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use journal::RecordSeq;
use market_data::{Header, Quote, SourceTag};
use money::{Currency, Price, Quantity};
use node::{ReconciliationRow, VenueFact};
use node_runtime::{OrdersPort, Transport, VenueQueries as _};
use orders::{CancelOrder, Command, CommandOutcome, Execution, ModifyOrder, OrderEvent, PlaceOrder, Scope};
use rust_decimal::Decimal;
use sim_venue::{Action, Config, FeeSchedule, FeeTiming, Match, Script as BrokerScript, SimOrders, SimVenue};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::Receiver;
use tokio::sync::{Mutex, MutexGuard};
use venue_access::Access;
use venue_contract::{
    Answer, Behaviour, Fact, Fault, Query, Setup, Unsupported, VenueHarness, run_all, run_faults,
    run_recovery,
};

use crate::fake::{FakeConnector, Script};
use crate::settings::{
    AccessSetting, Auth, BehaviourSetting, DuplicateSendSetting, OrdersClientSettings, RetrySettings,
};
use crate::{OrdersClient, QueryClient, QueryFault, QueryFaultKind};

const TOKEN: &str = "made-up-token";

/// The broker behind the connector.
struct Broker {
    venue: SimOrders,
    now: Timestamp,
    /// The places it was given, to describe its orders to the query client.
    places: HashMap<ClientOrderId, PlaceOrder>,
    /// The commands that were places.
    placed: Vec<CommandId>,
    /// Commands given to it, to number the next one for the script.
    received: u64,
    /// The fault armed for the next command.
    armed: Option<Fault>,
}

impl Broker {
    /// Takes a command as the connector received it, and says how the connector answers.
    fn take(&mut self, request: &CommandRequest) -> Option<Script> {
        let command = command(request);
        if let Command::Place(place) = &command {
            self.places.insert(place.client_order_id, place.clone());
            self.placed.push(place.command_id);
        }
        self.received += 1;
        let fault = self.armed.take();
        match self.venue.submit(command).unwrap() {
            CommandOutcome::Success => None,
            CommandOutcome::Refused { code } => Some(Script::Refuse(code)),
            // A command that never took effect left no record at the connector either.
            CommandOutcome::Unknown if fault == Some(Fault::Unknown { applied: false }) => {
                Some(Script::Raw {
                    status: 500,
                    body: String::new(),
                })
            }
            CommandOutcome::Unknown => Some(Script::Hangup),
        }
    }

    fn ask(&mut self, query: node::Query) -> Vec<VenueFact> {
        self.venue.ask(query);
        let mut context = Context::from_waker(Waker::noop());
        let mut facts = Vec::new();
        while let Poll::Ready(part) = self.venue.poll_answer(&mut context) {
            facts.push(part.fact);
        }
        facts
    }

    /// The orders and executions the connector's execution interface answers `query` from.
    fn book(&mut self, query: node::Query) -> (Vec<Order>, Vec<WireExecution>) {
        let mut orders = Vec::new();
        let mut executions = Vec::new();
        match query {
            node::Query::Report { .. } => {
                for fact in self.ask(query) {
                    match fact {
                        VenueFact::ReconciliationRow {
                            row:
                                ReconciliationRow::Order {
                                    client_order_id,
                                    filled,
                                    ..
                                },
                            ..
                        } => orders.push(self.order(client_order_id, "Submitted", filled.to_decimal())),
                        VenueFact::ReconciliationRow {
                            row: ReconciliationRow::Execution(execution),
                            ..
                        } => executions.push(wire(&execution)),
                        VenueFact::ReconciliationEnd { .. } => {}
                        other => panic!("a report holds {other:?}"),
                    }
                }
            }
            node::Query::Command { client_order_id, .. } => {
                let mut status = None;
                let mut filled = Decimal::ZERO;
                for fact in self.ask(query) {
                    match fact {
                        VenueFact::CommandNotFound { .. } => {}
                        VenueFact::Order {
                            event: OrderEvent::Acknowledged,
                            ..
                        } => {
                            status = Some("Submitted");
                        }
                        VenueFact::Order {
                            event: OrderEvent::Cancelled,
                            ..
                        } => {
                            status = Some("Cancelled");
                        }
                        VenueFact::Execution(execution) => {
                            filled += execution.fill.quantity.to_decimal();
                            executions.push(wire(&execution));
                        }
                        other => panic!("the broker answered {other:?}"),
                    }
                }
                orders.extend(status.map(|status| self.order(client_order_id, status, filled)));
            }
        }
        (orders, executions)
    }

    fn order(&self, id: ClientOrderId, status: &str, filled: Decimal) -> Order {
        let place = &self.places[&id];
        let quantity = place.quantity.to_decimal();
        Order {
            client_order_id: id.as_str().to_owned(),
            broker_order_id: 1,
            perm_id: 1,
            account: place.scope.account().as_str().to_owned(),
            conid: 1,
            symbol: place.instrument.as_str().to_owned(),
            side: Some(side(place.side)),
            quantity,
            order_type: "LMT".to_owned(),
            limit_price: place.limit_price.map(|price| price.to_decimal()),
            status: status.to_owned(),
            filled: Some(filled),
            remaining: Some(quantity - filled),
            average_fill_price: None,
            phase: Some(OrderPhase {
                phase: place.phase.phase,
                session: place.phase.session.get(),
                occurrence: place.phase.occurrence,
            }),
        }
    }
}

fn side(side: OrderSide) -> Side {
    match side {
        OrderSide::Buy => Side::Buy,
        OrderSide::Sell => Side::Sell,
    }
}

fn wire(execution: &Execution) -> WireExecution {
    let executed_at = execution.fill.executed_at.unix_nanos();
    WireExecution {
        execution_id: execution.fill.execution_id.as_str().to_owned(),
        client_order_id: execution.client_order_id.as_str().to_owned(),
        broker_order_id: 1,
        perm_id: 1,
        account: execution.scope.account().as_str().to_owned(),
        conid: 1,
        symbol: execution.instrument.as_str().to_owned(),
        side: Some(side(execution.side)),
        shares: execution.fill.quantity.to_decimal(),
        price: execution.fill.price.to_decimal(),
        exchange: "XSIM".to_owned(),
        time: "made up".to_owned(),
        commission: None,
        commission_currency: None,
        instrument: Some(execution.instrument),
        executed_at: Some(jiff::Timestamp::from_nanosecond(executed_at.into()).unwrap()),
    }
}

/// The command a connector makes of a request, read from the wire form alone.
fn command(request: &CommandRequest) -> Command {
    let quantity = |value| Quantity::from_decimal(value).unwrap();
    let price = |value| Price::from_decimal(value).unwrap();
    let phase_id = |phase, session, occurrence| PhaseId {
        session: SessionId::new(session),
        occurrence,
        phase,
    };
    match request.clone() {
        CommandRequest::Place {
            command_id,
            client_order_id,
            venue,
            account,
            instrument,
            side,
            quantity: amount,
            limit_price,
            phase,
            session,
            occurrence,
            deadline_ms,
        } => Command::Place(PlaceOrder::new(
            command_id,
            client_order_id,
            Scope::new(venue.as_str(), account.as_str()).unwrap(),
            instrument,
            match side {
                Side::Buy => OrderSide::Buy,
                Side::Sell => OrderSide::Sell,
            },
            quantity(amount),
            limit_price.map(price),
            phase_id(phase, session, occurrence),
            deadline_ms,
        )),
        CommandRequest::Modify {
            command_id,
            client_order_id,
            quantity: amount,
            limit_price,
            phase,
            session,
            occurrence,
            deadline_ms,
        } => Command::Modify(
            ModifyOrder::new(
                command_id,
                client_order_id,
                amount.map(quantity),
                limit_price.map(price),
                phase_id(phase, session, occurrence),
                deadline_ms,
            )
            .unwrap(),
        ),
        CommandRequest::Cancel {
            command_id,
            client_order_id,
            deadline_ms,
        } => Command::Cancel(CancelOrder::new(command_id, client_order_id, deadline_ms)),
    }
}

/// The query client's clock: the suite's time.
#[derive(Debug)]
struct SuiteClock(AtomicI64);

impl Clock for SuiteClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.load(Ordering::SeqCst))
    }
}

/// The two clients, the connector and its broker. `FINAL` declares that absence is final.
struct Connected<const FINAL: bool> {
    connector: FakeConnector,
    orders: OrdersClient,
    queries: QueryClient,
    faults: Receiver<QueryFault>,
    broker: Arc<Mutex<Broker>>,
    clock: Arc<SuiteClock>,
    scope: Scope,
    since_start: Timestamp,
    runtime: Runtime,
    _dir: TempDir,
}

fn behaviour_setting(absence_is_final: bool) -> BehaviourSetting {
    BehaviourSetting {
        // What the connector's contract requires of it, whatever its broker does.
        duplicate_send: DuplicateSendSetting::Idempotent,
        absence_is_final,
    }
}

/// A broker over `setup`'s market, shown as one quote at `setup.start`.
fn venue(setup: &Setup) -> SimOrders {
    let spec = InstrumentSpec::new(
        Decimal::new(1, 2),
        setup.lot.to_decimal(),
        Decimal::ZERO,
        setup.currency,
        PriceSign::Positive,
    )
    .unwrap();
    let no_fees = FeeSchedule::new(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, FeeTiming::WithFill).unwrap();
    let config = Config::new(setup.scope, setup.instrument, spec, Decimal::ONE, no_fees).unwrap();
    let mut venue = SimOrders::new(SimVenue::new(config), setup.start);
    let header = Header::new(setup.instrument, SourceTag::new(1), setup.start, setup.start);
    let quote = Quote::new(
        header,
        Some((setup.bid, setup.bid_size)),
        Some((setup.ask, setup.ask_size)),
    );
    venue.set_session(Some(setup.phase.session));
    venue.on_quote(setup.start, &quote).unwrap();
    venue
}

fn instrument_set(setup: &Setup) -> Arc<InstrumentSet> {
    let tick = Decimal::new(1, 2);
    let spec = InstrumentSpec::new(
        tick,
        setup.lot.to_decimal(),
        Decimal::ZERO,
        setup.currency,
        PriceSign::Positive,
    )
    .unwrap();
    let instrument = Instrument {
        id: setup.instrument,
        spec,
        tick_table: TickTable::new(vec![(Decimal::ZERO, tick)]).unwrap(),
    };
    Arc::new(InstrumentSet::new(vec![instrument]).unwrap())
}

impl<const FINAL: bool> Connected<FINAL> {
    fn lock(&self) -> MutexGuard<'_, Broker> {
        // One thread drives the harness and its connector, so the lock is always free.
        self.broker.try_lock().unwrap()
    }
}

impl<const FINAL: bool> VenueHarness for Connected<FINAL> {
    fn start(setup: &Setup) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, TOKEN).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let broker = Arc::new(Mutex::new(Broker {
            venue: venue(setup),
            now: setup.start,
            places: HashMap::new(),
            placed: Vec::new(),
            received: 0,
            armed: None,
        }));
        let clock = Arc::new(SuiteClock(AtomicI64::new(setup.start.unix_nanos())));
        let (connector, orders, queries, faults) = runtime.block_on(async {
            let connector = FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap();
            let behind = Arc::clone(&broker);
            connector
                .broker(move |request| behind.try_lock().unwrap().take(request))
                .await;
            let settings = OrdersClientSettings {
                endpoint: connector.endpoint().to_owned(),
                auth: Auth {
                    token_file: token.to_str().unwrap().to_owned(),
                },
                send_timeout: 5000,
                access: AccessSetting::ReadWrite,
                query_timeout: 5000,
                query_endpoint: None,
                query_retry: RetrySettings::default(),
                behaviour: behaviour_setting(FINAL),
            };
            let orders = OrdersClient::connect(&settings).await.unwrap();
            let (queries, faults) =
                QueryClient::start(&settings, instrument_set(setup), clock.clone()).unwrap();
            (connector, orders, queries, faults)
        });
        Self {
            connector,
            orders,
            queries,
            faults,
            broker,
            clock,
            scope: setup.scope,
            since_start: setup.start,
            runtime,
            _dir: dir,
        }
    }

    fn behaviour(&self) -> Behaviour {
        Behaviour::from(behaviour_setting(FINAL))
    }

    fn send(&mut self, command: Command) -> CommandOutcome {
        let orders = &mut self.orders;
        let result = self.runtime.block_on(async {
            orders.start(RecordSeq::FIRST, &command);
            poll_fn(|context| OrdersPort::<Command>::poll_result(orders, context)).await
        });
        match result.transport {
            Transport::Called(outcome) => outcome,
            Transport::NotSent(code) => panic!("not sent: {code:?}"),
        }
    }

    fn advance(&mut self, to: Timestamp) {
        self.clock.0.store(to.unix_nanos(), Ordering::SeqCst);
        let mut broker = self.lock();
        broker.now = to;
        broker.venue.advance(to);
    }

    fn drain(&mut self) -> Vec<Fact> {
        let mut broker = self.lock();
        let now = broker.now;
        let mut out = Vec::new();
        // Fees are their own queue: merged by visible time, a fact before a fee.
        loop {
            let fact_at = broker.venue.facts().next_at().filter(|at| *at <= now);
            let fee_at = broker.venue.fees().next_at().filter(|at| *at <= now);
            if fee_at.is_some_and(|fee| fact_at.is_none_or(|fact| fee < fact)) {
                let (_, fee) = broker.venue.fees().pop_due(now).unwrap();
                out.push(Fact::Fee {
                    execution: fee.execution(),
                });
                continue;
            }
            let Some((_, fact)) = broker.venue.facts().pop_due(now) else {
                return out;
            };
            out.push(match fact {
                VenueFact::Order {
                    client_order_id,
                    event,
                    ..
                } => Fact::Order {
                    client_order_id,
                    event,
                },
                VenueFact::Execution(execution) => Fact::Execution(execution),
                VenueFact::SessionStatus { connected, .. } => Fact::Session { connected },
                other => panic!("the broker reported {other:?}"),
            });
        }
    }

    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        let action = match fault.clone() {
            Fault::Reject(code) => Action::Reject(code),
            Fault::Unknown { applied } => Action::Unknown { applied },
            Fault::Delay(by) => Action::Delay(by),
            Fault::PartialFills(sizes) => Action::PartialFills(sizes),
            Fault::Duplicate(after) => Action::Duplicate(after),
            Fault::Conflict(after) => Action::Conflict(after),
            Fault::FeeBeforeFill(lead) => Action::FeeBeforeFill(lead),
            Fault::Disconnect(by) => Action::Disconnect(by),
            Fault::CancelRace => Action::CancelRace,
            // A connector whose "not found" is final has no command still on its way.
            Fault::Late(by) if !FINAL => Action::Late(by),
            _ => return Err(Unsupported),
        };
        let mut broker = self.lock();
        broker.armed = Some(fault);
        let next = Match::Command(broker.received + 1);
        broker.venue.script(BrokerScript::new().on(next, action));
        Ok(())
    }

    fn ask(&mut self, query: Query) -> Result<Vec<Answer>, Unsupported> {
        let scope = self.scope;
        let query = match query {
            // The execution interface looks an order up; it does not say what became of a
            // modify or cancel command, so those cannot be asked about.
            Query::Command { command_id, .. } if !self.lock().placed.contains(&command_id) => {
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
            Query::Report { request_id, since } => {
                assert_eq!(
                    since, self.since_start,
                    "the book holds everything since the start"
                );
                node::Query::Report {
                    scope,
                    request_id,
                    since,
                }
            }
        };
        let (orders, executions) = self.lock().book(query);
        let observed_at = self.clock.now();
        let (queries, faults) = (&mut self.queries, &mut self.faults);
        let connector = &self.connector;
        Ok(self.runtime.block_on(async {
            connector.replace_book(orders, executions).await;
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
            while let Poll::Ready(part) = queries.poll_answer(&mut context) {
                parts.push(answer(part));
            }
            assert_eq!(faults.try_recv().ok(), None);
            parts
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
            other => panic!("a report row of {other:?}"),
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
            complete,
            cutoff,
        },
        (query, fact) => panic!("{query:?} was answered {fact:?}"),
    }
}

fn setup() -> Setup {
    let price = |hundredths| Price::from_decimal(Decimal::new(hundredths, 2)).unwrap();
    let quantity = |n| Quantity::from_decimal(Decimal::new(n, 0)).unwrap();
    Setup::new(
        Scope::new("example-venue", "ACC-0001").unwrap(),
        contracts::InstrumentId::new("ACME").unwrap(),
        Currency::new("USD", 2).unwrap(),
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: contracts::ExecutionPhase::Continuous,
        },
        Timestamp::from_unix_millis(1_700_000_000_000),
        (price(2500), quantity(5)),
        (price(2501), quantity(3)),
        quantity(1),
    )
    .unwrap()
}

/// The one recovery check no connector can run: its interface has no lookup of a cancel.
const CANCEL_LOOKUP: &str = "unknown_cancel_is_answered";

#[test]
fn the_clients_pass_the_contract_suite() {
    assert_eq!(run_all::<Connected<false>>(&setup()), []);
}

#[test]
fn the_clients_pass_the_fault_checks() {
    let faults = run_faults::<Connected<false>>(&setup());
    assert_eq!(faults.violations, []);
    assert_eq!(faults.skipped, Vec::<&str>::new());
}

#[test]
fn the_clients_pass_the_recovery_checks_where_absence_proves_nothing() {
    let recovery = run_recovery::<Connected<false>>(&setup());
    assert_eq!(recovery.violations, []);
    assert_eq!(recovery.skipped, [CANCEL_LOOKUP]);
}

#[test]
fn the_clients_pass_the_recovery_checks_where_absence_is_final() {
    let recovery = run_recovery::<Connected<true>>(&setup());
    assert_eq!(recovery.violations, []);
    assert_eq!(recovery.skipped, [CANCEL_LOOKUP, "pending_command_is_not_found"]);
}
