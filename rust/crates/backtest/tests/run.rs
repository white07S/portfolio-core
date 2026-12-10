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

use std::future::Future;
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use backtest::{
    Arguments, Backtest, CalendarSettings, CommandError, Composition, DriverError, Finished, NodeCapacities,
    NodeSettings, NodeSetup, Parser, ReplayRefused, RevisionSettings, RunManifest, RunSettings, Verify,
    VerifyError, read_recording, run,
};
use contracts::{ClientOrderId, OrderSide};
use data_engine::Value;
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, StrategyTag};
use journal::{
    BuildId, Capacity, Codec, Frame, Journal, Limits, ManifestId, MemoryStore, RecordSeq, Snapshots, StreamId,
};
use market_data::SourceTag;
use money::{Price, Quantity};
use node::{CommandData, DurableTurn, Input, MarketData, OperatorCommand, VenueFact, decode_turn};
use node_runtime::{Config, RestoreFailure, RestoreFrom};
use orders::Status as OrderStatus;
use rust_decimal::Decimal;
use serde_json::json;
use sim_venue::Script;
use strategy_engine::{Context as Called, Emitter, Event, Proposal, Strategy, StrategyFault};

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const SECOND: i64 = 1_000_000_000;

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

fn price(text: &str) -> Price {
    Price::from_decimal(Decimal::from_str_exact(text).unwrap()).unwrap()
}

fn settings() -> NodeSettings {
    let usd = |amount: &str| json!([{"currency": "USD", "scale": 2, "amount": amount}]);
    let control = |id: u32, mandatory: &str| {
        json!({
            "id": id, "risk": 1, "kind": "preventative", "owner": 7, "enforcer": "controls",
            "mandatory": mandatory, "trigger": "both_barriers", "evidence_schema": 1,
            "evidence_version": 1, "version": 1, "required": true,
            "last_test": {"test": 1, "version": 1, "passed": true, "at": 1}
        })
    };
    let mut register: Vec<_> = [
        "startup_reconciliation",
        "session",
        "reference_data",
        "holds",
        "approval",
        "command_deadline",
    ]
    .iter()
    .zip(1..)
    .map(|(mandatory, id)| control(id, mandatory))
    .collect();
    register.push(json!({
        "id": 10, "risk": 2, "kind": "preventative", "owner": 7, "enforcer": "risk", "risk_rule": 1,
        "trigger": "per_order", "evidence_schema": 2, "evidence_version": 1, "version": 1,
        "required": false, "last_test": null
    }));
    NodeSettings {
        node: NodeCapacities {
            messages: 64,
            outputs: 64,
            timers: 16,
            timer_burst_limit: None,
            timer_late_after: 100 * SECOND as u64,
        },
        audit_monitor: None,
        data: json!({
            "capacity": {"instruments": 1, "revisions": 1, "streams": 1},
            "streams": [{
                "source": 1, "instrument": "ACME", "revision": 1, "kind": "quote",
                "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
                "venue": "V1", "max_age": 20 * SECOND,
                "bounds": {"min_price": "1", "max_price": "1000", "max_quantity": "1000"}
            }],
            "references": [{"instrument": "ACME", "source": 1, "field": "midpoint"}]
        }),
        strategy: json!({"registrations": [{
            "tag": 1, "implementation": "scripted", "version": 1, "state_schema_version": 1,
            "accounts": [{"venue": "V1", "account": "A1"}], "instruments": ["ACME"],
            "capacity": {"state_bytes": 1, "pending": 8, "timers": 1, "emissions": 2}
        }]}),
        risk: json!({
            "policy_version": 1,
            "capacity": {"reservations": 8, "positions": 8, "windows": [
                {"scope": "node", "retention": 100 * SECOND, "entries": 32}
            ]},
            "policies": [{
                "rule": 1, "scope": "node", "instruments": ["ACME"],
                "allowed_order_types": ["limit"], "allowed_phases": ["continuous"],
                "position_rule": "long_only", "max_position": "10", "max_order_quantity": "10",
                "max_order_notional": usd("500"),
                "period": {"window": 10 * SECOND, "quantity": "100", "notional": usd("5000")},
                "collar_distance": "5", "rate": {"window": 10 * SECOND, "max": 10},
                "max_exposure": {"quantity": "10", "notional": usd("5000")}
            }]
        }),
        controls: json!({
            "register": register,
            "principals": [{"tag": 1, "roles": ["release_hold"], "scopes": [{"scope": "node"}]}],
            "capacity": {"holds": 8, "approvals": 4},
            "timer_lateness": SECOND,
            "approval_policy": [{"scope": {"scope": "node"}, "policy": "none"}]
        }),
        execution: json!({
            "id_namespace": "backtest",
            "command_ttl": 5 * SECOND,
            "capacity": {"orders": 8, "report_rows": 8, "report_step": 8, "sweep_step": 1},
            "ledger": {"capacity": 8, "retention": 100 * SECOND},
            "venues": [{"venue": "V1", "behaviour": {"duplicate_send": "refused"}}]
        }),
        portfolio: json!({
            "books": [{
                "venue": "V1", "account": "A1",
                "opening_cash": usd("1000"),
                "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
                "accounting_sources": [{"source": 8, "kinds": ["fee"]}]
            }],
            "accounting_capacity": 8,
            "waiting_fee_capacity": 2,
            "fee_execution_grace": SECOND,
            "report_max_age": 100 * SECOND,
            "capacity": {"report_rows": 8, "comparison_step": 8, "foreign_evidence": 4}
        }),
    }
}

fn setup() -> NodeSetup {
    let definitions: Vec<RevisionSettings> = serde_json::from_value(json!([{
        "revision": 1,
        "instruments": [{
            "id": "ACME", "tick": "0.01", "lot": "1", "min_notional": "0", "currency": "USD",
            "scale": 2, "any_price_sign": false, "ticks": "0:0.01"
        }]
    }]))
    .unwrap();
    let all = json!({"start": 0, "end": 100 * SECOND});
    let calendar: CalendarSettings = serde_json::from_value(json!({
        "version": 1,
        "coverage": all,
        "sessions": [{"id": 1, "intervals": [all]}],
        "listings": [{"venue": "V1", "instrument": "ACME", "session": 1}],
        "bar_schedules": [],
        "phases": [{
            "session": 1, "occurrence": 1, "phase": "continuous",
            "execution": all, "entry": all, "cut_off": 90 * SECOND
        }]
    }))
    .unwrap();
    NodeSetup {
        settings: settings(),
        definitions,
        calendar,
    }
}

fn run_settings() -> RunSettings {
    serde_json::from_value(json!({
        "start": SECOND,
        "instrument": "ACME",
        "participation": "1",
        "fees": {"per_unit": "0.01", "rate": "0", "minimum": "0", "timing": "with_fill"},
        "latency": 1_000_000,
        "operator": 1,
        "operator_source": 6,
        "venue_source": 7,
        "fee_source": 8
    }))
    .unwrap()
}

fn runtime() -> Config {
    Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: SourceTag::new(0),
        limits: Limits::new(64, 64 * 1024, 256 * 1024).unwrap(),
        ingress: NonZeroUsize::new(4).unwrap(),
    }
}

fn id() -> BuildId {
    BuildId::new("example").unwrap()
}

fn manifest(setup: &NodeSetup) -> RunManifest {
    setup.manifest(STREAM, MANIFEST, id(), id())
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn store(setup: &NodeSetup) -> MemoryStore {
    let capacity = Capacity {
        turns: 256,
        bytes: 1024 * 1024,
        obligations: 16,
    };
    MemoryStore::new(Codec::new(runtime().limits), &manifest(setup), capacity).unwrap()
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
    let codec = Codec::new(runtime().limits);
    let mut bytes = vec![0; 1024 * 1024];
    let mut frames = [Frame::default(); 256];
    let page = block_on(journal.read(RecordSeq::BEFORE_FIRST, &mut bytes, &mut frames)).unwrap();
    let mut scratch = vec![0; codec.limits().turn_bytes()];
    let mut used = 0;
    let mut inputs = Vec::new();
    for frame in &frames[..page.turns] {
        let document = &bytes[used..used + frame.len];
        used += frame.len;
        let turn: DurableTurn<CommandData> = decode_turn(codec, document, &mut scratch).unwrap();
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

/// The encoded manifest and every encoded turn of a journal.
fn bytes_of(journal: &mut MemoryStore) -> (Vec<u8>, Vec<u8>) {
    let mut manifest = vec![0; runtime().limits.manifest_bytes()];
    let len = block_on(journal.manifest(&mut manifest)).unwrap();
    manifest.truncate(len);
    let mut turns = Vec::new();
    let mut bytes = vec![0; 1024 * 1024];
    let mut frames = [Frame::default(); 256];
    let mut after = RecordSeq::BEFORE_FIRST;
    loop {
        let page = block_on(journal.read(after, &mut bytes, &mut frames)).unwrap();
        let read = &frames[..page.turns];
        turns.extend_from_slice(&bytes[..read.iter().map(|frame| frame.len).sum()]);
        after = read.last().map_or(after, |frame| frame.end);
        if after == page.committed_end {
            return (manifest, turns);
        }
    }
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

/// Runs the made-up recording as a program given `arguments` would.
fn commanded(arguments: &[&str]) -> Result<Finished<MemoryStore>, CommandError> {
    let recording = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/run");
    let mut line = vec!["backtest", recording.to_str().unwrap()];
    line.extend_from_slice(arguments);
    let setup = setup();
    let mut built = 0;
    let finished = block_on(Arguments::try_parse_from(line).unwrap().run(Composition {
        node: &setup,
        settings: &run_settings(),
        script: Script::new(),
        strategies: || {
            built += 1;
            vec![(StrategyTag(1), Scripted)]
        },
        detectors: &[],
        journal: store(&setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }));
    // One for the run, and one for each of the three replays of the self-check.
    assert_eq!(built, if arguments.contains(&"--verify") { 4 } else { 1 });
    finished
}

#[test]
fn the_verify_flag_runs_the_self_check_after_the_run() {
    let verified = commanded(&["--verify"]).unwrap();
    let unverified = commanded(&[]).unwrap();
    assert_eq!(verified.state, unverified.state);
    assert!(Arguments::try_parse_from(["backtest", "--verify"]).is_err());
}
