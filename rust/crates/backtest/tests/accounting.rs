//! Runs over recordings with the accounting files: positions adopted at the start, cash movements
//! taken at their times, and what the report and a replay make of them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

use std::path::Path;

use backtest::{
    AccountingRefused, AccountingSettings, Backtest, DriverError, Finished, NodeSetup, RunSettings, Verify,
    read_recording, report, run,
};
use contracts::{ClientOrderId, OrderSide};
use data_engine::Value;
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, StrategyTag};
use journal::MemoryStore;
use money::Quantity;
use node::{AccountingInput, Fact, Input, OutputData};
use node_runtime::RestoreFrom;
use rust_decimal::Decimal;
use serde_json::json;
use sim_venue::Script;
use strategy_engine::{Context as Called, Emitter, Event, Proposal, Strategy, StrategyFault};

#[allow(dead_code, reason = "the setup is shared with tests that use more of it")]
mod common;

use common::*;

/// The source the run takes the recording's accounting files under.
const ACCOUNTING: u16 = 9;

/// Buys one at the ask when the bid is 10.00 and sells one at the bid when it is 10.50.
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
        let (id, side, limit) = match bid.to_decimal().to_string().as_str() {
            "10.00" | "10" => ("buy", OrderSide::Buy, ask),
            "10.50" | "10.5" => ("sell", OrderSide::Sell, bid),
            _ => return Ok(()),
        };
        out.place(Proposal {
            client_order_id: ClientOrderId::new(id).unwrap(),
            account: orders::Scope::new("V1", "A1").unwrap(),
            instrument: InstrumentId::new("ACME").unwrap(),
            side,
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            limit,
            phase: PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            deadline: clock::Timestamp::from_unix_nanos(8 * SECOND),
        })?;
        Ok(())
    }
}

/// `setup` with the book binding the accounting source for adoptions and the cash it takes.
fn bound(mut setup: NodeSetup) -> NodeSetup {
    setup.settings.portfolio["books"][0]["accounting_sources"] = json!([
        {"source": 8, "kinds": ["fee"]},
        {"source": ACCOUNTING, "kinds": ["adoption", "deposit", "dividend"]}
    ]);
    setup
}

fn settings(instruments: &[&str]) -> RunSettings {
    let mut settings = run_settings();
    settings.instruments = instruments.iter().map(|name| (*name).to_owned()).collect();
    settings.accounting = Some(AccountingSettings {
        source: ACCOUNTING,
        max_rows: 16,
    });
    settings
}

fn try_run(
    fixture: &str,
    setup: &NodeSetup,
    settings: &RunSettings,
) -> Result<Finished<MemoryStore>, DriverError> {
    let recording = read_recording(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture),
    )
    .unwrap();
    block_on(run(Backtest {
        recording: &recording,
        node: setup,
        settings,
        script: Script::new(),
        strategies: vec![(StrategyTag(1), Trader)],
        detectors: &[],
        journal: store(setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
}

fn summary(finished: &mut Finished<MemoryStore>) -> serde_json::Value {
    let made = block_on(report(&mut finished.journal, runtime().limits)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    made.write(directory.path()).unwrap();
    serde_json::from_str(&std::fs::read_to_string(directory.path().join("summary.json")).unwrap()).unwrap()
}

/// Each accounting input of the journal, in order, with the time of its turn and what it was.
fn accounting_inputs(journal: &mut MemoryStore) -> Vec<(i64, &'static str)> {
    turns_of(journal)
        .iter()
        .filter_map(|turn| match &turn.input().payload().0 {
            Input::Accounting(AccountingInput::Adoption(_)) => {
                Some((turn.input().now().unix_nanos(), "adoption"))
            }
            Input::Accounting(AccountingInput::Movement(_)) => {
                Some((turn.input().now().unix_nanos(), "movement"))
            }
            _ => None,
        })
        .collect()
}

/// An adoption of three units (2 at 9.50 and 1 at 9.80), taken at 2 s, with the first quote, and
/// a deposit of 100 at 1.5 s, before it, and a dividend of 4.50 at 3 s, the instant of the quote that the strategy buys on.
/// One is bought at the ask of 10.02 and sold at the bid of 10.50, each with a fee of 0.01:
/// 1000 + 100 + 4.50 - 10.02 - 0.01 + 10.50 - 0.01 = 1104.96. The unit sold is the oldest lot,
/// so the profit realized is 10.50 - 9.50 = 1.00, and 3 units are held at the end.
#[test]
fn a_run_adopts_a_position_takes_cash_at_its_times_and_trades() {
    let setup = bound(setup());
    let mut finished = try_run("accounting", &setup, &settings(&["ACME"])).unwrap();
    assert_eq!(finished.not_applied, 0);

    // The adoption is taken once the node could be released, before its start-up hold is;
    // the dividend is in the book before the quote of its instant.
    assert_eq!(
        accounting_inputs(&mut finished.journal),
        [
            (3 * SECOND / 2, "movement"),
            (2 * SECOND, "adoption"),
            (3 * SECOND, "movement")
        ]
    );
    let turns = turns_of(&mut finished.journal);
    let at_three: Vec<_> = turns
        .iter()
        .filter(|turn| turn.input().now().unix_nanos() == 3 * SECOND)
        .map(|turn| matches!(turn.input().payload().0, Input::Accounting(_)))
        .collect();
    assert_eq!(&at_three[..2], [true, false]);
    assert!(turns.iter().any(|turn| {
        turn.outputs()
            .iter()
            .any(|record| matches!(record.payload(), OutputData::Fact(Fact::Adoption(_))))
    }));

    let report = summary(&mut finished);
    let usd = &report["currencies"][0];
    assert_eq!(usd["opening_cash"], "1000");
    assert_eq!(usd["ending_cash"], "1104.96");
    assert_eq!(usd["realized_profit"], "1");
    assert_eq!(usd["filled_quantity"], json!({"buy": "1", "sell": "1"}));
    assert_eq!(report["orders"], json!({"filled": 2}));
    assert_eq!(report["refusals"], json!({}));

    // Replayed from its own journal, the run ends in the same book.
    block_on(finished.verify(Verify {
        node: &setup,
        strategies: || vec![(StrategyTag(1), Trader)],
        detectors: &[],
        runtime: &runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
    let (node, _) = block_on(setup.replay(
        &mut finished.journal,
        vec![(StrategyTag(1), Trader)],
        &[],
        &runtime(),
        id(),
        id(),
        RestoreFrom::Genesis,
    ))
    .unwrap();
    let scope = orders::Scope::new("V1", "A1").unwrap();
    let (cash, held) = node.read(|state| {
        let views = state.get().views();
        let portfolio = views.portfolio.get();
        let book = portfolio.book(&scope).unwrap();
        let acme = InstrumentId::new("ACME").unwrap();
        (book.cash()[0].amount(), book.position(&acme).unwrap().quantity())
    });
    assert_eq!(cash, Decimal::from_str_exact("1104.96").unwrap());
    assert_eq!(held, Decimal::from(3));
}

#[test]
fn a_repeat_of_the_run_writes_the_same_bytes() {
    let setup = bound(setup());
    let mut first = try_run("accounting", &setup, &settings(&["ACME"])).unwrap();
    let mut second = try_run("accounting", &setup, &settings(&["ACME"])).unwrap();
    assert_eq!(bytes_of(&mut first.journal), bytes_of(&mut second.journal));
    assert_eq!(first.state, second.state);
}

#[test]
fn a_movement_dated_before_the_start_refuses_the_run_before_its_first_turn() {
    let setup = bound(setup());
    let refused = try_run("accounting_early", &setup, &settings(&["ACME"]))
        .err()
        .unwrap();
    assert!(
        matches!(&refused, DriverError::Accounting(AccountingRefused::BeforeStart { id }) if id == "dep-0"),
        "{refused:?}"
    );
}

#[test]
fn accounting_files_with_no_accounting_settings_refuse_the_run() {
    let setup = bound(setup());
    let mut without = settings(&["ACME"]);
    without.accounting = None;
    let refused = try_run("accounting", &setup, &without).err().unwrap();
    assert!(matches!(
        refused,
        DriverError::Accounting(AccountingRefused::NoSettings)
    ));
}

#[test]
fn a_book_that_does_not_bind_the_source_refuses_the_adoptions() {
    let refused = try_run("accounting", &setup(), &settings(&["ACME"]))
        .err()
        .unwrap();
    assert!(matches!(
        refused,
        DriverError::Accounting(AccountingRefused::Adoptions(_))
    ));
}

#[test]
fn a_recording_without_the_files_runs_as_it_did_with_or_without_the_settings() {
    let setup = bound(setup());
    let mut with = try_run("run", &setup, &settings(&["ACME"])).unwrap();
    let mut without = try_run("run", &setup, &run_settings()).unwrap();
    assert_eq!(bytes_of(&mut with.journal), bytes_of(&mut without.journal));
}

/// ZETA is adopted and ACME is bought and sold, so that one position is open at the end and two
/// instruments were booked: the summary names the position.
#[test]
fn an_adopted_instrument_counts_as_booked_in_the_summary() {
    let setup = bound(pair_setup("USD"));
    let mut finished = try_run("accounting_pair", &setup, &settings(&["ACME", "ZETA"])).unwrap();
    assert_eq!(finished.not_applied, 0);
    let report = summary(&mut finished);
    let positions = &report["currencies"][0]["positions"];
    assert_eq!(positions.as_array().unwrap().len(), 1, "{positions}");
    assert_eq!(positions[0]["instrument"], "ZETA");
    assert_eq!(positions[0]["quantity"], "2");
}
