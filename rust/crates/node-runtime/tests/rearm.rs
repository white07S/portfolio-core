//! Rearmed timers through the commit runner: the journal holds the failed turn and the rearm, and
//! a restart replays it, from genesis and from a snapshot at every turn end, to the same state.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../node/tests/chain/mod.rs"]
mod chain;
mod harness;

use chain::common::{self, account};
use chain::{Setup, data, ms};
use harness::{BUY_NOW, Failing, Faults, Process};
use node::{Code, CommandData, Engine, Fact, Input, OutputData, Reason, VenueFact};
use node_runtime::RestoreFrom;
use orders::OrderEvent;
use timers::TimerFired;

type Outputs = Vec<OutputData<CommandData>>;

fn rearmed(outputs: &Outputs) -> Vec<TimerFired> {
    outputs
        .iter()
        .filter_map(|output| {
            if let OutputData::Fact(Fact::TimerRearmed(armed)) = output {
                return Some(*armed);
            }
            None
        })
        .collect()
}

fn asks_for(outputs: &Outputs, engine: Engine, code: Code) -> bool {
    outputs.iter().any(|output| {
        matches!(output, OutputData::HoldRequest(request)
            if request.source == engine && request.reason == Reason::Fault(code))
    })
}

/// Let what is due by `at` run.
fn reach(process: &mut Process, at: i64) -> Outputs {
    process.clock.0.set(at);
    process.drain()
}

/// Reconcile both accounts at `at`; the one timer that is armed again.
fn rearm(process: &mut Process, ids: [&str; 2], at: i64) -> TimerFired {
    let before = process.runner.release_mut().inner_mut().0.len();
    process.report(account(), ids[0], at);
    process.report(orders::Scope::new("V1", "A2").unwrap(), ids[1], at + 1);
    let outputs = process.runner.release_mut().inner_mut().0[before..].to_vec();
    let [armed] = rearmed(&outputs)[..] else {
        panic!("one timer is armed again: {outputs:?}")
    };
    armed
}

/// Run `scenario` with a snapshot after each of its turns, and require a restart from that
/// snapshot and one from genesis to reach the live state.
fn restarts_alike(scenario: impl Fn(Option<usize>) -> Process) {
    let live = scenario(None);
    let (turns, expected) = (live.turns, live.document());
    assert!(live.restart(RestoreFrom::Genesis).document() == expected);
    for end in 1..=turns {
        let restarted = scenario(Some(end)).restart(RestoreFrom::LatestSnapshot);
        assert!(restarted.document() == expected, "snapshot after turn {end}");
    }
}

fn activated(setup: Setup, faults: Faults, snapshot_after: Option<usize>) -> Process {
    let mut process = Process::with_faults(setup, faults);
    process.snapshot_after = snapshot_after;
    process.activate();
    process
}

/// The coverage timer's turn fails, a reconciliation arms it again, that turn fails too, and a
/// second reconciliation arms it once more: the snapshots in between hold it suspended or armed
/// after the end of the coverage.
#[test]
fn a_rearmed_coverage_timer_restores_and_asks_for_the_calendar_halt() {
    let setup = Setup {
        coverage_end_ms: Some(10_000),
        ..Setup::default()
    };
    restarts_alike(|snapshot_after| {
        let faults = &[(10_000, Failing::Hold), (10_200, Failing::Hold)];
        let mut process = activated(setup, faults, snapshot_after);
        reach(&mut process, 10_000);
        assert_eq!(process.failed, 1);
        let first = rearm(&mut process, ["report-3", "report-4"], 10_100);
        reach(&mut process, 10_200);
        assert_eq!(process.failed, 2);
        let second = rearm(&mut process, ["report-5", "report-6"], 10_300);
        assert_eq!(second.timer_id, first.timer_id);
        let outputs = reach(&mut process, 10_400);
        assert!(
            asks_for(&outputs, Engine::Kernel, Code::CalendarUnavailable),
            "{outputs:?}"
        );
        // The coverage fault replaces the failure's code in the same reserved slot.
        assert!(outputs.iter().any(|output| {
            matches!(output, OutputData::Notice(notice)
                if notice.code == Code::HoldPlaced
                    && notice.hold_reason == Some(Reason::Fault(Code::CalendarUnavailable)))
        }));
        process
    });
}

#[test]
fn a_rearmed_data_timer_replays_from_the_journal() {
    let setup = Setup {
        quote_max_age_ms: Some(1_000),
        ..Setup::default()
    };
    restarts_alike(|snapshot_after| {
        let mut process = activated(setup, &[(1_100, Failing::Data)], snapshot_after);
        reach(&mut process, 1_100);
        assert_eq!(process.failed, 1);
        rearm(&mut process, ["report-3", "report-4"], 1_200);
        let outputs = reach(&mut process, 1_300);
        // No quote came while the timer was suspended, so the firing finds it stale.
        assert!(asks_for(&outputs, Engine::Data, Code::StaleData), "{outputs:?}");
        process
    });
}

#[test]
fn a_rearmed_approval_timer_replays_from_the_journal() {
    let setup = Setup {
        each_order: true,
        ..Setup::default()
    };
    restarts_alike(|snapshot_after| {
        let mut process = activated(setup, &[(APPROVAL_DUE, Failing::Controls)], snapshot_after);
        let asked = process.quote(200, BUY_NOW);
        let due = asked.iter().find_map(|output| {
            if let OutputData::Fact(Fact::Approval(approval)) = output {
                return Some(approval.expires_at);
            }
            None
        });
        assert_eq!(due, Some(ms(APPROVAL_DUE)));
        // The notifications of the quote run on time.
        reach(&mut process, 201);
        reach(&mut process, APPROVAL_DUE);
        assert_eq!(process.failed, 1);
        rearm(&mut process, ["report-3", "report-4"], APPROVAL_DUE + 100);
        let outputs = reach(&mut process, APPROVAL_DUE + 200);
        assert!(
            outputs
                .iter()
                .any(|output| matches!(output, OutputData::Fact(Fact::Approval(_)))),
            "{outputs:?}"
        );
        process
    });
}

const APPROVAL_DUE: i64 = 1_200;

#[test]
fn a_rearmed_notification_timer_replays_from_the_journal() {
    restarts_alike(|snapshot_after| {
        let mut process = activated(Setup::default(), &[(301, Failing::Strategy)], snapshot_after);
        assert_eq!(harness::commands(&process.quote(200, BUY_NOW)), 1);
        let cancelled = VenueFact::Order {
            scope: account(),
            client_order_id: contracts::ClientOrderId::new("a").unwrap(),
            event: OrderEvent::Cancelled,
        };
        process.step(300, Input::Venue(cancelled));
        reach(&mut process, 301);
        assert_eq!(process.failed, 1);
        rearm(&mut process, ["report-3", "report-4"], 310);
        reach(&mut process, 320);
        process
    });
}
