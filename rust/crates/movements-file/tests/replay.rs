//! A node whose books take their cash movements from a file, in the production chain: a dividend
//! row raises the book's cash, a report that holds that cash agrees with it, and a journal fed
//! from a file replays to the same state and outputs, from genesis and from a snapshot.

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

use chain::common::{self, account};
use chain::{Setup, data, usd};
use contracts::CommandId;
use harness::{FEED, Process, run};
use node::{Completeness, Fact, Input, OperatorCommand, OutputData, ReconciliationRow, VenueFact};
use node_runtime::RestoreFrom;
use portfolio::Balance;
use portfolio_engine::ReportResult;
use rust_decimal::Decimal;
use support::{HEADER, Run};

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
    let (request_id, scope) = (CommandId::new(id).unwrap(), account());
    let mut outputs = process.step(at, Process::operator(OperatorCommand::Reconcile { scope }, id));
    let row = ReconciliationRow::Cash(Balance::new(held, usd()));
    outputs.extend(process.step(
        at,
        Input::Venue(VenueFact::ReconciliationRow {
            request_id,
            scope,
            row,
        }),
    ));
    let end = VenueFact::ReconciliationEnd {
        request_id,
        scope,
        rows: 1,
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
