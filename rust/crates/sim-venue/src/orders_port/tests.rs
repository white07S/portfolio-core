#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! The venue contract suite against the simulated venue behind its orders-port adapter, and
//! the adapter's own conversion of reports to venue facts.
//!
//! A [`node_runtime::Dispatch`] can only be made by the runtime, so these tests reach the
//! port's `send` through the same private step it uses. `tests/orders_port_send.rs` drives
//! `send` itself, through a runner.

use std::num::NonZeroUsize;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use journal::RecordSeq;
use market_data::{Header, Quote, SourceTag};
use money::{Currency, Price, Quantity};
use node::{Completeness, ReconciliationRow, VenueFact};
use node_runtime::{DEFAULT_QUERY_LIMIT, SendResult, Transport};
use node_runtime::{OrdersPort, Query, QueryAnswer, VenueQueries};
use orders::{Command, CommandOutcome, OrderEvent, PlaceOrder, Scope};
use rust_decimal::Decimal;

use crate::{Action, Config, FeeSchedule, FeeTiming, Match, Script, SimOrders, SimVenue};
/// A schedule that charges nothing, for tests that are not about fees.
fn no_fees() -> FeeSchedule {
    FeeSchedule::new(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, FeeTiming::WithFill).unwrap()
}

use venue_contract::{
    Answer, Behaviour, Burst, DuplicateSend, Fact, Fault, Setup, Unsupported, VenueHarness, run_all,
    run_faults, run_recovery,
};

const T0_MS: i64 = 1_700_000_000_000;

fn px(hundredths: i64) -> Price {
    Price::from_decimal(Decimal::new(hundredths, 2)).unwrap()
}
fn qty(n: i64) -> Quantity {
    Quantity::from_decimal(Decimal::new(n, 0)).unwrap()
}
fn instrument() -> InstrumentId {
    InstrumentId::new("EXAMPLE").unwrap()
}
fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}
fn continuous() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase: ExecutionPhase::Continuous,
    }
}
fn start() -> Timestamp {
    Timestamp::from_unix_millis(T0_MS)
}

/// A venue over `setup`'s market, shown as one quote at `setup.start`.
fn adapter(setup: &Setup) -> SimOrders {
    let spec = InstrumentSpec::new(
        Decimal::new(1, 2),
        setup.lot.to_decimal(),
        Decimal::ZERO,
        setup.currency,
        PriceSign::Positive,
    )
    .unwrap();
    let config = Config::new(setup.scope, setup.instrument, spec, Decimal::ONE, no_fees()).unwrap();
    let mut orders = SimOrders::new(SimVenue::new(config), setup.start);
    let header = Header::new(setup.instrument, SourceTag::new(1), setup.start, setup.start);
    let quote = Quote::new(
        header,
        Some((setup.bid, setup.bid_size)),
        Some((setup.ask, setup.ask_size)),
    );
    orders.set_session(Some(setup.phase.session));
    orders.on_quote(setup.start, &quote).unwrap();
    orders
}

fn answer(part: QueryAnswer) -> Answer {
    let found = |fact| match part.query {
        Query::Command { command_id, .. } => Answer::Fact {
            command_id,
            observed_at: part.observed_at,
            fact,
        },
        Query::Report { .. } => panic!("a report was answered {fact:?}"),
    };
    match part.fact {
        VenueFact::Order {
            client_order_id,
            event,
            ..
        } => found(Fact::Order {
            client_order_id,
            event,
        }),
        VenueFact::Execution(execution) => found(Fact::Execution(execution)),
        VenueFact::CommandNotFound {
            command_id,
            client_order_id,
            observed_at,
            ..
        } => Answer::NotFound {
            command_id,
            client_order_id,
            observed_at,
        },
        VenueFact::ReconciliationRow {
            request_id,
            row:
                ReconciliationRow::Order {
                    client_order_id,
                    quantity,
                    filled,
                    phase,
                    ..
                },
            ..
        } => Answer::OpenOrder {
            request_id,
            client_order_id,
            quantity,
            filled,
            phase,
        },
        VenueFact::ReconciliationRow {
            request_id,
            row: ReconciliationRow::Execution(execution),
            ..
        } => Answer::Execution {
            request_id,
            execution,
        },
        VenueFact::ReconciliationEnd {
            request_id,
            rows,
            cutoff,
            complete,
            ..
        } => Answer::End {
            request_id,
            rows,
            complete: complete.orders && complete.executions,
            cutoff,
        },
        other => panic!("the venue answered {other:?}"),
    }
}

struct Harness {
    orders: SimOrders,
    now: Timestamp,
    /// Commands sent so far, to number the next one for the script.
    sent: u64,
}

impl Harness {
    fn query(&self, query: venue_contract::Query) -> Query {
        let scope = self.orders.venue.scope();
        match query {
            venue_contract::Query::Command {
                command_id,
                client_order_id,
            } => Query::Command {
                scope,
                command_id,
                client_order_id,
            },
            venue_contract::Query::Report { request_id, since } => Query::Report {
                scope,
                request_id,
                since,
            },
        }
    }

    /// Takes every answer. A dropped link holds them back; the harness waits for it.
    fn answered(&mut self) -> Vec<Answer> {
        if let Some(back) = self.orders.venue.down_until() {
            self.advance(back);
        }
        let mut context = Context::from_waker(Waker::noop());
        let mut out = Vec::new();
        while let Poll::Ready(part) = self.orders.poll_answer(&mut context) {
            out.push(answer(part));
        }
        out
    }
}

impl VenueHarness for Harness {
    fn start(setup: &Setup) -> Self {
        Self {
            orders: adapter(setup),
            now: setup.start,
            sent: 0,
        }
    }

    fn behaviour(&self) -> Behaviour {
        Behaviour::new(DuplicateSend::Refused)
    }

    fn send(&mut self, command: Command) -> CommandOutcome {
        self.sent += 1;
        let record = RecordSeq::FIRST;
        self.orders.take(record, command);
        let mut context = Context::from_waker(Waker::noop());
        let Poll::Ready(SendResult {
            record: back,
            transport,
        }) = OrdersPort::<Command>::poll_result(&mut self.orders, &mut context)
        else {
            panic!("a send left no result");
        };
        assert_eq!(back, record);
        match transport {
            Transport::Called(outcome) => outcome,
            Transport::NotSent(code) => panic!("not sent: {code:?}"),
            Transport::Withheld(_) => panic!("the simulated venue withholds nothing"),
        }
    }

    fn advance(&mut self, to: Timestamp) {
        self.now = to;
        self.orders.advance(to);
    }

    fn drain(&mut self) -> Vec<Fact> {
        let mut out = Vec::new();
        // A fee is its own queue; it is taken first at equal times only when it leads its fill,
        // so merge by visible time, a fact before a fee.
        loop {
            let fact_at = self.orders.facts().next_at().filter(|at| *at <= self.now);
            let fee_at = self.orders.fees().next_at().filter(|at| *at <= self.now);
            let take_fee = match (fact_at, fee_at) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(fact), Some(fee)) => fee < fact,
            };
            if take_fee {
                let (_, fee) = self.orders.fees().pop_due(self.now).unwrap();
                out.push(Fact::Fee {
                    execution: fee.execution(),
                });
                continue;
            }
            let Some((_, fact)) = self.orders.facts().pop_due(self.now) else {
                break;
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
                other => panic!("the venue reported {other:?}"),
            });
        }
        out
    }

    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        let action = match fault {
            Fault::Reject(code) => Action::Reject(code),
            Fault::Unknown { applied } => Action::Unknown { applied },
            Fault::Delay(by) => Action::Delay(by),
            Fault::PartialFills(sizes) => Action::PartialFills(sizes),
            Fault::Duplicate(after) => Action::Duplicate(after),
            Fault::Conflict(after) => Action::Conflict(after),
            Fault::FeeBeforeFill(lead) => Action::FeeBeforeFill(lead),
            Fault::Disconnect(by) => Action::Disconnect(by),
            Fault::CancelRace => Action::CancelRace,
            Fault::Late(by) => Action::Late(by),
            _ => return Err(Unsupported),
        };
        self.orders
            .script(Script::new().on(Match::Command(self.sent + 1), action));
        Ok(())
    }

    fn ask(&mut self, query: venue_contract::Query) -> Result<Vec<Answer>, Unsupported> {
        let query = self.query(query);
        VenueQueries::ask(&mut self.orders, query);
        Ok(self.answered())
    }

    fn query_limit(&self) -> Option<NonZeroUsize> {
        Some(DEFAULT_QUERY_LIMIT)
    }

    fn ask_together(&mut self, queries: &[venue_contract::Query]) -> Result<Burst, Unsupported> {
        // A dropped link is how this venue holds its answers back.
        self.inject(Fault::Disconnect(Duration::from_secs(5)))?;
        self.send(buy(1, 100, start().plus(Duration::from_secs(60))));
        for &query in queries {
            let query = self.query(query);
            VenueQueries::ask(&mut self.orders, query);
        }
        let waiting = self.orders.waiting();
        Ok(Burst {
            waiting,
            answers: self.answered(),
        })
    }
}

fn setup(lot: Decimal) -> Setup {
    Setup::new(
        scope(),
        instrument(),
        Currency::new("USD", 2).unwrap(),
        continuous(),
        start(),
        (px(2500), qty(5)),
        (px(2501), qty(3)),
        Quantity::from_decimal(lot).unwrap(),
    )
    .unwrap()
}

#[test]
fn the_venue_passes_the_contract_suite() {
    let violations = run_all::<Harness>(&setup(Decimal::ONE));
    assert!(violations.is_empty(), "{violations:#?}");
}

#[test]
fn the_venue_passes_the_fault_checks() {
    for lot in [Decimal::ONE, Decimal::new(1, 9)] {
        let faults = run_faults::<Harness>(&setup(lot));
        assert!(faults.violations.is_empty(), "{:#?}", faults.violations);
        assert!(faults.skipped.is_empty(), "{:?}", faults.skipped);
    }
}

#[test]
fn the_venue_passes_the_suite_with_the_smallest_lot() {
    let violations = run_all::<Harness>(&setup(Decimal::new(1, 9)));
    assert!(violations.is_empty(), "{violations:#?}");
}

fn buy(n: u32, limit: i64, deadline: Timestamp) -> Command {
    Command::Place(PlaceOrder::new(
        CommandId::new(format!("cmd-{n}")).unwrap(),
        ClientOrderId::new(format!("ord-{n}")).unwrap(),
        scope(),
        instrument(),
        contracts::OrderSide::Buy,
        qty(5),
        Some(px(limit)),
        continuous(),
        deadline.unix_millis(),
    ))
}

#[test]
fn reports_wait_in_the_queue_for_their_time_and_carry_the_scope() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let deadline = start().plus(Duration::from_secs(10));
    // Marketable for 3 at the ask, 2 resting until the deadline.
    orders.submit(buy(1, 2501, deadline)).unwrap();
    assert_eq!(orders.facts().next_at(), Some(start()));

    orders.advance(deadline);
    let mut seen = Vec::new();
    while let Some((at, fact)) = orders.facts().pop_due(deadline) {
        seen.push((at, fact));
    }
    assert!(seen.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    let (at, last) = seen.last().unwrap();
    assert_eq!(*at, deadline);
    assert_eq!(
        last,
        &VenueFact::Order {
            scope: scope(),
            client_order_id: ClientOrderId::new("ord-1").unwrap(),
            event: OrderEvent::Cancelled,
        }
    );
    assert!(orders.facts().is_empty());
}

#[test]
fn a_fact_is_not_released_before_its_time() {
    let mut orders = adapter(&setup(Decimal::ONE));
    orders
        .submit(buy(1, 2501, start().plus(Duration::from_secs(10))))
        .unwrap();
    let before = Timestamp::from_unix_millis(T0_MS - 1);
    assert!(orders.facts().pop_due(before).is_none());
    assert!(orders.facts().pop_due(start()).is_some());
}

#[test]
fn the_port_names_the_ids_and_has_no_result_before_a_send() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let command = buy(7, 2501, start().plus(Duration::from_secs(10)));
    let identity = orders.identity(&command);
    assert_eq!(identity.command_id, CommandId::new("cmd-7").unwrap());
    assert_eq!(identity.client_order_id, ClientOrderId::new("ord-7").unwrap());
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(
        OrdersPort::<Command>::poll_result(&mut orders, &mut context),
        Poll::Pending
    ));
}

#[test]
fn a_send_queues_its_result_under_its_record_and_a_stopped_venue_answers_not_sent() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let mut context = Context::from_waker(Waker::noop());
    let deadline = start().plus(Duration::from_secs(10));
    orders.take(RecordSeq::FIRST, buy(1, 2501, deadline));
    let Poll::Ready(result) = OrdersPort::<Command>::poll_result(&mut orders, &mut context) else {
        panic!("no result");
    };
    assert_eq!(result.record, RecordSeq::FIRST);
    assert!(matches!(
        result.transport,
        Transport::Called(CommandOutcome::Success)
    ));
    assert!(matches!(
        OrdersPort::<Command>::poll_result(&mut orders, &mut context),
        Poll::Pending
    ));
    assert!(orders.facts().next_at().is_some());

    // The same command id again, after the venue stopped, is not sent.
    orders.broken = Some(crate::SimError::ExecutionCounter);
    orders.take(RecordSeq::FIRST, buy(2, 2501, deadline));
    let Poll::Ready(result) = OrdersPort::<Command>::poll_result(&mut orders, &mut context) else {
        panic!("no result");
    };
    assert!(matches!(result.transport, Transport::NotSent(_)));
}

/// A venue that says it was scripted and then behaves normally: every fault check must catch it.
struct Deaf(Harness);

impl VenueHarness for Deaf {
    fn start(setup: &Setup) -> Self {
        Self(Harness::start(setup))
    }
    fn behaviour(&self) -> Behaviour {
        self.0.behaviour()
    }
    fn send(&mut self, command: Command) -> CommandOutcome {
        self.0.send(command)
    }
    fn advance(&mut self, to: Timestamp) {
        self.0.advance(to);
    }
    fn drain(&mut self) -> Vec<Fact> {
        self.0.drain()
    }
    fn inject(&mut self, _: Fault) -> Result<(), Unsupported> {
        Ok(())
    }
}

#[test]
fn a_venue_that_ignores_its_script_fails_every_fault_check() {
    let faults = run_faults::<Deaf>(&setup(Decimal::ONE));
    let failed: Vec<_> = faults.violations.iter().map(|v| v.check).collect();
    // `CancelRace` and the unscripted halves of other checks may pass by chance, but each fault
    // that changes what is reported must show.
    for check in [
        "scripted_reject",
        "scripted_unknown",
        "scripted_delay",
        "scripted_partial_fills",
        "scripted_duplicate",
        "scripted_conflict",
        "scripted_fee_before_fill",
        "scripted_disconnect",
        "scripted_cancel_race",
    ] {
        assert!(
            failed.contains(&check),
            "{check} passed a venue that ignored it: {failed:?}"
        );
    }
}

#[test]
fn the_venue_passes_the_recovery_checks() {
    for lot in [Decimal::ONE, Decimal::new(1, 8)] {
        let recovery = run_recovery::<Harness>(&setup(lot));
        assert_eq!(recovery.violations, []);
        assert_eq!(recovery.skipped, Vec::<&str>::new());
    }
}

/// Loses the first part of every answer.
struct Forgetful(Harness);

impl VenueHarness for Forgetful {
    fn start(setup: &Setup) -> Self {
        Self(Harness::start(setup))
    }
    fn behaviour(&self) -> Behaviour {
        self.0.behaviour()
    }
    fn send(&mut self, command: Command) -> CommandOutcome {
        self.0.send(command)
    }
    fn advance(&mut self, to: Timestamp) {
        self.0.advance(to);
    }
    fn drain(&mut self) -> Vec<Fact> {
        self.0.drain()
    }
    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        self.0.inject(fault)
    }
    fn ask(&mut self, query: venue_contract::Query) -> Result<Vec<Answer>, Unsupported> {
        let mut answer = self.0.ask(query)?;
        answer.remove(0);
        Ok(answer)
    }
}

#[test]
fn a_venue_with_incomplete_answers_fails_every_recovery_check() {
    let recovery = run_recovery::<Forgetful>(&setup(Decimal::ONE));
    assert_eq!(recovery.violations.len(), 5, "{:#?}", recovery.violations);
}

/// Declares that "not found" proves absence, which the simulator does not.
struct Overclaiming(Harness);

impl VenueHarness for Overclaiming {
    fn start(setup: &Setup) -> Self {
        Self(Harness::start(setup))
    }
    fn behaviour(&self) -> Behaviour {
        self.0.behaviour().with_final_absence()
    }
    fn send(&mut self, command: Command) -> CommandOutcome {
        self.0.send(command)
    }
    fn advance(&mut self, to: Timestamp) {
        self.0.advance(to);
    }
    fn drain(&mut self) -> Vec<Fact> {
        self.0.drain()
    }
    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        self.0.inject(fault)
    }
    fn ask(&mut self, query: venue_contract::Query) -> Result<Vec<Answer>, Unsupported> {
        self.0.ask(query)
    }
}

#[test]
fn a_late_command_breaks_a_claim_of_final_absence() {
    let recovery = run_recovery::<Overclaiming>(&setup(Decimal::ONE));
    let [violation] = &recovery.violations[..] else {
        panic!("{:#?}", recovery.violations);
    };
    assert_eq!(violation.check, "pending_command_is_not_found");
}

fn asked(orders: &mut SimOrders, query: Query) -> Vec<VenueFact> {
    VenueQueries::ask(orders, query);
    let mut context = Context::from_waker(Waker::noop());
    let mut out = Vec::new();
    while let Poll::Ready(part) = orders.poll_answer(&mut context) {
        assert_eq!(part.query, query);
        out.push(part.fact);
    }
    out
}

#[test]
fn a_query_for_another_account_finds_nothing_and_an_incomplete_empty_report() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let place = buy(1, 100, start().plus(Duration::from_secs(60)));
    orders.submit(place.clone()).unwrap();
    let other = Scope::new("example-venue", "ACC-0002").unwrap();

    let command = asked(
        &mut orders,
        Query::Command {
            scope: other,
            command_id: *place.command_id(),
            client_order_id: *place.client_order_id(),
        },
    );
    assert!(
        matches!(command[..], [VenueFact::CommandNotFound { .. }]),
        "{command:?}"
    );

    let report = asked(
        &mut orders,
        Query::Report {
            scope: other,
            request_id: CommandId::new("req-1").unwrap(),
            since: start(),
        },
    );
    assert!(
        matches!(
            report[..],
            [VenueFact::ReconciliationEnd {
                rows: 0,
                complete: Completeness {
                    orders: false,
                    executions: false,
                    positions: false,
                    cash: false,
                },
                ..
            }]
        ),
        "{report:?}"
    );
}

#[test]
fn an_answer_waits_for_a_dropped_link_and_a_report_leaves_out_older_executions() {
    let mut orders = adapter(&setup(Decimal::ONE));
    orders.script(Script::new().on(Match::Command(1), Action::Disconnect(Duration::from_secs(5))));
    orders
        .submit(buy(1, 10_000, start().plus(Duration::from_secs(60))))
        .unwrap();
    let report = Query::Report {
        scope: scope(),
        request_id: CommandId::new("req-1").unwrap(),
        since: start().plus(Duration::from_secs(1)),
    };

    assert_eq!(asked(&mut orders, report), []);
    let looked = orders.now;
    orders.advance(start().plus(Duration::from_secs(5)));
    let mut context = Context::from_waker(Waker::noop());
    // The part left open is listed; the fill, made before `since`, is not.
    let row = orders.poll_answer(&mut context);
    // The cutoff is when the venue looked, not when the answer arrived.
    assert!(
        matches!(
            &row,
            Poll::Ready(QueryAnswer {
                fact: VenueFact::ReconciliationRow {
                    row: ReconciliationRow::Order { .. },
                    ..
                },
                observed_at,
                ..
            }) if *observed_at == looked
        ),
        "{row:?}"
    );
    let end = orders.poll_answer(&mut context);
    assert!(
        matches!(
            end,
            Poll::Ready(QueryAnswer {
                fact: VenueFact::ReconciliationEnd { rows: 1, .. },
                ..
            })
        ),
        "{end:?}"
    );
}

#[test]
fn a_query_about_a_modify_reports_the_new_terms_and_confirms_it() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let place = buy(1, 100, start().plus(Duration::from_secs(60)));
    orders.submit(place.clone()).unwrap();
    let modify = orders::ModifyOrder::new(
        CommandId::new("cmd-2").unwrap(),
        *place.client_order_id(),
        Some(qty(2)),
        None,
        continuous(),
        start().plus(Duration::from_secs(60)).unix_millis(),
    )
    .unwrap();
    orders.submit(Command::Modify(modify.clone())).unwrap();

    let answer = asked(
        &mut orders,
        Query::Command {
            scope: scope(),
            command_id: modify.command_id,
            client_order_id: *place.client_order_id(),
        },
    );

    let events: Vec<_> = answer
        .into_iter()
        .map(|fact| match fact {
            VenueFact::Order { event, .. } => event,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        events,
        [
            OrderEvent::Acknowledged,
            OrderEvent::Modified {
                quantity: qty(2),
                limit_price: Some(px(100)),
            },
            OrderEvent::CommandConfirmed {
                command_id: modify.command_id
            },
        ]
    );
}

/// Changes one thing in every answer about a command.
struct Altered<const ID: bool>(Harness);

impl<const ID: bool> VenueHarness for Altered<ID> {
    fn start(setup: &Setup) -> Self {
        Self(Harness::start(setup))
    }
    fn behaviour(&self) -> Behaviour {
        self.0.behaviour()
    }
    fn send(&mut self, command: Command) -> CommandOutcome {
        self.0.send(command)
    }
    fn advance(&mut self, to: Timestamp) {
        self.0.advance(to);
    }
    fn drain(&mut self) -> Vec<Fact> {
        self.0.drain()
    }
    fn inject(&mut self, fault: Fault) -> Result<(), Unsupported> {
        self.0.inject(fault)
    }
    fn ask(&mut self, query: venue_contract::Query) -> Result<Vec<Answer>, Unsupported> {
        let mut answer = self.0.ask(query)?;
        for part in &mut answer {
            if let Answer::Fact { command_id, fact, .. } = part {
                if ID {
                    *command_id = CommandId::new("cmd-other").unwrap();
                } else if let Fact::Execution(execution) = fact {
                    execution.fill.execution_id = ExecutionId::new("sim-other").unwrap();
                }
            }
        }
        Ok(answer)
    }
}

#[test]
fn an_answer_naming_another_execution_fails_the_unknown_place_check() {
    let recovery = run_recovery::<Altered<false>>(&setup(Decimal::ONE));
    let [violation] = &recovery.violations[..] else {
        panic!("{:#?}", recovery.violations);
    };
    assert_eq!(violation.check, "unknown_place_is_answered");
}

#[test]
fn an_answer_under_another_command_id_fails_the_checks_that_find_a_command() {
    let recovery = run_recovery::<Altered<true>>(&setup(Decimal::ONE));
    let checks: Vec<_> = recovery
        .violations
        .iter()
        .map(|violation| violation.check)
        .collect();
    assert_eq!(
        checks,
        [
            "unknown_place_is_answered",
            "unknown_cancel_is_answered",
            "pending_command_is_not_found",
        ]
    );
}

#[test]
fn an_answer_about_an_earlier_modify_never_contradicts_the_order() {
    let mut orders = adapter(&setup(Decimal::ONE));
    let place = buy(1, 100, start().plus(Duration::from_secs(60)));
    orders.submit(place.clone()).unwrap();
    let id = *place.client_order_id();
    let modify = |command: &str, quantity| {
        orders::ModifyOrder::new(
            CommandId::new(command).unwrap(),
            id,
            Some(qty(quantity)),
            None,
            continuous(),
            start().plus(Duration::from_secs(60)).unix_millis(),
        )
        .unwrap()
    };
    let (first, second) = (modify("cmd-2", 2), modify("cmd-3", 3));
    orders.submit(Command::Modify(first.clone())).unwrap();
    orders.submit(Command::Modify(second.clone())).unwrap();
    let events = |orders: &mut SimOrders, command_id| -> Vec<OrderEvent> {
        let query = Query::Command {
            scope: scope(),
            command_id,
            client_order_id: id,
        };
        asked(orders, query)
            .into_iter()
            .filter_map(|fact| match fact {
                VenueFact::Order { event, .. } => Some(event),
                _ => None,
            })
            .collect()
    };
    let confirmed = |command_id| OrderEvent::CommandConfirmed { command_id };

    // The first modify's terms are gone; only its confirmation is left to tell.
    assert_eq!(
        events(&mut orders, first.command_id),
        [OrderEvent::Acknowledged, confirmed(first.command_id)]
    );
    assert_eq!(
        events(&mut orders, second.command_id),
        [
            OrderEvent::Acknowledged,
            OrderEvent::Modified {
                quantity: qty(3),
                limit_price: Some(px(100)),
            },
            confirmed(second.command_id),
        ]
    );

    // A cancelled order takes no change of terms.
    orders
        .submit(Command::Cancel(orders::CancelOrder::new(
            CommandId::new("cmd-4").unwrap(),
            id,
            start().plus(Duration::from_secs(60)).unix_millis(),
        )))
        .unwrap();
    assert_eq!(
        events(&mut orders, second.command_id),
        [
            OrderEvent::Acknowledged,
            OrderEvent::Cancelled,
            confirmed(second.command_id),
        ]
    );
}
