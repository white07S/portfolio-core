//! A venue's report through whole node turns: the books' differences and halts as facts, the
//! expiry timer, replay from the journal and recovery from a snapshot taken mid-comparison.

#![allow(
    unreachable_pub,
    dead_code,
    reason = "the test engines are shared with other tests, as separate crates would be"
)]
#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]

#[path = "engines/books.rs"]
mod books;
mod engines;
#[path = "engines/wiring.rs"]
mod wiring;

use clock::Timestamp;
use contracts::CommandId;
use controls_engine::AccountAccounting;
use journal::{Disposition, RecordSeq, TurnId};
use market_data::SourceTag;
use money::Currency;
use node::{
    AccountingInput, BookAccounting, Code, Fact, Input, LifecycleInput, Node, OperatorCommand, OperatorInput,
    Output, PrincipalTag, Reason, ReceivedInput, ReconciliationRow, Recorder, RestoreError, Scope, Selection,
    VenueFact, decode_snapshot, decode_turn, received_input,
};
use portfolio::{Balance, ReportedPosition};
use portfolio_engine::{
    Classification, Difference, ForeignClass, ReportFinding, ReportResult, ReportSummary,
};
use rust_decimal::Decimal;

use books::*;

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn request() -> CommandId {
    CommandId::new("report-1").unwrap()
}

fn arrived(input: Input, now: i64) -> ReceivedInput {
    ReceivedInput {
        turn: TurnId::new(RecordSeq::FIRST).unwrap(),
        now: at(now),
        source: SourceTag::new(1),
        source_key: None,
        input,
    }
}

fn asked(now: i64) -> ReceivedInput {
    let command = OperatorCommand::Reconcile { scope: account() };
    arrived(
        Input::Operator(OperatorInput {
            command_id: request(),
            principal: PrincipalTag(1),
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command,
        }),
        now,
    )
}

fn row(row: ReconciliationRow, now: i64) -> ReceivedInput {
    let fact = VenueFact::ReconciliationRow {
        request_id: request(),
        scope: account(),
        row,
    };
    arrived(Input::Venue(fact), now)
}

fn end(rows: u64, cutoff: i64, now: i64) -> ReceivedInput {
    let fact = VenueFact::ReconciliationEnd {
        request_id: request(),
        scope: account(),
        rows,
        cutoff: at(cutoff),
        complete: node::Completeness::ALL,
    };
    arrived(Input::Venue(fact), now)
}

fn resumed(now: i64) -> ReceivedInput {
    let input = LifecycleInput::ReportContinue {
        request_id: request(),
        scope: account(),
    };
    arrived(Input::Lifecycle(input), now)
}

fn cash(amount: i64) -> ReconciliationRow {
    let usd = Currency::new("USD", 2).unwrap();
    ReconciliationRow::Cash(Balance::new(Decimal::from(amount), usd))
}

/// A report that lists a position the book does not hold and the book's opening cash.
fn report() -> Vec<ReceivedInput> {
    let position = ReconciliationRow::Position(ReportedPosition {
        instrument: ids::InstrumentId::new("ACME").unwrap(),
        quantity: Decimal::ONE,
        currency: Currency::new("USD", 2).unwrap(),
    });
    let evidence = AccountingInput::Classification(Classification {
        scope: account(),
        execution: ids::ExecutionId::new("exec-9").unwrap(),
        class: ForeignClass::Excluded,
        evidence: ids::EvidenceId::new("record-1").unwrap(),
    });
    // The evidence names an execution the report does not list.
    vec![
        arrived(Input::Accounting(evidence), 5),
        asked(10),
        row(position, 11),
        row(cash(1_000), 11),
        row(by_hand("hand-1"), 11),
        end(3, 10, 12),
    ]
}

/// An execution made by hand: the venue's id and time, and nothing else.
fn by_hand(id: &str) -> ReconciliationRow {
    ReconciliationRow::UnattributedExecution {
        execution_id: ids::ExecutionId::new(id).unwrap(),
        executed_at: at(5),
    }
}

#[derive(Debug, Default, PartialEq)]
struct Seen {
    summaries: Vec<ReportSummary>,
    findings: Vec<ReportFinding>,
    halts: Vec<(Scope, Code)>,
    pending: u32,
}

fn run(node: &mut Node<Test>, input: &ReceivedInput) -> Seen {
    let candidate = node.step(input, &mut Booker::default());
    assert_eq!(candidate.disposition(), Disposition::Applied);
    let mut seen = Seen::default();
    for envelope in candidate.outputs() {
        match envelope.output() {
            Output::Fact(Fact::BookReport(summary)) => seen.summaries.push(*summary),
            Output::Fact(Fact::BookDifference(finding)) => seen.findings.push(*finding),
            Output::Fact(Fact::ReportPending { .. }) => seen.pending += 1,
            Output::HoldRequest(request) => {
                let Reason::Fault(code) = request.reason else {
                    unreachable!("{request:?}")
                };
                seen.halts.push((request.scope, code));
            }
            Output::Fact(_) | Output::Command(()) | Output::Notice(_) | Output::StrategyRecord(_) => {}
        }
    }
    candidate.commit();
    seen
}

/// Continue the report until it ends, adding up what the turns published.
fn finish(node: &mut Node<Test>) -> Seen {
    let mut all = Seen::default();
    for _ in 0..32 {
        let seen = run(node, &resumed(20));
        all.summaries.extend(seen.summaries);
        all.findings.extend(seen.findings);
        all.halts.extend(seen.halts);
        if seen.pending == 0 {
            break;
        }
    }
    all
}

fn reconciled(node: &Node<Test>) -> bool {
    node.read(|state| {
        let views = state.get().views();
        BookAccounting(views.portfolio.get()).reconciled_since(&account(), at(0))
    })
}

#[test]
fn a_difference_is_published_with_one_account_halt() {
    let mut node = reporting_node();
    let mut ended = Seen::default();
    for input in report() {
        ended = run(&mut node, &input);
    }
    // One step a turn: the report is still being compared.
    assert_eq!(ended.pending, 1);
    let mut all = finish(&mut node);
    all.findings.splice(0..0, ended.findings);
    all.halts.splice(0..0, ended.halts);
    assert_eq!(
        all.findings
            .iter()
            .map(|finding| finding.difference)
            .collect::<Vec<_>>(),
        [
            Difference::Position {
                instrument: ids::InstrumentId::new("ACME").unwrap(),
                book: Decimal::ZERO,
                venue: Decimal::ONE,
            },
            Difference::Foreign {
                execution: ids::ExecutionId::new("hand-1").unwrap()
            }
        ]
    );
    // One halt for the report, with the first difference's reason.
    assert_eq!(all.halts, [(Scope::Account(account()), Code::PositionMismatch)]);
    assert_eq!(all.summaries[0].result, ReportResult::Differs);
    assert!(!reconciled(&node));
}

#[test]
fn an_execution_made_by_hand_alone_differs_and_halts_the_account() {
    let mut node = reporting_node();
    run(&mut node, &asked(10));
    run(&mut node, &row(cash(1_000), 11));
    run(&mut node, &row(by_hand("hand-1"), 11));
    let mut seen = run(&mut node, &end(2, 10, 12));
    if seen.pending > 0 {
        seen = finish(&mut node);
    }
    assert_eq!(
        seen.findings
            .iter()
            .map(|finding| finding.difference)
            .collect::<Vec<_>>(),
        [Difference::Foreign {
            execution: ids::ExecutionId::new("hand-1").unwrap()
        }]
    );
    assert_eq!(seen.halts, [(Scope::Account(account()), Code::ForeignExecution)]);
    assert_eq!(seen.summaries[0].result, ReportResult::Differs);
    assert!(!reconciled(&node));
}

/// The books' cash, evidence that excludes `hand-1` and a report that lists it.
fn classified() -> Vec<ReceivedInput> {
    let evidence = AccountingInput::Classification(Classification {
        scope: account(),
        execution: ids::ExecutionId::new("hand-1").unwrap(),
        class: ForeignClass::Excluded,
        evidence: ids::EvidenceId::new("record-1").unwrap(),
    });
    let mut inputs = vec![
        arrived(Input::Accounting(evidence), 5),
        asked(10),
        row(cash(1_000), 11),
        row(by_hand("hand-1"), 11),
        end(2, 10, 12),
    ];
    // One step a turn.
    inputs.extend((0..4).map(|_| resumed(20)));
    inputs
}

#[test]
fn a_classification_of_the_id_makes_the_row_agree() {
    let mut node = reporting_node();
    let mut all = Seen::default();
    for input in classified() {
        let seen = run(&mut node, &input);
        all.summaries.extend(seen.summaries);
        all.findings.extend(seen.findings);
        all.halts.extend(seen.halts);
    }
    assert_eq!(
        all.findings
            .iter()
            .map(|finding| finding.difference)
            .collect::<Vec<_>>(),
        [Difference::Excluded {
            execution: ids::ExecutionId::new("hand-1").unwrap()
        }]
    );
    assert!(all.halts.is_empty());
    assert_eq!(all.summaries[0].result, ReportResult::Agreed);
    assert_eq!(all.summaries[0].excluded, 1);
    assert!(reconciled(&node));
}

#[test]
fn a_saved_report_without_its_unattributed_list_or_out_of_order_is_refused() {
    let mut source = reporting_node();
    for input in [asked(10), row(by_hand("hand-1"), 11), row(by_hand("hand-2"), 11)] {
        run(&mut source, &input);
    }
    let mut data = source.empty_data();
    let snapshot = source.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let good = serde_json::to_value(snapshot).unwrap();
    let restores = |value: &serde_json::Value| {
        serde_json::from_str(&value.to_string())
            .is_ok_and(|snapshot| reporting_node().restore(STREAM, MANIFEST, &snapshot).is_ok())
    };
    assert!(restores(&good));
    let edited = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut bad = good.clone();
        edit(&mut bad["state"]["portfolio"]["books"][0]["reports"]);
        assert_ne!(bad, good);
        bad
    };
    assert!(!restores(&edited(&|reports| {
        reports.as_object_mut().unwrap().remove("unattributed");
    })));
    assert!(!restores(&edited(&|reports| {
        reports["unattributed"].as_array_mut().unwrap().reverse();
    })));
}

#[test]
fn an_agreement_expires_through_its_timer() {
    let mut node = reporting_node();
    run(&mut node, &asked(10));
    run(&mut node, &row(cash(1_000), 11));
    let mut seen = run(&mut node, &end(1, 10, 12));
    if seen.pending > 0 {
        seen = finish(&mut node);
    }
    assert_eq!(seen.summaries[0].result, ReportResult::Agreed);
    assert!(reconciled(&node));
    let Selection::Timer(fired) = node.select(at(1_000_000_010), false) else {
        unreachable!("no report timer is due")
    };
    let seen = run(&mut node, &arrived(Input::Timer(fired), 1_000_000_010));
    assert_eq!(seen.halts, [(Scope::Account(account()), Code::ReportStale)]);
    assert!(!reconciled(&node));
}

#[test]
fn replaying_the_journal_gives_the_same_records_and_books() {
    let mut differing = report();
    differing.extend((0..4).map(|_| resumed(20)));
    replays_alike(differing);
    replays_alike(classified());
}

fn replays_alike(mut inputs: Vec<ReceivedInput>) {
    let (mut live, mut replayed) = (reporting_node(), reporting_node());
    let mut recorder = Recorder::try_new(&live, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    let mut again = Recorder::try_new(&replayed, STREAM, MANIFEST, SourceTag::new(0)).unwrap();
    let (mut bytes, mut scratch) = (vec![0; 65_536], vec![0; 65_536]);
    let mut position = RecordSeq::BEFORE_FIRST;
    for (index, input) in inputs.iter_mut().enumerate() {
        input.turn = TurnId::new(position.next().unwrap()).unwrap();
        let candidate = live.step(input, &mut Booker::default());
        let turn = recorder.record(&candidate).unwrap();
        candidate.commit();
        position = turn.footer().end;
        let len = codec().encode_turn(&turn, &mut bytes).unwrap();
        let stored = decode_turn::<()>(codec(), bytes.get(..len).unwrap(), &mut scratch).unwrap();

        let recorded = received_input(stored.input()).unwrap();
        let candidate = replayed.step(&recorded, &mut Booker::default());
        let repeated = again.record(&candidate).unwrap();
        candidate.commit();
        assert_eq!(repeated, stored, "turn {index}");
        recorder.recycle(turn);
        again.recycle(repeated);
    }
    assert!(books_equal(&live, &replayed));
}

#[test]
fn a_snapshot_with_only_quantity_and_price_on_each_lot_is_refused() {
    let mut source = reporting_node();
    run(&mut source, &filled(&execution("exec-1", "ACME", 1, 10)));
    for input in report() {
        run(&mut source, &input);
    }
    let mut data = source.empty_data();
    let snapshot = source.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let good = serde_json::to_value(snapshot).unwrap();
    // Remove the field from just one copy at a time.
    for path in ["/contents/lots", "/reports/view/lots"] {
        let mut saved = good.clone();
        let lots = saved["state"]["portfolio"]["books"][0]
            .pointer_mut(path)
            .unwrap()
            .as_array_mut()
            .unwrap();
        assert_eq!(lots.len(), 1);
        for lot in lots {
            let fields = lot.as_object_mut().unwrap();
            assert_eq!(fields.remove("opened_at"), Some(1.into()));
            assert_eq!(fields.len(), 2);
        }
        let bytes = serde_json::to_vec(&saved).unwrap();
        let mut scratch = vec![0; 65_536];
        let mut target = reporting_node();
        let result = decode_snapshot(codec(), &bytes, &mut scratch)
            .and_then(|snapshot| target.restore(STREAM, MANIFEST, &snapshot));
        assert!(
            matches!(result, Err(RestoreError::Codec(journal::CodecError::Json(error)))
        if error.to_string().contains("missing field `opened_at`"))
        );
        assert_eq!(committed(&target).4, 0);
    }
}

#[test]
fn a_snapshot_taken_mid_comparison_restores_and_finishes_alike() {
    let mut source = reporting_node();
    for input in report() {
        run(&mut source, &input);
    }
    let (mut data, mut bytes) = (source.empty_data(), vec![0; 65_536]);
    let saved = allocation_counter::measure(|| {
        source.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    });
    assert_eq!(saved.count_total, 0);
    let len = encoded(&source, &mut data, &mut bytes);
    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot(codec(), bytes.get(..len).unwrap(), &mut scratch).unwrap();
    let mut restored = reporting_node();
    let counted = allocation_counter::measure(|| {
        restored.restore(STREAM, MANIFEST, &snapshot).unwrap();
    });
    assert_eq!(counted.count_total, 0);
    assert!(books_equal(&source, &restored));
    assert_eq!(finish(&mut restored), finish(&mut source));
    assert!(books_equal(&source, &restored));
}
