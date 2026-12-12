//! Runs over made-up recordings: the journal replayed from its own manifest, and the order of
//! inputs that share a time.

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
    Backtest, DriverError, Finished, NodeSetup, ReplayRefused, Report, ReportError, RunManifest, RunSettings,
    Verify, VerifyError, read_recording, report, run,
};
use contracts::{ClientOrderId, OrderSide};
use data_engine::Value;
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, StrategyTag};
use journal::{Codec, Journal, MemoryStore, Snapshots};
use money::Quantity;
use node::{Code, Input, LifecycleInput, MarketData, OperatorCommand, VenueFact};
use node_runtime::{RestoreFailure, RestoreFrom};
use orders::Status as OrderStatus;
use rust_decimal::Decimal;
use serde_json::json;
use sim_venue::{Action, Match, Script};
use strategy_engine::{Context as Called, Emitter, Event, Proposal, Strategy, StrategyFault};

mod common;

use common::*;

/// Buys one at the ask when the bid is 10.00, and arms a timer for 4 s; leaves an order far below the market when it is
/// 9.99 and sells one at the bid when it is 10.50.
struct Scripted;

impl Strategy for Scripted {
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
            "9.99" => ("rest", OrderSide::Buy, price("9")),
            "10.50" | "10.5" => ("sell", OrderSide::Sell, bid),
            _ => return Ok(()),
        };
        if id == "buy" {
            out.schedule_timer(0, clock::Timestamp::from_unix_nanos(4 * SECOND))?;
        }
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

fn written(setup: &NodeSetup, journal: MemoryStore) -> Result<Finished<MemoryStore>, DriverError> {
    written_from("run", &run_settings(), setup, journal)
}

fn written_from(
    fixture: &str,
    settings: &RunSettings,
    setup: &NodeSetup,
    journal: MemoryStore,
) -> Result<Finished<MemoryStore>, DriverError> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    let recording = read_recording(&directory).unwrap();
    block_on(run(Backtest {
        recording: &recording,
        node: setup,
        settings,
        script: Script::new(),
        strategies: vec![(StrategyTag(1), Scripted)],
        detectors: &[],
        journal,
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
}

/// The setup the journal itself records, read back from its encoded manifest.
fn read_back(journal: &mut MemoryStore) -> NodeSetup {
    let mut stored = vec![0; runtime().limits.manifest_bytes()];
    let len = block_on(journal.manifest(&mut stored)).unwrap();
    let recorded: RunManifest = Codec::new(runtime().limits)
        .decode_manifest(stored.get(..len).unwrap())
        .unwrap();
    NodeSetup::from_manifest(&recorded)
}

/// How the run left its book and its orders.
#[derive(Debug, PartialEq)]
struct Ended {
    cash: Decimal,
    orders: Vec<(String, OrderStatus)>,
}

/// Replays the whole journal on a node of `setup`.
fn replayed(setup: &NodeSetup, journal: &mut MemoryStore) -> Result<Ended, ReplayRefused> {
    let (node, _) = block_on(setup.replay(
        journal,
        vec![(StrategyTag(1), Scripted)],
        &[],
        &runtime(),
        id(),
        id(),
        RestoreFrom::Genesis,
    ))?;
    let scope = orders::Scope::new("V1", "A1").unwrap();
    Ok(node.read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&scope).unwrap();
        let mut orders: Vec<_> = views
            .execution
            .get()
            .orders()
            .map(|tracked| {
                let order = tracked.order();
                (order.client_order_id().as_str().to_owned(), order.status())
            })
            .collect();
        orders.sort_by(|(left, _), (right, _)| left.cmp(right));
        Ended {
            cash: book.cash().first().unwrap().amount(),
            orders,
        }
    }))
}

#[test]
fn a_run_trades_the_recording_and_its_journal_replays_from_its_manifest() {
    let setup = setup();
    let finished = written(&setup, store(&setup)).unwrap();
    assert_eq!(finished.not_applied, 0);
    let mut journal = finished.journal;
    let recorded = read_back(&mut journal);
    assert_eq!(recorded, setup);
    // Bought at the ask of 10.02, sold at the bid of 10.50, 0.01 for each unit.
    // The order far below the market is cancelled at its deadline, after the last event.
    let ended = replayed(&recorded, &mut journal).unwrap();
    assert_eq!(
        ended,
        Ended {
            cash: Decimal::from_str_exact("1000.46").unwrap(),
            orders: vec![
                ("buy".to_owned(), OrderStatus::Filled),
                ("rest".to_owned(), OrderStatus::Cancelled),
                ("sell".to_owned(), OrderStatus::Filled),
            ],
        }
    );
}

#[test]
fn adjusted_bars_are_journaled_and_replayed_but_cannot_fill_an_order() {
    let mut setup = setup();
    setup.calendar.bar_schedules.push(backtest::BarScheduleSettings {
        id: 1,
        session: 1,
        bars: vec![backtest::Span {
            start: 4_500_000_000,
            end: 5 * SECOND,
        }],
    });
    let data = &mut setup.settings.data;
    data["capacity"]["streams"] = json!(2);
    data["streams"].as_array_mut().unwrap().push(json!({
        "source": 2, "instrument": "ACME", "revision": 1, "kind": "bar", "bar_interval": 1,
        "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
        "bar_schedule": 1, "bar_grace": SECOND, "bar_price_step": "0.001",
        "bounds": {"min_price": "1", "max_price": "1000", "max_quantity": "1000"}
    }));
    let run_adjusted = |setup: &NodeSetup| written_from("adjusted", &run_settings(), setup, store(setup));
    let mut finished = run_adjusted(&setup).unwrap();
    assert_eq!(finished.not_applied, 0);
    let recorded = read_back(&mut finished.journal);
    assert_eq!(recorded, setup);
    verified(&recorded, &mut finished).unwrap();
    let turns = turns_of(&mut finished.journal);
    assert!(turns.iter().flat_map(|turn| turn.outputs()).any(|record| {
        matches!(record.payload(), node::OutputData::Fact(node::Fact::Data(node::DataFact::Admitted(a)))
            if matches!(a.observation.value, Value::Bar(bar, _) if bar.close == price("9.005")))
    }));
    // The low crossed the resting buy at 9.00 after it was placed.
    let ended = replayed(&recorded, &mut finished.journal).unwrap();
    assert_eq!(ended.orders, [("rest".to_owned(), OrderStatus::Cancelled)]);

    for different in [json!("0.005"), json!(null)] {
        setup.settings.data["streams"][1]["bar_price_step"] = different;
        assert!(matches!(
            run_adjusted(&setup),
            Err(DriverError::Recording(backtest::Unfit::BarPriceStep { event: 2 }))
        ));
    }
}

#[test]
fn a_replay_composed_with_other_settings_does_not_start() {
    let setup = setup();
    let mut journal = written(&setup, store(&setup)).unwrap().journal;

    let mut audited = setup.clone();
    audited.settings.audit_monitor = Some(9);
    let mut resending = setup.clone();
    resending.settings.execution["venues"][0]["behaviour"]["duplicate_send"] = json!("idempotent");
    for other in [audited, resending] {
        let refused = replayed(&other, &mut journal).unwrap_err();
        assert!(
            matches!(refused, ReplayRefused::Restore(RestoreFailure::Setup(_))),
            "{refused}"
        );
    }
}

#[test]
fn a_journal_of_another_setup_is_not_written() {
    let setup = setup();
    let mut other = setup.clone();
    other.settings.audit_monitor = Some(9);
    let refused = written(&setup, store(&other)).unwrap_err();
    assert!(matches!(refused, DriverError::Manifest), "{refused}");
}

/// What each turn at `time` took in, in the journal's order.
fn inputs_at(journal: &mut MemoryStore, time: i64) -> Vec<String> {
    let mut inputs = Vec::new();
    for turn in turns_of(journal) {
        if turn.input().now().unix_nanos() != time {
            continue;
        }
        inputs.push(match &turn.input().payload().0 {
            Input::Timer(_) => "timer".to_owned(),
            Input::Venue(VenueFact::CommandDelivery { .. }) => "send outcome".to_owned(),
            Input::Venue(VenueFact::Order { .. }) => "order report".to_owned(),
            Input::Venue(VenueFact::Execution(_)) => "execution".to_owned(),
            Input::Venue(VenueFact::ReconciliationRow { .. }) => "report row".to_owned(),
            Input::Venue(VenueFact::ReconciliationEnd { .. }) => "report end".to_owned(),
            Input::Operator(operator) => match operator.command {
                OperatorCommand::ReleaseHold { .. } => "release".to_owned(),
                _ => "reconcile".to_owned(),
            },
            Input::Accounting(_) => "fee".to_owned(),
            Input::Market(MarketData::Observation(observation)) => match observation.value {
                Value::Quote(quote) => format!("quote {:.2}", quote.bid.unwrap().0.to_decimal()),
                _ => "other data".to_owned(),
            },
            other => format!("{other:?}"),
        });
    }
    inputs
}

#[test]
fn at_one_time_timers_go_first_then_the_venue_then_data_in_recorded_order() {
    let setup = setup();
    // With a second of latency, what the venue does with the order sent at 3 s arrives at 4 s,
    // when the strategy's timer is due and two quotes were recorded.
    let mut settings = run_settings();
    settings.latency = SECOND as u64;
    let mut journal = written_from("tie", &settings, &setup, store(&setup))
        .unwrap()
        .journal;
    // The report asked for at 2 s arrives at 3 s, and the hold is released after its end,
    // ahead of the quote of that time.
    assert_eq!(
        inputs_at(&mut journal, 3 * SECOND),
        [
            "report row",
            "report end",
            "release",
            "quote 10.00",
            "send outcome"
        ]
    );
    assert_eq!(
        inputs_at(&mut journal, 4 * SECOND),
        [
            "timer",
            "order report",
            "execution",
            "fee",
            "quote 10.10",
            "quote 10.11",
        ]
    );
}

/// A journal's turns, one document on each line, as the files in `tests/golden` hold them.
fn lines_of(journal: &mut MemoryStore) -> String {
    let (_, turns, lengths) = bytes_of(journal);
    let mut rest = turns.as_slice();
    let mut lines = String::new();
    for len in lengths {
        let (document, tail) = rest.split_at(len);
        rest = tail;
        lines.push_str(std::str::from_utf8(document).unwrap());
        lines.push('\n');
    }
    lines
}

/// The self-check of a run, with the strategy the run had.
fn verified(setup: &NodeSetup, finished: &mut Finished<MemoryStore>) -> Result<(), VerifyError> {
    block_on(finished.verify(Verify {
        node: setup,
        strategies: || vec![(StrategyTag(1), Scripted)],
        detectors: &[],
        runtime: &runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
}

#[test]
fn a_written_journal_verifies_from_genesis_and_from_a_snapshot() {
    let setup = setup();
    let mut finished = written(&setup, store(&setup)).unwrap();
    let before = bytes_of(&mut finished.journal);
    verified(&setup, &mut finished).unwrap();
    assert_eq!(bytes_of(&mut finished.journal), before);
    let mut snapshot = vec![0; runtime().limits.snapshot_bytes()];
    let stored = block_on(finished.journal.latest_snapshot(&mut snapshot)).unwrap();
    assert_eq!(stored, None);
}

#[test]
fn a_repeat_of_a_run_writes_the_same_bytes() {
    let setup = setup();
    let mut first = written(&setup, store(&setup)).unwrap();
    let mut second = written(&setup, store(&setup)).unwrap();
    assert_eq!(bytes_of(&mut first.journal), bytes_of(&mut second.journal));
    assert_eq!(first.state, second.state);
}

#[test]
fn a_journal_that_ends_elsewhere_than_the_run_does_not_verify() {
    let setup = setup();
    let mut finished = written(&setup, store(&setup)).unwrap();
    // The same setup, so the same manifest, over another recording.
    let other = written_from("tie", &run_settings(), &setup, store(&setup)).unwrap();
    finished.journal = other.journal;
    let refused = verified(&setup, &mut finished).unwrap_err();
    assert!(
        matches!(
            refused,
            VerifyError::State {
                from: RestoreFrom::Genesis
            }
        ),
        "{refused}"
    );
}

/// The files in `tests/golden` were written by the driver as it was before its dispatch was
/// guarded. Nothing is held in these runs, so the guard must leave their journals as they were.
/// A change meant to alter what a run records writes the files again.
#[test]
fn a_run_with_nothing_held_writes_the_journal_it_wrote_before_the_guard() {
    let setup = setup();
    let mut tied = run_settings();
    tied.latency = SECOND as u64;
    for (fixture, settings, golden) in [
        ("run", run_settings(), include_str!("golden/run.jsonl")),
        ("tie", tied, include_str!("golden/tie.jsonl")),
    ] {
        let mut journal = written_from(fixture, &settings, &setup, store(&setup))
            .unwrap()
            .journal;
        let written = lines_of(&mut journal);
        for (turn, (now, before)) in written.lines().zip(golden.lines()).enumerate() {
            assert_eq!(now, before, "{fixture}, turn {}", turn + 1);
        }
        assert_eq!(written.lines().count(), golden.lines().count(), "{fixture}");
    }
}

/// Places two resting orders in one turn on the bid of 10.00, so that the second is sent only
/// after the outcome of the first has had its turn.
struct Pair;

impl Strategy for Pair {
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
        if quote.bid.is_none_or(|(bid, _)| bid != price("10")) {
            return Ok(());
        }
        for id in ["first", "second"] {
            out.place(Proposal {
                client_order_id: ClientOrderId::new(id).unwrap(),
                account: orders::Scope::new("V1", "A1").unwrap(),
                instrument: InstrumentId::new("ACME").unwrap(),
                side: OrderSide::Buy,
                quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
                limit: price("9"),
                phase: PhaseId {
                    session: SessionId::new(1),
                    occurrence: 1,
                    phase: ExecutionPhase::Continuous,
                },
                deadline: clock::Timestamp::from_unix_nanos(8 * SECOND),
            })?;
        }
        Ok(())
    }
}

#[test]
fn a_command_held_in_a_run_is_closed_as_never_sent_and_the_journal_verifies() {
    let setup = setup();
    let recording =
        read_recording(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/run")).unwrap();
    // The first send's unknown outcome halts the account before the second is sent.
    let script = Script::new().on(Match::Place(1), Action::Unknown { applied: false });
    let mut finished = block_on(run(Backtest {
        recording: &recording,
        node: &setup,
        settings: &run_settings(),
        script,
        strategies: vec![(StrategyTag(1), Pair)],
        detectors: &[],
        journal: store(&setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
    assert_eq!(finished.not_applied, 0);

    let held: Vec<_> = turns_of(&mut finished.journal)
        .iter()
        .filter_map(|turn| match &turn.input().payload().0 {
            Input::Lifecycle(LifecycleInput::DeliveryCheck {
                client_order_id,
                code,
                ..
            }) => Some((client_order_id.as_str().to_owned(), *code)),
            _ => None,
        })
        .collect();
    assert_eq!(held, [("second".to_owned(), Code::TradingHalted)]);

    block_on(finished.verify(Verify {
        node: &setup,
        strategies: || vec![(StrategyTag(1), Pair)],
        detectors: &[],
        runtime: &runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
    let (node, _) = block_on(setup.replay(
        &mut finished.journal,
        vec![(StrategyTag(1), Pair)],
        &[],
        &runtime(),
        id(),
        id(),
        RestoreFrom::Genesis,
    ))
    .unwrap();
    let second = node.read(|state| {
        let id = ClientOrderId::new("second").unwrap();
        let views = state.get().views();
        views.execution.get().order(&id).unwrap().order().status()
    });
    assert_eq!(second, OrderStatus::NeverSent);
}

fn reported(journal: &mut MemoryStore) -> Result<Report, ReportError> {
    block_on(report(journal, runtime().limits))
}

/// The files of a report, by name.
fn files_of(report: &Report) -> [(&'static str, String); 4] {
    let directory = tempfile::tempdir().unwrap();
    report.write(&directory.path().join("report")).unwrap();
    ["orders.csv", "fills.csv", "book.csv", "summary.json"].map(|name| {
        let written = std::fs::read_to_string(directory.path().join("report").join(name)).unwrap();
        (name, written)
    })
}

/// The run of `tests/fixtures/run`, by hand: one bought at the ask of 10.02 and sold at the bid
/// of 10.50, each with a fee of 0.01, and one order at 9 that rests until its deadline. Equity
/// at the midpoint falls furthest from the opening 1000 while the one bought is held at 10.00:
/// 1000 - 10.02 - 0.01 + 10.00 = 999.97.
#[test]
fn the_report_of_a_run_holds_the_hand_checked_figures() {
    // Only the journal outlives the run: the report has nothing else of it.
    let mut journal = {
        let setup = setup();
        written(&setup, store(&setup)).unwrap().journal
    };
    let before = bytes_of(&mut journal);
    let files = files_of(&reported(&mut journal).unwrap());
    assert_eq!(bytes_of(&mut journal), before);
    for (name, written) in &files {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/report")
            .join(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, written).unwrap();
        }
        assert_eq!(*written, std::fs::read_to_string(path).unwrap(), "{name}");
    }
    let summary: serde_json::Value = serde_json::from_str(&files[3].1).unwrap();
    assert_eq!(summary["orders"], json!({"cancelled": 1, "filled": 2}));
    assert_eq!(summary["refusals"], json!({}));
    assert_eq!(
        summary["currencies"],
        json!([{
            "currency": "USD", "opening_cash": "1000", "ending_cash": "1000.46",
            "filled_quantity": {"buy": "1", "sell": "1"},
            "filled_notional": {"buy": "10.02", "sell": "10.5"},
            "turnover": "20.52", "fees": "0.02", "realized_profit": "0.48",
            "unrealized_profit": "0", "ending_equity": "1000.46", "valued_at": null,
            "valuation_basis": null, "max_drawdown": "0.03"
        }])
    );
}

#[test]
fn a_refused_order_is_reported_with_its_code() {
    let setup = setup();
    let recording =
        read_recording(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/run")).unwrap();
    // The first send's unknown outcome halts the account before the second is sent.
    let script = Script::new().on(Match::Place(1), Action::Unknown { applied: false });
    let mut journal = block_on(run(Backtest {
        recording: &recording,
        node: &setup,
        settings: &run_settings(),
        script,
        strategies: vec![(StrategyTag(1), Pair)],
        detectors: &[],
        journal: store(&setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap()
    .journal;
    let report = reported(&mut journal).unwrap();
    let files = files_of(&report);
    let second = files[0]
        .1
        .lines()
        .find(|line| line.starts_with("second,"))
        .unwrap();
    assert!(
        second.contains(",never_sent,") && second.contains(",trading_halted,"),
        "{second}"
    );
    let summary: serde_json::Value = serde_json::from_str(&files[3].1).unwrap();
    assert_eq!(summary["refusals"]["trading_halted"], json!(1));
}

/// The run of `tests/fixtures/tie` buys one at 10.02 and holds it; the last midpoint is 10.12.
#[test]
fn an_open_position_is_valued_at_the_last_usable_reference() {
    let setup = setup();
    let mut journal = written_from("tie", &run_settings(), &setup, store(&setup))
        .unwrap()
        .journal;
    let files = files_of(&reported(&mut journal).unwrap());
    let summary: serde_json::Value = serde_json::from_str(&files[3].1).unwrap();
    let usd = &summary["currencies"][0];
    assert_eq!(usd["unrealized_profit"], json!("0.1"));
    assert_eq!(usd["ending_equity"], json!("1000.09"));
    assert_eq!(usd["valued_at"], json!(4 * SECOND));
    assert_eq!(usd["valuation_basis"], json!("midpoint"));
}

#[test]
fn a_venues_rejection_and_a_refusal_with_no_order_are_counted_apart() {
    let setup = setup();
    let recording =
        read_recording(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/run")).unwrap();
    // With the buy rejected there is nothing to sell, which risk refuses.
    let script = Script::new().on(Match::Place(1), Action::Reject(contracts::RejectCode::Other));
    let mut journal = block_on(run(Backtest {
        recording: &recording,
        node: &setup,
        settings: &run_settings(),
        script,
        strategies: vec![(StrategyTag(1), Scripted)],
        detectors: &[],
        journal: store(&setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap()
    .journal;
    let files = files_of(&reported(&mut journal).unwrap());
    let summary: serde_json::Value = serde_json::from_str(&files[3].1).unwrap();
    assert_eq!(summary["venue_rejections"], json!({"other": 1}));
    assert_eq!(summary["refusals"], json!({"risk_refused": 1}));
    // No order came of what risk refused.
    assert_eq!(summary["orders"], json!({"cancelled": 1, "rejected": 1}));
    let buy = files[0].1.lines().find(|line| line.starts_with("buy,")).unwrap();
    assert!(buy.contains(",rejected,26,other,"), "{buy}");
}
