//! Orders from cleared proofs, their commands and lifecycle, and the one fill path.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../controls-engine/tests/common/mod.rs"]
mod common;
#[allow(dead_code, reason = "shared with the data tests; this file uses some of it")]
#[path = "../../data-engine/tests/common/mod.rs"]
mod data;
#[path = "../../controls-engine/tests/common/market.rs"]
mod market;
#[path = "execution/reclaim.rs"]
mod reclaim;
#[path = "execution/recovery.rs"]
mod recovery;
#[path = "execution/sweep.rs"]
mod sweep;

use std::convert::Infallible;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use common::{ME, Risk, account, instrument, risk, running};
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide, RejectCode};
use controls_engine::{ClearedOrder, ControlsState, Market};
use execution_engine::{
    Book, CapacitySettings, Command, Error, ExecutionState, FillError, LedgerSettings, Output, Query, Reason,
    Refusal, ReportResult, SavedOrder, Settings, SettingsError, SweepProgress, Values,
};
use ids::StrategyTag;
use market::{CONTINUOUS, TTL, listed, ns, quoted};
use money::{Currency, Price, Quantity, Size};
use orders::{Applied, Execution, Fill, FillRefused, NewExecution, Order, OrderEvent, Scope, Status};
use portfolio::{ApplyError, Balance, Limits};
use rust_decimal::Decimal;

/// Everything execution emitted, in room reserved up front.
struct Seen {
    commands: Vec<Command>,
    orders: Vec<(ClientOrderId, Status, Size)>,
    refusals: Vec<Refusal>,
    holds: Vec<(Scope, Reason)>,
    queries: Vec<Query>,
    reports: Vec<(CommandId, ReportResult)>,
    pending: Vec<(CommandId, Scope)>,
    sweeps: Vec<u32>,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            commands: Vec::with_capacity(32),
            orders: Vec::with_capacity(32),
            refusals: Vec::with_capacity(32),
            holds: Vec::with_capacity(32),
            queries: Vec::with_capacity(32),
            reports: Vec::with_capacity(8),
            pending: Vec::with_capacity(32),
            sweeps: Vec::with_capacity(32),
        }
    }
}

impl Output for Seen {
    type Error = Infallible;

    fn command(&mut self, command: Command) -> Result<(), Infallible> {
        self.commands.push(command);
        Ok(())
    }
    fn order_changed(&mut self, id: ClientOrderId, status: Status, filled: Size) -> Result<(), Infallible> {
        self.orders.push((id, status, filled));
        Ok(())
    }
    fn refused(&mut self, refusal: Refusal) -> Result<(), Infallible> {
        self.refusals.push(refusal);
        Ok(())
    }
    fn hold(&mut self, scope: Scope, reason: Reason) -> Result<(), Infallible> {
        self.holds.push((scope, reason));
        Ok(())
    }
    fn query(&mut self, query: Query) -> Result<(), Infallible> {
        self.queries.push(query);
        Ok(())
    }
    fn report_pending(&mut self, request_id: CommandId, scope: Scope) -> Result<(), Infallible> {
        self.pending.push((request_id, scope));
        Ok(())
    }
    fn reconciled(&mut self, request_id: CommandId, result: ReportResult) -> Result<(), Infallible> {
        self.reports.push((request_id, result));
        Ok(())
    }
    fn sweep(&mut self, due: u32) -> Result<(), Infallible> {
        self.sweeps.push(due);
        Ok(())
    }
}

impl Seen {
    fn reasons(&mut self) -> Vec<Reason> {
        self.refusals.drain(..).map(|refusal| refusal.reason).collect()
    }
}

struct Books(portfolio::Book);

impl Book for &mut Books {
    type Error = ApplyError;

    fn book(self, new: NewExecution<'_>, order: &mut Order) -> Result<Applied, FillRefused<ApplyError>> {
        new.apply(order, &mut self.0)
    }
}

fn books(positions: usize) -> Books {
    let usd = Currency::new("USD", 2).unwrap();
    let limits = Limits {
        positions,
        lots_per_position: 8,
        currencies: 1,
        accounting_identities: 4,
        waiting_fees: 2,
    };
    let cash = vec![Balance::new(Decimal::from(1_000_000), usd)];
    Books(portfolio::Book::new(account(), limits, cash).unwrap())
}

fn settings(orders: usize, ledger: usize) -> Settings {
    Settings {
        id_namespace: "node-a".into(),
        command_ttl: 5_000_000,
        capacity: CapacitySettings {
            orders,
            report_rows: 8,
            report_step: 8,
            sweep_step: 8,
        },
        ledger: LedgerSettings {
            capacity: ledger,
            retention: 1_000_000_000,
        },
        venues: Vec::new(),
        closed_order_retention: None,
    }
}

fn state(orders: usize) -> ExecutionState {
    ExecutionState::try_new(&settings(orders, 8)).unwrap()
}

/// Real cleared orders: risk's proof, then controls' barrier.
struct Chain {
    controls: ControlsState,
    risk: Risk,
}

impl Chain {
    fn new() -> Self {
        Self {
            controls: running(4),
            risk: risk(),
        }
    }

    fn cleared(&mut self, id: &str, now: i64) -> ClearedOrder {
        self.cleared_for(id, now, TTL)
    }

    /// A purchase of 10 ACME at 100.
    fn cleared_for(&mut self, id: &str, now: i64, ttl: Duration) -> ClearedOrder {
        let passed = self
            .risk
            .passed_with(id, OrderSide::Buy, CONTINUOUS, ns(1_000_000_000), ns(now));
        let (data, calendar) = (quoted(500), listed());
        let market = Market {
            calendar: &calendar,
            data: &data,
        };
        self.controls.clear(passed, market, ttl, ns(now)).unwrap().0
    }
}

/// An order placed at 600 ns, whose clearance runs for ten milliseconds of calendar permitting.
fn placed(state: &mut ExecutionState, chain: &mut Chain, id: &str, out: &mut Seen) -> ClientOrderId {
    // The test calendar's cut-off is at 40000 ns, under a millisecond, so the deadline rounds
    // down to 0 ms: place before the epoch millisecond that ends there.
    let cleared = chain.cleared(id, 600);
    state
        .place(cleared, Timestamp::from_unix_nanos(-1_000_000), out)
        .unwrap();
    id_of(id)
}

fn id_of(id: &str) -> ClientOrderId {
    ClientOrderId::new(id).unwrap()
}

fn command_id(text: &str) -> CommandId {
    CommandId::new(text).unwrap()
}

fn status(state: &ExecutionState, id: ClientOrderId) -> Status {
    state.order(&id).unwrap().order().status()
}

fn ms(millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(millis)
}

fn quantity(units: i64) -> Quantity {
    Quantity::from_decimal(Decimal::from(units)).unwrap()
}

fn execution(id: &str, order: ClientOrderId, units: i64) -> Execution {
    Execution {
        scope: account(),
        instrument: instrument("ACME"),
        client_order_id: order,
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: quantity(units),
            price: Price::from_decimal(Decimal::from(100)).unwrap(),
            executed_at: ns(700),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

#[test]
fn a_place_takes_its_values_from_the_proof_and_gets_a_stable_id() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);

    let [command] = out.commands.as_slice() else {
        panic!("one command")
    };
    assert!(!command.is_cancel());
    assert_eq!(command.command_id(), command_id("node-a-1"));
    assert_eq!(command.client_order_id(), id);
    let clearance = command.clearance().unwrap();
    let Values::Place(place) = command.values() else {
        panic!("a place")
    };
    assert_eq!(place.scope, account());
    assert_eq!(place.instrument, instrument("ACME"));
    assert_eq!((place.side, place.quantity), (OrderSide::Buy, quantity(10)));
    assert_eq!(place.limit_price, Some(clearance.proposal().limit));
    assert_eq!(place.phase, CONTINUOUS);
    // 700 ns, rounded down: never later than the clearance's.
    assert_eq!(clearance.command_deadline(), ns(700));
    assert_eq!(place.deadline_ms, 0);

    let tracked = state.order(&id).unwrap();
    assert_eq!(tracked.order().scope(), account());
    assert_eq!(tracked.order().instrument(), instrument("ACME"));
    assert_eq!(tracked.clearance().strategy, ME);
    assert_eq!(out.orders, [(id, Status::PendingNew, Size::ZERO)]);

    placed(&mut state, &mut chain, "b", &mut out);
    assert_eq!(out.commands[1].command_id(), command_id("node-a-2"));
    assert_eq!(state.issued(), 2);
}

#[test]
fn a_repeated_client_order_id_and_a_full_table_place_nothing() {
    let (mut state, mut chain, mut out) = (state(1), Chain::new(), Seen::default());
    placed(&mut state, &mut chain, "a", &mut out);
    // The same id again, as a new proof from a second risk state.
    let again = Chain::new().cleared("a", 600);
    state.place(again, ms(-1), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::DuplicateConflict]);
    assert_eq!((out.commands.len(), state.issued()), (1, 1));

    let more = chain.cleared("b", 600);
    assert_eq!(state.place(more, ms(-1), &mut out), Err(Error::OrdersFull));
    assert_eq!(state.orders().len(), 1);
}

#[test]
fn a_deadline_that_has_passed_in_whole_milliseconds_is_never_sent() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let cleared = chain.cleared("a", 600);
    state.place(cleared, ns(600), &mut out).unwrap();
    assert!(out.commands.is_empty());
    assert_eq!(status(&state, id_of("a")), Status::NeverSent);
    assert_eq!(out.orders, [(id_of("a"), Status::NeverSent, Size::ZERO)]);
    assert_eq!(out.reasons(), [Reason::CommandExpired]);
}

#[test]
fn one_cancel_is_outstanding_per_order() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    out.commands.clear();

    state.cancel(id_of("none"), None, ms(10), &mut out).unwrap();
    state.cancel(id, Some(StrategyTag(2)), ms(10), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::UnknownOrder, Reason::UnknownOrder]);
    assert!(out.commands.is_empty());

    state.cancel(id, Some(ME), ms(10), &mut out).unwrap();
    state.cancel(id, None, ms(12), &mut out).unwrap();
    assert_eq!(out.commands.len(), 1);
    assert!(out.commands[0].is_cancel() && out.commands[0].clearance().is_none());
    let Values::Cancel(cancel) = out.commands[0].values() else {
        panic!("a cancel")
    };
    assert_eq!(
        (cancel.command_id, cancel.deadline_ms),
        (command_id("node-a-2"), 15)
    );
    assert_eq!(
        status(&state, id),
        Status::PendingNew,
        "the venue has not confirmed"
    );

    // Past its deadline with nothing unknown, a new one replaces it.
    state.cancel(id, None, ms(15), &mut out).unwrap();
    assert_eq!(out.commands[1].command_id(), command_id("node-a-3"));

    // With an unknown outcome it is not replaced, however late.
    let unknown = OrderEvent::CommandUnknown {
        command_id: command_id("node-a-3"),
    };
    state
        .venue_event(account(), id, &unknown, ms(1), &mut out)
        .unwrap();
    state.cancel(id, None, ms(100), &mut out).unwrap();
    assert_eq!(out.commands.len(), 2);

    // A definitive refusal allows another.
    let refused = OrderEvent::CommandRefused {
        command_id: command_id("node-a-3"),
        code: RejectCode::Other,
    };
    state
        .venue_event(account(), id, &refused, ms(1), &mut out)
        .unwrap();
    state.cancel(id, None, ms(101), &mut out).unwrap();
    assert_eq!(out.commands[2].command_id(), command_id("node-a-4"));

    state
        .venue_event(account(), id, &OrderEvent::Cancelled, ms(1), &mut out)
        .unwrap();
    state.cancel(id, None, ms(200), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    assert_eq!(out.commands.len(), 3);
}

#[test]
fn venue_facts_move_the_order_and_contradictions_ask_for_a_halt() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    out.orders.clear();
    let ack = OrderEvent::Acknowledged;

    let other = Scope::new("V1", "A2").unwrap();
    state.venue_event(other, id, &ack, ms(1), &mut out).unwrap();
    state
        .venue_event(account(), id_of("none"), &ack, ms(1), &mut out)
        .unwrap();
    assert_eq!(status(&state, id), Status::PendingNew);
    assert_eq!(out.reasons(), [Reason::OrderContradiction, Reason::UnknownOrder]);
    assert_eq!(out.holds.len(), 2);

    let never_made = OrderEvent::CommandUnknown {
        command_id: command_id("node-a-9"),
    };
    state
        .venue_event(account(), id, &never_made, ms(1), &mut out)
        .unwrap();
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    assert_eq!(state.order(&id).unwrap().order().unresolved().count(), 0);

    state.venue_event(account(), id, &ack, ms(1), &mut out).unwrap();
    state.venue_event(account(), id, &ack, ms(1), &mut out).unwrap();
    assert_eq!(out.orders, [(id, Status::Working, Size::ZERO)]);

    let rejected = OrderEvent::Rejected {
        code: RejectCode::Other,
    };
    state
        .venue_event(account(), id, &rejected, ms(1), &mut out)
        .unwrap();
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    assert_eq!(status(&state, id), Status::Working);
}

#[test]
fn a_command_refused_before_it_left_was_never_sent() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let id = placed(&mut state, &mut chain, "a", &mut out);
    state.cancel(id, None, ms(1), &mut out).unwrap();

    state
        .command_refused(command_id("node-a-2"), ms(1), &mut out)
        .unwrap();
    assert_eq!(state.order(&id).unwrap().cancel(), None);
    state
        .command_refused(command_id("node-a-1"), ms(1), &mut out)
        .unwrap();
    assert_eq!(status(&state, id), Status::NeverSent);
    state
        .command_refused(command_id("node-a-9"), ms(1), &mut out)
        .unwrap();
    assert!(out.refusals.is_empty());
}

#[test]
fn a_fill_goes_through_the_ledger_to_the_order_and_the_book_once() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let mut books = books(2);
    let id = placed(&mut state, &mut chain, "a", &mut out);
    out.orders.clear();

    let first = execution("exec-1", id, 4);
    state.fill(&first, ns(800), &mut books, &mut out).unwrap();
    state.fill(&first, ns(801), &mut books, &mut out).unwrap();
    let four = Size::from(quantity(4));
    assert_eq!(out.orders, [(id, Status::PartiallyFilled, four)]);
    let position = |books: &Books| books.0.position(&instrument("ACME")).unwrap().quantity();
    assert_eq!(position(&books), Decimal::from(4));
    assert_eq!(state.ledger().len(), 1);

    let changed = execution("exec-1", id, 5);
    state.fill(&changed, ns(802), &mut books, &mut out).unwrap();
    state
        .fill(
            &execution("exec-2", id_of("none"), 1),
            ns(803),
            &mut books,
            &mut out,
        )
        .unwrap();
    assert_eq!(out.reasons(), [Reason::DuplicateConflict, Reason::UnknownOrder]);
    assert_eq!(out.holds.len(), 2);
    assert_eq!((position(&books), state.ledger().len()), (Decimal::from(4), 1));

    // A late fill after the cancel, and beyond the quantity: booked in full and reported.
    state
        .venue_event(account(), id, &OrderEvent::Cancelled, ms(1), &mut out)
        .unwrap();
    state
        .fill(&execution("exec-3", id, 7), ns(804), &mut books, &mut out)
        .unwrap();
    assert_eq!(status(&state, id), Status::Cancelled);
    assert_eq!(position(&books), Decimal::from(11));
    assert_eq!(out.reasons(), [Reason::Overfill]);
    assert_eq!(out.holds.last(), Some(&(account(), Reason::Overfill)));

    // Older than the retention.
    let late = execution("exec-4", id, 1);
    state
        .fill(&late, Timestamp::from_unix_millis(2_000), &mut books, &mut out)
        .unwrap();
    assert_eq!(out.reasons(), [Reason::ExecutionTooOld]);

    // A changed repeat of an entry the retention has dropped is too old, not a conflict.
    let changed = execution("exec-1", id, 5);
    state
        .fill(&changed, Timestamp::from_unix_millis(3_000), &mut books, &mut out)
        .unwrap();
    assert_eq!(out.reasons(), [Reason::ExecutionTooOld]);
}

#[test]
fn a_fill_that_cannot_be_booked_changes_nothing() {
    let (mut state, mut chain, mut out) = (
        ExecutionState::try_new(&settings(4, 1)).unwrap(),
        Chain::new(),
        Seen::default(),
    );
    let id = placed(&mut state, &mut chain, "a", &mut out);
    // A second currency, in a book with room for one.
    let mut euros = execution("exec-1", id, 1);
    euros.currency = Currency::new("EUR", 2).unwrap();
    let mut books = books(2);
    let full = state.fill(&euros, ns(800), &mut books, &mut out);
    assert!(matches!(
        full,
        Err(FillError::Book(ApplyError::CapacityReached(_)))
    ));
    assert_eq!(
        (status(&state, id), state.ledger().len()),
        (Status::PendingNew, 0)
    );

    state
        .fill(&execution("exec-1", id, 1), ns(800), &mut books, &mut out)
        .unwrap();
    let next = state.fill(&execution("exec-2", id, 1), ns(801), &mut books, &mut out);
    assert_eq!(next, Err(FillError::LedgerFull));
}

#[test]
fn a_fill_for_an_order_that_was_never_sent_is_refused() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let cleared = chain.cleared("a", 600);
    state.place(cleared, ns(600), &mut out).unwrap();
    out.reasons();
    let fill = execution("exec-1", id_of("a"), 1);
    state.fill(&fill, ns(800), &mut books(2), &mut out).unwrap();
    assert_eq!(out.reasons(), [Reason::OrderContradiction]);
    assert_eq!(out.holds, [(account(), Reason::OrderContradiction)]);
    assert_eq!(state.ledger().len(), 0);
}

#[test]
fn saved_state_restores_and_refuses_what_breaks_a_rule() {
    let (mut source, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let mut books = books(2);
    let id = placed(&mut source, &mut chain, "b", &mut out);
    placed(&mut source, &mut chain, "a", &mut out);
    source.cancel(id, None, ms(1), &mut out).unwrap();
    source
        .fill(&execution("exec-1", id, 4), ns(800), &mut books, &mut out)
        .unwrap();

    let saved: Vec<SavedOrder> = source.orders().map(SavedOrder::from).collect();
    let executions: Vec<Execution> = source.ledger().entries().cloned().collect();
    let observed = source.ledger().observed_at();
    let mut restored = state(4);
    restored
        .restore(source.issued(), saved.clone(), observed, executions.clone())
        .unwrap();
    assert!(restored.orders().eq(source.orders()));
    assert_eq!(restored.ledger(), source.ledger());
    assert_eq!(restored.issued(), 3);

    // Out of order, more than the capacity, and a status its totals contradict.
    let mut backwards = saved.clone();
    backwards.reverse();
    assert!(state(4).restore(3, backwards, observed, []).is_err());
    assert!(state(1).restore(3, saved.clone(), observed, []).is_err());
    let mut broken = saved.clone();
    broken[1].order.status = Status::Working;
    assert!(state(4).restore(3, broken, observed, []).is_err());
    // A filled notional without a fill.
    let mut broken = saved.clone();
    broken[0].order.filled_notional = broken[1].order.filled_notional;
    assert!(state(4).restore(3, broken, observed, []).is_err());
    // A counter below a saved command id would make that id again: the cancel is the third,
    // the second order's place the second, and an unresolved command counts too.
    assert!(state(4).restore(2, saved.clone(), observed, []).is_err());
    let mut broken = saved.clone();
    broken[1].cancel = None;
    assert!(state(4).restore(1, broken.clone(), observed, []).is_err());
    assert!(state(4).restore(2, broken.clone(), observed, []).is_ok());
    broken[1].order.unresolved[0] = Some(command_id("node-a-3"));
    assert!(state(4).restore(2, broken, observed, []).is_err());
    let twice = [executions.clone(), executions].concat();
    assert!(state(4).restore(3, [], observed, twice).is_err());
}

#[test]
fn nothing_allocates_after_construction() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let mut copy = ExecutionState::try_new(&settings(4, 8)).unwrap();
    let mut books = books(2);
    let (first, second) = (chain.cleared("b", 600), chain.cleared("a", 600));
    let (one, two) = (
        execution("exec-1", id_of("b"), 4),
        execution("exec-2", id_of("b"), 4),
    );

    let (changed, unknown) = (
        execution("exec-1", id_of("b"), 5),
        execution("exec-3", id_of("none"), 1),
    );
    let (over, late) = (
        execution("exec-4", id_of("b"), 7),
        execution("exec-5", id_of("b"), 1),
    );

    let counted = allocation_counter::measure(|| {
        state.place(first, ms(-1), &mut out).unwrap();
        state.place(second, ms(-1), &mut out).unwrap();
        state
            .venue_event(account(), id_of("b"), &OrderEvent::Acknowledged, ms(1), &mut out)
            .unwrap();
        state.cancel(id_of("b"), None, ms(1), &mut out).unwrap();
        state
            .command_refused(out.commands[1].command_id(), ms(1), &mut out)
            .unwrap();
        state.fill(&one, ns(800), &mut books, &mut out).unwrap();
        state.fill(&one, ns(800), &mut books, &mut out).unwrap();
        state.fill(&changed, ns(800), &mut books, &mut out).unwrap();
        state.fill(&unknown, ns(800), &mut books, &mut out).unwrap();
        copy.copy_from(&state);
        state.fill(&two, ns(801), &mut books, &mut out).unwrap();
        state.copy_from(&copy);
        state.fill(&over, ns(802), &mut books, &mut out).unwrap();
        state.fill(&late, ms(2_000), &mut books, &mut out).unwrap();
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(
        out.reasons(),
        [
            Reason::DuplicateConflict,
            Reason::UnknownOrder,
            Reason::Overfill,
            Reason::ExecutionTooOld
        ]
    );
    assert_eq!(state.orders().len(), 2);
    assert!(state.ledger().is_empty(), "the late fill aged the entries out");
}

#[test]
fn the_sizes_are_pinned() {
    assert_eq!(size_of::<Command>(), size_of::<ClearedOrder>() + 48);
    assert!(size_of::<Command>() <= 448, "{}", size_of::<Command>());
}

#[test]
fn bad_settings_are_refused() {
    let refused = |change: fn(&mut Settings)| {
        let mut settings = settings(4, 8);
        change(&mut settings);
        ExecutionState::try_new(&settings).unwrap_err()
    };
    assert_eq!(refused(|s| s.id_namespace.clear()), SettingsError::Namespace);
    assert_eq!(
        refused(|s| s.id_namespace = "a b".into()),
        SettingsError::Namespace
    );
    assert_eq!(
        refused(|s| s.id_namespace = "x".repeat(16)),
        SettingsError::Namespace
    );
    assert_eq!(refused(|s| s.command_ttl = 999_999), SettingsError::CommandTtl);
    assert_eq!(refused(|s| s.capacity.orders = 0), SettingsError::NoOrders);
    assert_eq!(
        refused(|s| s.capacity.report_rows = 0),
        SettingsError::NoReportRows
    );
    assert_eq!(refused(|s| s.capacity.sweep_step = 0), SettingsError::NoSweepStep);
    assert!(matches!(
        refused(|s| s.ledger.capacity = 0),
        SettingsError::Ledger(_)
    ));
    assert!(matches!(
        refused(|s| s.ledger.retention = 0),
        SettingsError::Ledger(_)
    ));
}

#[test]
fn an_association_is_confirmed_only_for_a_recorded_execution_of_a_held_order() {
    let (mut state, mut chain, mut out) = (state(4), Chain::new(), Seen::default());
    let mut books = books(2);
    let id = placed(&mut state, &mut chain, "a", &mut out);
    let booked = execution("exec-1", id, 2);
    // Not booked yet: nothing is filled and the ledger has not recorded it.
    assert_eq!(state.association(&booked), None);
    state.fill(&booked, ms(1), &mut books, &mut out).unwrap();

    let confirmed = state.association(&booked).unwrap();
    assert_eq!(
        (confirmed.scope(), confirmed.execution(), confirmed.order()),
        (booked.scope, booked.fill.execution_id, id)
    );
    // Other contents under a recorded id, an execution never recorded, more than the order
    // filled and an unknown order are not confirmed.
    assert_eq!(state.association(&execution("exec-1", id, 1)), None);
    assert_eq!(state.association(&execution("exec-2", id, 1)), None);
    assert_eq!(state.association(&execution("exec-1", id_of("b"), 2)), None);

    // Once the horizon has passed it, the order and the retained record confirm it.
    let mut later = execution("exec-3", id, 1);
    later.fill.executed_at = ms(2_000);
    state.fill(&later, ms(2_000), &mut books, &mut out).unwrap();
    assert_eq!(state.ledger().get(&booked.scope, &booked.fill.execution_id), None);
    assert_eq!(state.association(&execution("exec-1", id, 4)), None);
    let before = state.ledger().clone();
    let counted = allocation_counter::measure(|| {
        assert_eq!(state.association(&booked), Some(confirmed));
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(state.ledger(), &before);
    const fn copy<T: Copy>() {}
    copy::<execution_engine::Association>();
    assert!(size_of::<execution_engine::Association>() <= 224);
}
