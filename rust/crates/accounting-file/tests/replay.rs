//! A node whose books take their accounting inputs from files, in the production chain: a dividend
//! row raises the book's cash, a report that holds that cash agrees with it, a holding adopted
//! from a file is in the book in order, a classification makes a report with a foreign execution
//! agree, and a journal fed from files replays to the same state and outputs, from genesis and
//! from a snapshot.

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
#[path = "../../node-runtime/tests/harness/mod.rs"]
mod harness;
mod support;

use accounting_file::{AdoptionsSource, ClassificationsSource};
use chain::common::{self, account};
use chain::{Setup, data, usd};
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use harness::{FEED, Process, run};
use money::{Price, Quantity};
use node::{Code, Completeness, Fact, Input, OperatorCommand, OutputData, ReconciliationRow, VenueFact};
use node_runtime::{Arrivals, RestoreFrom};
use orders::{Execution, Fill};
use portfolio::Balance;
use portfolio_engine::ReportResult;
use rust_decimal::Decimal;
use support::{HEADER, Run, Written, adoptions_settings, classifications_settings, instruments, ready};

type Outputs = Vec<OutputData<node::CommandData>>;

/// The books bind the source for dividends too.
fn setup() -> Setup {
    Setup {
        dividends: true,
        ..Setup::default()
    }
}

fn rows(lines: &[&str]) -> String {
    format!("{HEADER}{}\n", lines.join("\n"))
}

const DIVIDEND: &str = "div-1,dividend,USD,12.50,1970-01-01T00:00:00.150Z,statement-1#4";
const DEPOSIT: &str = "dep-1,deposit,USD,100,1970-01-01T00:00:00.160Z,statement-1#5";
const LATER: &str = "div-2,dividend,USD,0.25,1970-01-01T00:00:00.170Z,statement-1#6";

/// The inputs the source delivers for the file, as the node would be fed them.
async fn delivered(content: &str, count: usize) -> Vec<Input> {
    let portfolio =
        chain::state_config(setup(), chain::controls_config(setup()).issue_emitters().0).portfolio;
    let mut source = Run::with(content, &portfolio);
    let mut inputs = Vec::new();
    for _ in 0..count {
        let external = source.next().await;
        assert_eq!(external.source(), FEED);
        inputs.push(external.input().clone());
    }
    inputs
}

fn cash(process: &Process) -> Decimal {
    process.runner.node().read(|state| {
        let views = state.get().views();
        let books = views.portfolio.get();
        books
            .book(&account())
            .unwrap()
            .cash()
            .iter()
            .map(|held| held.amount())
            .sum()
    })
}

/// A complete report of the first account that holds `held` dollars, asked for and answered.
fn reconcile(process: &mut Process, id: &str, at: i64, held: Decimal) -> ReportResult {
    reconcile_listing(process, id, at, held, None)
}

/// [`reconcile`] for a report that also lists `execution`.
fn reconcile_listing(
    process: &mut Process,
    id: &str,
    at: i64,
    held: Decimal,
    execution: Option<Execution>,
) -> ReportResult {
    let (request_id, scope) = (CommandId::new(id).unwrap(), account());
    let mut outputs = process.step(at, Process::operator(OperatorCommand::Reconcile { scope }, id));
    let rows: Vec<_> = [ReconciliationRow::Cash(Balance::new(held, usd()))]
        .into_iter()
        .chain(execution.map(ReconciliationRow::Execution))
        .collect();
    let count = rows.len() as u64;
    for row in rows {
        outputs.extend(process.step(
            at,
            Input::Venue(VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            }),
        ));
    }
    let end = VenueFact::ReconciliationEnd {
        request_id,
        scope,
        rows: count,
        cutoff: chain::ms(at),
        complete: Completeness::ALL,
    };
    outputs.extend(process.step(at, Input::Venue(end)));
    let results: Vec<_> = outputs
        .iter()
        .filter_map(|output| match output {
            OutputData::Fact(Fact::BookReport(summary)) => Some(summary.result),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .collect();
    assert_eq!(results.len(), 1, "{outputs:?}");
    results[0]
}

#[tokio::test(flavor = "current_thread")]
async fn a_dividend_row_raises_the_books_cash_and_a_report_that_holds_it_agrees() {
    let inputs = delivered(&rows(&[DIVIDEND]), 1).await;
    let mut process = Process::activated(setup());
    assert_eq!(cash(&process), Decimal::from(1000));

    let outputs = process.step(200, inputs[0].clone());
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, OutputData::Fact(Fact::Movement(_))))
    );
    let raised = Decimal::new(101_250, 2);
    assert_eq!(cash(&process), raised);

    // The same row again, as after a new start, changes nothing.
    process.step(201, inputs[0].clone());
    assert_eq!(cash(&process), raised);

    assert_eq!(
        reconcile(&mut process, "report-5", 210, raised),
        ReportResult::Agreed
    );
    // The cash before the dividend is no longer the account's.
    assert_eq!(
        reconcile(&mut process, "report-6", 220, Decimal::from(1000)),
        ReportResult::Differs
    );
}

/// Restart the process that `history` leaves behind from its snapshot and from genesis, and let
/// both go on with `tail`.
fn accepted(history: impl Fn() -> Process, tail: impl Fn(&mut Process) -> Outputs) {
    let [snapshot, genesis] = [RestoreFrom::LatestSnapshot, RestoreFrom::Genesis].map(|from| {
        let live = history();
        let state = live.document();
        let mut process = live.restart(from);
        assert_eq!(process.document(), state, "{from:?}");
        let mut released = process.drain();
        released.extend(tail(&mut process));
        (released, process.document())
    });
    assert_eq!(snapshot.0, genesis.0);
    assert_eq!(snapshot.1, genesis.1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_journal_fed_from_a_file_replays_to_the_same_state_and_outputs() {
    let inputs = delivered(&rows(&[DIVIDEND, DEPOSIT, LATER]), 3).await;
    let history = || {
        let mut process = Process::activated(setup());
        process.step(200, inputs[0].clone());
        run(process.runner.store_snapshot()).unwrap();
        process.step(201, inputs[1].clone());
        process
    };
    let tail = |process: &mut Process| {
        // The file is read again after a restart: the first rows come again, then a new one.
        let mut released = Vec::new();
        for (at, input) in [(400, &inputs[0]), (401, &inputs[1]), (402, &inputs[2])] {
            released.extend(process.step(at, input.clone()));
        }
        assert_eq!(cash(process), Decimal::new(111_275, 2));
        assert_eq!(
            reconcile(process, "report-5", 410, Decimal::new(111_275, 2)),
            ReportResult::Agreed
        );
        released
    };
    accepted(history, tail);
}

/// Written with 28 places, which the book's exact addition cannot take on a scale of two unless
/// the amount is normalized, as the journal writes it.
const WORDY: &str = "dep-2,deposit,USD,5.0000000000000000000000000000,1970-01-01T00:00:00.180Z,statement-1#7";

#[tokio::test(flavor = "current_thread")]
async fn an_amount_written_with_trailing_zeros_replays_to_the_state_the_turn_made() {
    let inputs = delivered(&rows(&[DIVIDEND, WORDY]), 2).await;
    let history = || {
        let mut process = Process::activated(setup());
        process.step(200, inputs[0].clone());
        run(process.runner.store_snapshot()).unwrap();
        process.step(201, inputs[1].clone());
        assert_eq!(cash(&process), Decimal::new(101_750, 2));
        process
    };
    accepted(history, |process| {
        assert_eq!(cash(process), Decimal::new(101_750, 2));
        Vec::new()
    });
}

/// The portfolio settings of the books the node is made with.
fn portfolio_of(setup: Setup) -> portfolio_engine::Settings {
    chain::state_config(setup, chain::controls_config(setup).issue_emitters().0).portfolio
}

const CLASSIFICATIONS: &str = "execution,class,evidence\nexec-9,excluded,record-1#1\n";

/// The inputs the classifications source delivers for the file.
async fn classified(content: &str, count: usize) -> Vec<Input> {
    let file = Written::new(content);
    let clock = std::sync::Arc::new(support::TestClock::default());
    let (mut source, _faults) = ClassificationsSource::start(
        &classifications_settings(file.path()),
        &portfolio_of(foreign()),
        clock,
    )
    .unwrap();
    let mut inputs = Vec::new();
    for _ in 0..count {
        let next = std::future::poll_fn(|context| source.poll_input(context));
        let external = tokio::time::timeout(std::time::Duration::from_secs(10), next)
            .await
            .unwrap();
        assert_eq!(external.source(), FEED);
        inputs.push(external.input().clone());
    }
    inputs
}

/// The books bind the source for foreign evidence too.
fn foreign() -> Setup {
    Setup {
        foreign_evidence: true,
        ..Setup::default()
    }
}

/// An execution of the first account that the node's ledger never saw.
fn foreign_execution() -> Execution {
    Execution {
        scope: account(),
        instrument: common::instrument("ACME"),
        client_order_id: ClientOrderId::new("foreign-order").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new("exec-9").unwrap(),
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            price: Price::from_decimal(Decimal::from(10)).unwrap(),
            executed_at: chain::ms(150),
        },
        currency: usd(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_classification_makes_a_report_with_a_foreign_execution_agree() {
    let inputs = classified(CLASSIFICATIONS, 1).await;
    let history = || {
        let mut process = Process::activated(foreign());
        let held = Decimal::from(1000);
        let listed = Some(foreign_execution());
        assert_eq!(
            reconcile_listing(&mut process, "report-5", 210, held, listed),
            ReportResult::Differs
        );
        run(process.runner.store_snapshot()).unwrap();
        process.step(220, inputs[0].clone());
        process
    };
    let tail = |process: &mut Process| {
        // The file is read again after a restart: the classification comes again, as a duplicate.
        let again = process.step(400, inputs[0].clone());
        assert!(refused_as(&again, Code::DuplicateAccounting), "{again:?}");
        let listed = Some(foreign_execution());
        assert_eq!(
            reconcile_listing(process, "report-6", 410, Decimal::from(1000), listed),
            ReportResult::Agreed
        );
        again
    };
    accepted(history, tail);
}

fn refused_as(outputs: &Outputs, code: Code) -> bool {
    outputs.iter().any(|output| {
        matches!(output, OutputData::Fact(Fact::AccountingRefused(refused))
            if node::accounting_code(refused.reason) == code)
    })
}

/// Fifteen lots of ACME, one of each quantity from 1 to 15.
fn fifteen_lots() -> String {
    let rows: String = (1..=15)
        // Written with trailing zeros: the book keeps the normal form, which a replay must see.
        .map(|n| {
            format!(
                "holding-1,ACME,{n}.00,{}.50,,1970-01-01T00:00:00.{n:09}Z\n",
                100 + n
            )
        })
        .collect();
    format!("evidence,instrument,quantity,cost,owner,opened_at\n{rows}")
}

/// The adoptions the source delivers for the file, as the node would be fed them.
fn adoptions(content: &str) -> Vec<Input> {
    let file = Written::new(content);
    let mut source = AdoptionsSource::start(
        &adoptions_settings(file.path()),
        &portfolio_of(deep()),
        &instruments(),
    )
    .unwrap();
    ready(&mut source)
        .into_iter()
        .map(|external| {
            assert_eq!(external.source(), FEED);
            external.input().clone()
        })
        .collect()
}

/// Books whose positions hold fifteen lots.
fn deep() -> Setup {
    Setup {
        lots_per_position: Some(15),
        ..Setup::default()
    }
}

/// A new stream whose first account has adopted the file's holding in its opening, and whose
/// start-up hold has not been released yet.
fn opened(inputs: &[Input]) -> Process {
    let mut process = Process::new(deep());
    process.drain();
    let venue = ids::VenueId::new("V1").unwrap();
    process.step(
        100,
        Input::Venue(VenueFact::SessionStatus {
            venue,
            connected: true,
        }),
    );
    process.quote(100, "10");
    for (at, input) in (101..).zip(inputs) {
        let outputs = process.step(at, input.clone());
        assert!(!refused(&outputs), "{outputs:?}");
    }
    process
}

fn refused(outputs: &Outputs) -> bool {
    outputs
        .iter()
        .any(|output| matches!(output, OutputData::Fact(Fact::AccountingRefused(_))))
}

/// The lots of ACME in the first account's book, oldest first.
fn lots(process: &Process) -> Vec<(Decimal, Option<clock::Timestamp>)> {
    process.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&account()).unwrap();
        let position = book.position(&common::instrument("ACME")).unwrap();
        position
            .lots()
            .map(|(quantity, _, time)| (quantity, time))
            .collect()
    })
}

/// End the opening, as an operator does once every account has reported.
fn release(process: &mut Process, at: i64) {
    let position = ReconciliationRow::Position(portfolio::ReportedPosition {
        instrument: common::instrument("ACME"),
        quantity: Decimal::from(120),
        currency: usd(),
    });
    process.report_with(account(), "report-1", at, Some(position));
    process.report(orders::Scope::new("V1", "A2").unwrap(), "report-2", at + 1);
    let release = OperatorCommand::ReleaseHold {
        source: node::Engine::Kernel,
        scope: node::Scope::Node,
        reason: node::Reason::Startup,
    };
    let outputs = process.step(at + 2, Process::operator(release, "release-1"));
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, OutputData::Fact(Fact::Hold(change)) if !change.placed)),
        "the start-up hold was not released: {outputs:?}"
    );
}

fn expected_lots() -> Vec<(Decimal, Option<clock::Timestamp>)> {
    (1..=15)
        .map(|n| (Decimal::from(n), Some(clock::Timestamp::from_unix_nanos(n))))
        .collect()
}

#[test]
fn a_holding_of_fifteen_lots_is_adopted_in_order_and_a_second_start_is_answered_in_the_opening() {
    let inputs = adoptions(&fifteen_lots());
    assert_eq!(inputs.len(), 3);
    let mut process = opened(&inputs);
    let expected = expected_lots();
    assert_eq!(lots(&process), expected);

    // A second start sends them again: the book answers each as a duplicate and changes nothing.
    for (at, input) in (120..).zip(&inputs) {
        let outputs = process.step(at, input.clone());
        assert!(refused_as(&outputs, Code::DuplicateAccounting), "{outputs:?}");
    }
    assert_eq!(lots(&process), expected);

    // After the opening they are refused as outside it, which changes nothing either.
    release(&mut process, 200);
    let outputs = process.step(230, inputs[0].clone());
    assert!(refused_as(&outputs, Code::AdoptionOutsideOpening), "{outputs:?}");
    assert_eq!(lots(&process), expected);
}

#[test]
fn adoptions_from_a_file_replay_alike_from_genesis_and_from_a_snapshot() {
    let inputs = adoptions(&fifteen_lots());
    let history = || {
        let mut process = opened(&inputs[..2]);
        run(process.runner.store_snapshot()).unwrap();
        process.step(105, inputs[2].clone());
        release(&mut process, 110);
        process
    };
    accepted(history, |process| {
        assert_eq!(lots(process), expected_lots());
        process.step(500, inputs[1].clone())
    });
}

const CONVERSION: &str = "fx-1,conversion,USD,-110,1970-01-01T00:00:00.150Z,statement-1#7,EUR,100";

/// The books hold dollars and euros and bind the source for conversions.
fn two_currencies() -> Setup {
    Setup {
        euro_cash: true,
        conversions: true,
        ..Setup::default()
    }
}

fn balances(process: &Process) -> Vec<Balance> {
    process.runner.node().read(|state| {
        let views = state.get().views();
        let books = views.portfolio.get();
        books.book(&account()).unwrap().cash().to_vec()
    })
}

#[tokio::test(flavor = "current_thread")]
async fn a_conversion_row_changes_both_balances_and_a_report_that_holds_them_agrees() {
    let portfolio = chain::state_config(
        two_currencies(),
        chain::controls_config(two_currencies()).issue_emitters().0,
    )
    .portfolio;
    let content = format!(
        "id,kind,currency,amount,effective_at,evidence,counter_currency,counter_amount\n{CONVERSION}\n"
    );
    let input = Run::with(&content, &portfolio).next().await.input().clone();
    let eur = money::Currency::new("EUR", 2).unwrap();
    let after = [
        Balance::new(Decimal::from(890), usd()),
        Balance::new(Decimal::from(600), eur),
    ];
    let history = || {
        let mut process = Process::activated(two_currencies());
        let outputs = process.step(200, input.clone());
        assert!(
            outputs
                .iter()
                .any(|output| matches!(output, OutputData::Fact(Fact::Conversion(_))))
        );
        run(process.runner.store_snapshot()).unwrap();
        process
    };
    let tail = |process: &mut Process| {
        // The same row again, as after a new start, changes nothing.
        let released = process.step(400, input.clone());
        assert_eq!(balances(process), after);
        let id = "report-5";
        let (request_id, scope) = (CommandId::new(id).unwrap(), account());
        process.step(410, Process::operator(OperatorCommand::Reconcile { scope }, id));
        for balance in after {
            process.step(
                410,
                Input::Venue(VenueFact::ReconciliationRow {
                    request_id,
                    scope,
                    row: ReconciliationRow::Cash(balance),
                }),
            );
        }
        let end = VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows: 2,
            cutoff: chain::ms(410),
            complete: Completeness::ALL,
        };
        let ended = process.step(410, Input::Venue(end));
        assert!(
            ended.iter().any(|output| matches!(
                output,
                OutputData::Fact(Fact::BookReport(summary)) if summary.result == ReportResult::Agreed
            )),
            "{ended:?}"
        );
        released
    };
    accepted(history, tail);
}
