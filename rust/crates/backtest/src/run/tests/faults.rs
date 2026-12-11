//! Engine replay acceptance over the venue's scripted faults. Each trace runs the recording
//! through the production chain and the simulated venue with one fault, then restarts it from a
//! snapshot taken at every turn end and from genesis, and both must reach the run's state.

use std::time::Duration;

use controls_engine::Reason as HoldReason;
use journal::{Frame, RecordSeq};
use node_runtime::RestoreFrom;
use sim_venue::{Action, Match};

use super::common::*;
use super::*;
use crate::verify::{View, state_of};

/// How a trace left its book, its orders and its holds.
struct Trace {
    cash: String,
    orders: Vec<(&'static str, Status)>,
    /// Why controls still hold something.
    held: Vec<HoldReason>,
    /// What the node refused or reported as failed.
    refused: Vec<Code>,
    /// The time in milliseconds and size of each execution the node was given.
    executions: Vec<(i64, String)>,
}

const FILLED: [(&str, Status); 3] = [
    ("buy", Status::Filled),
    ("rest", Status::Cancelled),
    ("sell", Status::Filled),
];

/// Runs the recording with `script`, requires of a second run the same bytes, and restarts it
/// from genesis and from a snapshot at every turn end.
fn accepted(script: Script) -> Trace {
    let (setup, settings, recording) = (setup(), run_settings(), recording());
    let once = || {
        block_on(run(Backtest {
            recording: &recording,
            node: &setup,
            settings: &settings,
            script: script.clone(),
            strategies: vec![(StrategyTag(1), Trader)],
            detectors: &[],
            journal: store(&setup),
            runtime: runtime(),
            strategy_id: id(),
            build_id: id(),
        }))
        .unwrap()
    };
    let (mut finished, mut again) = (once(), once());
    assert_eq!(finished.not_applied, 0);
    assert_eq!(bytes_of(&mut finished.journal), bytes_of(&mut again.journal));
    block_on(finished.verify(Verify {
        node: &setup,
        strategies: || vec![(StrategyTag(1), Trader)],
        detectors: &[],
        runtime: &runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
    restarts_at_every_turn(&setup, &mut finished);
    traced(&setup, &mut finished.journal)
}

fn restarts_at_every_turn(setup: &NodeSetup, finished: &mut Finished<MemoryStore>) {
    let config = runtime();
    let replay = |view: &mut View<'_, MemoryStore>, from| {
        let (node, _) = block_on(setup.replay(
            view,
            vec![(StrategyTag(1), Trader)],
            &[],
            &runtime(),
            id(),
            id(),
            from,
        ))
        .unwrap();
        state_of(&node, config.stream, config.manifest, config.limits).unwrap()
    };
    for end in turn_ends(&mut finished.journal) {
        let mut view = View {
            journal: &mut finished.journal,
            end: Some(end),
            snapshot: None,
        };
        view.snapshot = Some(replay(&mut view, RestoreFrom::Genesis));
        view.end = None;
        let restored = replay(&mut view, RestoreFrom::LatestSnapshot);
        assert!(restored == finished.state, "restarted at {end:?}");
    }
}

fn turn_ends(journal: &mut MemoryStore) -> Vec<RecordSeq> {
    let mut bytes = vec![0; 1024 * 1024];
    let mut frames = [Frame::default(); 256];
    let page = block_on(journal.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap();
    let ends: Vec<_> = frames.iter().take(page.turns).map(|frame| frame.end).collect();
    assert_eq!(ends.last(), Some(&page.committed_end));
    ends
}

fn traced(setup: &NodeSetup, journal: &mut MemoryStore) -> Trace {
    let mut refused = Vec::new();
    let mut executions = Vec::new();
    for turn in turns_of(journal) {
        if let Input::Venue(VenueFact::Execution(execution)) = &turn.input().payload().0 {
            let size = execution.fill.quantity.to_decimal().normalize().to_string();
            executions.push((turn.input().now().unix_nanos() / 1_000_000, size));
        }
        for output in turn.outputs() {
            if let OutputData::Fact(Fact::Rejected(error)) = output.payload() {
                refused.push(error.code);
            }
        }
    }
    let (node, _) = block_on(setup.replay(
        journal,
        vec![(StrategyTag(1), Trader)],
        &[],
        &runtime(),
        id(),
        id(),
        RestoreFrom::Genesis,
    ))
    .unwrap();
    node.read(|state| {
        let views = state.get().views();
        let book = orders::Scope::new("V1", "A1").unwrap();
        let book = views.portfolio.get().book(&book).unwrap();
        let orders = ["buy", "rest", "sell"]
            .into_iter()
            .filter_map(|name| {
                let id = ClientOrderId::new(name).unwrap();
                let tracked = views.execution.get().order(&id)?;
                Some((name, tracked.order().status()))
            })
            .collect();
        Trace {
            cash: book.cash().first().unwrap().amount().normalize().to_string(),
            orders,
            held: views
                .controls
                .get()
                .holds()
                .map(|hold| hold.key.reason())
                .collect(),
            refused,
            executions,
        }
    })
}

fn on_buy(action: Action) -> Script {
    Script::new().on(Match::Place(1), action)
}

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Two bought at 10.02 and sold at 10.50, with 0.01 of fee for each unit.
#[test]
fn a_run_without_faults_restarts_anywhere() {
    let trace = accepted(Script::new());
    assert_eq!(trace.cash, "1000.92");
    assert_eq!(trace.orders, FILLED);
    assert!(trace.held.is_empty(), "{:?}", trace.held);
    assert_eq!(trace.executions, [(3001, "2".into()), (5001, "2".into())]);
}

#[test]
fn a_rejected_place_leaves_nothing_booked() {
    let trace = accepted(on_buy(Action::Reject(RejectCode::Other)));
    assert_eq!(trace.cash, "1000");
    assert_eq!(
        trace.orders,
        [("buy", Status::Rejected), ("rest", Status::Cancelled)]
    );
    assert!(trace.executions.is_empty());
    // There is nothing to sell.
    assert!(trace.refused.contains(&Code::RiskRefused), "{:?}", trace.refused);
}

#[test]
fn an_unknown_send_that_was_applied_is_settled_by_the_venues_reports() {
    let trace = accepted(on_buy(Action::Unknown { applied: true }));
    assert_eq!(trace.cash, "979.94");
    assert_eq!(trace.orders, [("buy", Status::Filled)]);
    assert!(
        trace.refused.contains(&Code::DeliveryUnknown),
        "{:?}",
        trace.refused
    );
    // The account stays held after the order is known.
    assert!(!trace.held.is_empty());
}

#[test]
fn an_unknown_send_the_venue_cannot_find_stays_unknown() {
    // The venue does not declare that "not found" is final.
    let trace = accepted(on_buy(Action::Unknown { applied: false }));
    assert_eq!(trace.cash, "1000");
    assert_eq!(trace.orders, [("buy", Status::PendingNew)]);
    assert!(!trace.held.is_empty());
}

#[test]
fn a_command_that_arrives_late_is_booked_when_it_does() {
    let trace = accepted(on_buy(Action::Late(millis(1500))));
    // Filled at the ask of 10.01 that stood when it arrived.
    assert_eq!(trace.cash, "979.96");
    assert_eq!(trace.orders, [("buy", Status::Filled)]);
    assert_eq!(trace.executions, [(4501, "2".into())]);
    assert!(!trace.held.is_empty());
}

#[test]
fn delayed_reports_are_booked_when_they_arrive() {
    let trace = accepted(on_buy(Action::Delay(millis(1500))));
    assert_eq!(trace.cash, "1000.92");
    assert_eq!(trace.orders, FILLED);
    assert_eq!(trace.executions, [(4501, "2".into()), (5001, "2".into())]);
}

#[test]
fn a_fill_in_parts_is_booked_once_in_all() {
    let trace = accepted(on_buy(Action::PartialFills(vec![qty(1)])));
    assert_eq!(trace.cash, "1000.92");
    assert_eq!(trace.orders, FILLED);
    assert_eq!(
        trace.executions,
        [(3001, "1".into()), (3001, "1".into()), (5001, "2".into())]
    );
}

#[test]
fn a_repeated_execution_is_not_booked_again() {
    let trace = accepted(on_buy(Action::Duplicate(millis(500))));
    assert_eq!(trace.cash, "1000.92");
    assert_eq!(trace.orders, FILLED);
    assert_eq!(
        trace.executions,
        [(3001, "2".into()), (3501, "2".into()), (5001, "2".into())]
    );
    assert!(trace.held.is_empty(), "{:?}", trace.held);
}

#[test]
fn a_conflicting_execution_holds_the_account_and_is_not_booked() {
    let trace = accepted(on_buy(Action::Conflict(millis(500))));
    assert_eq!(trace.executions, [(3001, "2".into()), (3501, "3".into())]);
    // Only the first of the two: 20.04 paid.
    assert_eq!(trace.cash, "979.94");
    assert!(!trace.held.is_empty());
}

#[test]
fn a_fee_that_waits_for_its_fill_is_booked_with_it() {
    let trace = accepted(on_buy(Action::FeeBeforeFill(millis(500))));
    assert_eq!(trace.cash, "1000.92");
    assert_eq!(trace.orders, FILLED);
    assert_eq!(trace.executions, [(3501, "2".into()), (5001, "2".into())]);
    assert!(trace.held.is_empty(), "{:?}", trace.held);
}

/// The wait is longer than `fee_execution_grace`, so the deadline is armed when each snapshot
/// before it is taken.
#[test]
fn a_fee_that_waits_too_long_keeps_its_deadline_across_restarts() {
    let trace = accepted(on_buy(Action::FeeBeforeFill(millis(1500))));
    assert_eq!(trace.cash, "979.94");
    assert!(trace.held.contains(&HoldReason::FeeOverdue), "{:?}", trace.held);
}

#[test]
fn a_fill_lost_with_the_session_is_not_booked() {
    let trace = accepted(on_buy(Action::Disconnect(millis(1500))));
    assert!(trace.executions.is_empty());
    assert_eq!(trace.cash, "1000");
    assert_eq!(trace.orders.first(), Some(&("buy", Status::PendingNew)));
    // The loss halts the run: nothing is placed after it, and the reconnect releases nothing.
    assert_eq!(trace.orders.len(), 1);
    assert!(trace.held.contains(&HoldReason::SessionLost), "{:?}", trace.held);
}

#[test]
fn a_cancel_that_loses_to_a_fill_books_the_fill() {
    // The third command is the cancel of the resting order.
    let trace = accepted(Script::new().on(Match::Command(3), Action::CancelRace));
    // 1000.92 less one more bought at its limit of 9, with its fee.
    assert_eq!(trace.cash, "991.91");
    assert_eq!(
        trace.orders,
        [
            ("buy", Status::Filled),
            ("rest", Status::Filled),
            ("sell", Status::Filled),
        ]
    );
}

fn qty(n: i64) -> Quantity {
    Quantity::from_decimal(Decimal::from(n)).unwrap()
}

/// Buys two at the ask on a bid of 10.00, leaves one order to buy far below the market on 9.99,
/// and on 10.50 cancels that one and sells two at the bid.
struct Trader;

impl Strategy for Trader {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Called<'_>,
        _: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let Value::Quote(quote) = admitted.observation.value else {
            return Ok(());
        };
        let (Some((bid, _)), Some((ask, _))) = (quote.bid, quote.ask) else {
            return Ok(());
        };
        let (id, side, size, limit) = if bid == price("10") {
            ("buy", OrderSide::Buy, 2, ask)
        } else if bid == price("9.99") {
            ("rest", OrderSide::Buy, 1, price("9"))
        } else if bid == price("10.5") {
            out.cancel(ClientOrderId::new("rest").unwrap())?;
            ("sell", OrderSide::Sell, 2, bid)
        } else {
            return Ok(());
        };
        out.place(Proposal {
            client_order_id: ClientOrderId::new(id).unwrap(),
            account: orders::Scope::new("V1", "A1").unwrap(),
            instrument: InstrumentId::new("ACME").unwrap(),
            side,
            quantity: qty(size),
            limit,
            phase: PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            deadline: at(8 * SECOND),
        })?;
        Ok(())
    }
}
