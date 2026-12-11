//! The stale data hold through the commit runner: the journal holds the hold and its release by
//! condition, and a restart replays them, from genesis and from a snapshot at every turn end, to
//! the same state.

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

use chain::common::{self, instrument};
use chain::{Setup, data};
use controls_engine::{DecisionCode, Reason as HoldReason};
use harness::{BUY_NOW, FEED, Process, filled, filled_of};
use market_data::{Header, Quote};
use node::{CommandData, Engine, Fact, Input, MarketData, OperatorCommand, OutputData, Reason, Scope};
use node_runtime::RestoreFrom;
use risk_engine::RiskScope;

type Outputs = Vec<OutputData<CommandData>>;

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

fn activated(setup: Setup, snapshot_after: Option<usize>) -> Process {
    let mut process = Process::new(setup);
    process.snapshot_after = snapshot_after;
    process.activate();
    process
}

/// Quotes of ACME that age out after 300 ms, in the calendar that closes from 3000 to 6000.
fn short_lived() -> Setup {
    Setup {
        sessions: true,
        quote_max_age_ms: Some(300),
        ..Setup::default()
    }
}

/// Let what is due by `at` run.
fn reach(process: &mut Process, at: i64) -> Outputs {
    process.clock.0.set(at);
    process.drain()
}

/// The changes to the findings' holds of one instrument that `outputs` journalled: the name of
/// the hold, and whether it was placed or released. A broken limit's holds are left out.
fn hold_changes(outputs: &Outputs) -> Vec<(Reason, bool)> {
    outputs
        .iter()
        .filter_map(|output| {
            if let OutputData::Fact(Fact::Hold(change)) = output
                && matches!(change.hold.scope, Scope::Instrument(_))
                && matches!(change.hold.reason, Reason::Finding { .. })
            {
                return Some((change.hold.reason, change.placed));
            }
            None
        })
        .collect()
}

/// The name of the one hold `outputs` placed.
fn placed(outputs: &Outputs) -> Reason {
    let [(reason, true)] = hold_changes(outputs)[..] else {
        panic!("one hold is placed: {outputs:?}")
    };
    reason
}

fn decided(outputs: &Outputs, code: DecisionCode) -> bool {
    outputs.iter().any(
        |output| matches!(output, OutputData::Fact(Fact::Evidence(evidence)) if evidence.decision == code),
    )
}

#[test]
fn a_stale_hold_and_its_releases_are_journalled_and_replayed() {
    restarts_alike(|snapshot_after| {
        let mut process = activated(short_lived(), snapshot_after);
        let data = placed(&reach(&mut process, 400));

        let quoted = process.quote(500, "10");
        assert_eq!(hold_changes(&quoted), [(data, false)]);
        assert!(decided(&quoted, DecisionCode::HoldReleased), "{quoted:?}");

        assert_eq!(placed(&reach(&mut process, 800)), data);
        let closing = reach(&mut process, 3_000);
        assert_eq!(hold_changes(&closing), [(data, false)]);
        assert!(process.holds().is_empty(), "{:?}", process.holds());
        process
    });
}

#[test]
fn an_observation_at_the_reading_of_the_hold_releases_nothing() {
    restarts_alike(|snapshot_after| {
        let mut process = activated(short_lived(), snapshot_after);
        let data = placed(&reach(&mut process, 400));

        let tied = process.quote(400, "10");
        assert!(hold_changes(&tied).is_empty(), "{tied:?}");
        assert_eq!(process.holds().len(), 1);

        let next = process.quote(401, "10");
        assert_eq!(hold_changes(&next), [(data, false)]);
        assert!(process.holds().is_empty(), "{:?}", process.holds());
        process
    });
}

/// A quote of OTHER, whose quotes age out after 300 ms.
fn other_quote(process: &mut Process, sequence: u64, at: i64, bid: &str) -> Outputs {
    let nanos = at * 1_000_000;
    let header = Header::new(instrument("OTHER"), FEED, data::at(nanos), data::at(nanos));
    let quote = Quote::new(header, data::level(bid), data::level("10"));
    let observation = data::record(data_engine::Value::Quote(quote), 7, sequence);
    process.step(at, Input::Market(MarketData::Observation(observation)))
}

/// The names of the two holds of OTHER.
#[derive(Clone, Copy)]
struct Names {
    data: Reason,
    risk: Reason,
}

/// OTHER is held and its quote has aged out: the data hold stands, and judging an order halts it
/// a second time, for risk cannot value it.
fn both_halts(snapshot_after: Option<usize>) -> (Process, Names) {
    let setup = Setup {
        sessions: true,
        second: true,
        ..Setup::default()
    };
    let mut process = activated(setup, snapshot_after);
    other_quote(&mut process, 2, 150, "10");
    process.quote(200, BUY_NOW);
    process.step(201, filled("a", "exec-1", 201));
    other_quote(&mut process, 3, 210, BUY_NOW);
    process.step(211, filled_of("OTHER", "b", "exec-2", 211));
    let data = placed(&reach(&mut process, 600));
    let risk = placed(&process.quote(600, BUY_NOW));
    assert_ne!(data, risk);
    (process, Names { data, risk })
}

fn release(process: &mut Process, reason: Reason, at: i64, id: &str) -> Outputs {
    let command = OperatorCommand::ReleaseHold {
        source: Engine::Controls,
        scope: Scope::Instrument(instrument("OTHER")),
        reason,
    };
    process.step(at, Process::operator(command, id))
}

fn holds_on_other(process: &Process) -> usize {
    let scope = RiskScope::Instrument(instrument("OTHER"));
    process.runner.node().read(|state| {
        let controls = state.get().views().controls;
        let found = controls
            .get()
            .holds()
            .filter(|hold| hold.key.scope() == scope && matches!(hold.key.reason(), HoldReason::Finding(_)));
        found.count()
    })
}

#[test]
fn the_data_hold_ends_by_its_condition_while_risks_halt_stays() {
    restarts_alike(|snapshot_after| {
        let (mut process, names) = both_halts(snapshot_after);
        assert_eq!(holds_on_other(&process), 2);

        let quoted = other_quote(&mut process, 4, 700, "10");
        assert_eq!(hold_changes(&quoted), [(names.data, false)]);
        assert_eq!(holds_on_other(&process), 1);

        let released = release(&mut process, names.risk, 710, "release-risk");
        assert_eq!(hold_changes(&released), [(names.risk, false)]);
        assert_eq!(holds_on_other(&process), 0);
        process
    });
}

#[test]
fn releasing_risks_halt_leaves_the_data_hold_while_the_data_is_stale() {
    restarts_alike(|snapshot_after| {
        let (mut process, names) = both_halts(snapshot_after);
        let released = release(&mut process, names.risk, 610, "release-risk");
        assert_eq!(hold_changes(&released), [(names.risk, false)]);
        assert_eq!(holds_on_other(&process), 1);

        // The data hold ends by its condition alone.
        let refused = release(&mut process, names.data, 620, "release-data");
        assert!(hold_changes(&refused).is_empty(), "{refused:?}");
        assert_eq!(holds_on_other(&process), 1);

        let quoted = other_quote(&mut process, 4, 700, "10");
        assert_eq!(hold_changes(&quoted), [(names.data, false)]);
        assert_eq!(holds_on_other(&process), 0);
        process
    });
}
