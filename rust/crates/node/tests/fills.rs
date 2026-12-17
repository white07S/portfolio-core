//! The booking bridge: execution books a fill into the portfolio engine's books through a whole
//! node turn.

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

use books::*;
use contracts::ClientOrderId;
use journal::Disposition;
use node::{Code, Engine, Fact, Output, RestoreError, VenueFact, decode_snapshot};
use orders::{OrderEvent, Status};
use rust_decimal::Decimal;

#[test]
fn a_fill_is_booked_before_anyone_hears_of_it_and_then_published() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    let first = execution("exec-1", "ACME", 1, 10);
    let (disposition, facts) = turn(&mut node, &filled(&first), &mut engines);
    assert_eq!(disposition, Disposition::Applied);
    assert_eq!(engines.seen, Some(Decimal::ONE));
    let change = accounting(&facts);
    assert_eq!(change.scope, account());
    assert_eq!(change.execution_id, first.fill.execution_id);
    assert_eq!(change.client_order_id, first.client_order_id);
    assert_eq!(
        (change.quantity, change.cash.amount(), change.revision),
        (Decimal::ONE, Decimal::from(990), 1)
    );
    assert_eq!(
        committed(&node),
        (Status::PartiallyFilled, 1, Decimal::ONE, Decimal::from(990), 1)
    );

    // A duplicate changes nothing and publishes nothing.
    let (disposition, facts) = turn(&mut node, &filled(&first), &mut engines);
    assert_eq!((disposition, facts.len()), (Disposition::Applied, 0));
    assert_eq!(committed(&node).4, 1);

    // An overfill is accounted in full.
    let over = execution("exec-2", "ACME", 4, 11);
    let (_, facts) = turn(&mut node, &filled(&over), &mut engines);
    assert_eq!(accounting(&facts).quantity, Decimal::from(5));
    assert_eq!(
        committed(&node),
        (Status::Filled, 2, Decimal::from(5), Decimal::from(946), 2)
    );
}

#[test]
fn a_late_fill_after_a_cancel_is_booked() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    let cancelled = VenueFact::Order {
        scope: account(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        event: OrderEvent::Cancelled,
    };
    node.step(&received(cancelled), &mut engines).commit();
    assert_eq!(committed(&node).0, Status::Cancelled);
    let (_, facts) = turn(
        &mut node,
        &filled(&execution("exec-1", "ACME", 1, 10)),
        &mut engines,
    );
    assert_eq!(accounting(&facts).quantity, Decimal::ONE);
}

#[test]
fn a_refused_booking_or_a_later_failure_rolls_the_order_ledger_and_book_back() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    turn(
        &mut node,
        &filled(&execution("exec-1", "ACME", 1, 10)),
        &mut engines,
    );
    let before = committed(&node);

    // The book has no room for a second instrument.
    let second = execution("exec-2", "OTHER", 1, 10);
    let candidate = node.step(&filled(&second), &mut engines);
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    assert_eq!(
        candidate.fault().map(|error| error.code),
        Some(Code::CapacityReached)
    );
    assert!(candidate.outputs().iter().all(|envelope| !matches!(
        envelope.output(),
        Output::Fact(Fact::Order(_) | Fact::Portfolio(_))
    )));
    candidate.commit();
    assert_eq!(committed(&node), before);

    let mut failing = Booker {
        fail_after_booking: true,
        ..Booker::default()
    };
    let third = execution("exec-3", "ACME", 1, 10);
    let (disposition, facts) = turn(&mut node, &filled(&third), &mut failing);
    assert_eq!((disposition, facts.len()), (Disposition::NotApplied, 0));
    assert_eq!(committed(&node), before);

    // The id was not recorded, so a later turn books it.
    let (_, facts) = turn(&mut node, &filled(&third), &mut engines);
    assert_eq!(accounting(&facts).quantity, Decimal::TWO);
}

#[test]
fn an_accounting_fact_with_no_room_faults_the_turn() {
    let (mut node, mut engines) = (node(1, 1), Booker::default());
    let first = execution("exec-1", "ACME", 1, 10);
    let candidate = node.step(&filled(&first), &mut engines);
    assert_eq!(candidate.disposition(), Disposition::NotApplied);
    candidate.commit();
    assert_eq!(committed(&node).1, 0);
    assert_eq!(committed(&node).4, 0);
}

#[test]
fn only_an_execution_input_is_a_fill() {
    let (mut node, mut engines) = (node(1, 8), Booker::default());
    let acknowledged = VenueFact::Order {
        scope: account(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        event: OrderEvent::Acknowledged,
    };
    turn(&mut node, &received(acknowledged), &mut engines);
    assert_eq!(engines.fills, 0);
}

#[test]
fn a_turn_with_a_fill_does_not_allocate() {
    let (mut node, mut engines) = (node(2, 8), Booker::default());
    let inputs = [
        filled(&execution("exec-1", "ACME", 1, 10)),
        filled(&execution("exec-2", "OTHER", 1, 10)),
    ];
    let counted = allocation_counter::measure(|| {
        for input in &inputs {
            node.step(input, &mut engines).commit();
        }
    });
    assert_eq!(counted.count_total, 0);
    assert_eq!(committed(&node).4, 2);
}

#[test]
fn a_snapshot_restores_the_books_and_revisions() {
    let source = traded();
    let (mut data, mut bytes) = (source.empty_data(), vec![0; 65_536]);
    let mut len = 0;
    let counted = allocation_counter::measure(|| len = encoded(&source, &mut data, &mut bytes));
    assert_eq!(counted.count_total, 0);

    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot(codec(), &bytes[..len], &mut scratch).unwrap();
    let mut restored = node(2, 8);
    let counted = allocation_counter::measure(|| {
        restored.restore(STREAM, MANIFEST, &snapshot).unwrap();
    });
    assert_eq!(counted.count_total, 0);
    assert!(books_equal(&source, &restored));
    assert_eq!(committed(&restored).4, 3);

    // A node restored from the books books the next fill alike. Its order and ledger were
    // not saved here, so it takes a new instrument's.
    let next = execution("exec-4", "OTHER", 1, 15);
    let mut source = source;
    let expected = accounting(&turn(&mut source, &filled(&next), &mut Booker::default()).1);
    let actual = accounting(&turn(&mut restored, &filled(&next), &mut Booker::default()).1);
    assert_eq!(
        (actual.quantity, actual.cash, actual.realized, actual.revision),
        (
            expected.quantity,
            expected.cash,
            expected.realized,
            expected.revision
        )
    );
}

#[test]
fn a_snapshot_with_only_quantity_and_price_on_each_lot_is_refused() {
    let source = traded();
    let mut data = source.empty_data();
    let snapshot = source.snapshot(STREAM, MANIFEST, &mut data).unwrap();
    let mut saved = serde_json::to_value(snapshot).unwrap();
    let lots = saved["state"]["portfolio"]["books"][0]["contents"]["lots"]
        .as_array_mut()
        .unwrap();
    assert_eq!(lots.len(), 3);
    for lot in lots {
        let fields = lot.as_object_mut().unwrap();
        assert_eq!(fields.remove("opened_at"), Some(1.into()));
        assert_eq!(fields.len(), 2);
    }
    let bytes = serde_json::to_vec(&saved).unwrap();
    let mut scratch = vec![0; 65_536];
    let mut target = node(2, 8);
    let result = decode_snapshot(codec(), &bytes, &mut scratch)
        .and_then(|snapshot| target.restore(STREAM, MANIFEST, &snapshot));
    assert!(
        matches!(result, Err(RestoreError::Codec(journal::CodecError::Json(error)))
        if error.to_string().contains("missing field `opened_at`"))
    );
    assert_eq!(committed(&target).4, 0);
}

#[test]
fn saved_books_that_break_a_rule_or_capacity_are_refused() {
    let source = traded();
    let (mut data, mut bytes) = (source.empty_data(), vec![0; 65_536]);
    let len = encoded(&source, &mut data, &mut bytes);
    let good: serde_json::Value =
        serde_json::from_slice(&serde_json::to_vec(&data.portfolio).unwrap()).unwrap();
    let book = &good["books"][0];
    let changed = |path: &str, value: serde_json::Value| {
        let mut bad = good.clone();
        *bad.pointer_mut(path).unwrap() = value;
        bad
    };
    let mut swapped = book["contents"]["positions"].clone();
    swapped.as_array_mut().unwrap().reverse();
    let cases = [
        changed("/books/0/scope/account", "ACC-0002".into()),
        changed("/books", serde_json::json!([])),
        changed("/books/0/revision", 1.into()),
        changed("/books/0/contents/cash", serde_json::json!([])),
        changed(
            "/books/0/contents/cash",
            serde_json::json!([book["contents"]["cash"][0], book["contents"]["cash"][0]]),
        ),
        changed("/books/0/contents/positions", swapped),
        changed("/books/0/contents/positions/0/quantity", "5".into()),
        changed("/books/0/contents/positions/0/lots", 9.into()),
        changed("/books/0/contents/lots/0/quantity", "0".into()),
    ];
    let mut target = node(2, 8);
    for (index, bad) in cases.into_iter().enumerate() {
        let mut other = source.empty_data();
        let snapshot = source.snapshot(STREAM, MANIFEST, &mut other).unwrap();
        let mut document = serde_json::to_value(snapshot).unwrap();
        document["state"]["portfolio"] = bad;
        let snapshot = serde_json::from_str(&document.to_string()).unwrap();
        assert!(
            matches!(
                target.restore(STREAM, MANIFEST, &snapshot),
                Err(RestoreError::Partition {
                    engine: Engine::Portfolio
                })
            ),
            "case {index}"
        );
        assert_eq!(committed(&target).4, 0, "case {index}");
    }
    // A book with less room refuses what a larger one saved.
    let mut scratch = vec![0; bytes.len()];
    let snapshot = decode_snapshot(codec(), &bytes[..len], &mut scratch).unwrap();
    assert!(node(1, 8).restore(STREAM, MANIFEST, &snapshot).is_err());
}
