use std::{
    collections::BTreeMap,
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

use contracts::{EventId, Source};
use inbox::{
    AcknowledgeError, Delivery, Receipt, ReceiptRef, ReceiptTransaction, Recorded, acknowledge_after_commit,
    record,
};

// A transaction fake: dropping it discards all staged writes; commit publishes them together.
// This models visibility and crash points, not disk sync or PostgreSQL locking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Database {
    receipts: BTreeMap<(Source, EventId), Receipt<&'static str>>,
    effects: Vec<&'static str>,
}
struct Transaction<'a> {
    durable: &'a mut Database,
    staged: Database,
}
impl Database {
    fn transaction(&mut self) -> Transaction<'_> {
        let staged = self.clone();
        Transaction {
            durable: self,
            staged,
        }
    }
}
impl Transaction<'_> {
    async fn commit(self, fail: bool, lose_reply: bool) -> Result<(), &'static str> {
        if fail {
            return Err("unavailable");
        }
        *self.durable = self.staged;
        if lose_reply {
            return Err("unknown outcome");
        }
        Ok(())
    }
}
impl ReceiptTransaction<&'static str> for Transaction<'_> {
    type Error = &'static str;
    async fn insert(
        &mut self,
        delivery: Delivery<'_>,
        reference: ReceiptRef,
        result: &'static str,
    ) -> Result<Option<Receipt<&'static str>>, Self::Error> {
        let key = (delivery.source.clone(), delivery.delivery_id.clone());
        if let Some(original) = self.staged.receipts.get(&key) {
            return Ok(Some(original.clone()));
        }
        if self.staged.receipts.values().any(|r| r.reference == reference) {
            return Err("reference collision");
        }
        self.staged.receipts.insert(
            key,
            Receipt {
                reference,
                payload: delivery.payload.to_vec(),
                result,
            },
        );
        Ok(None)
    }
}
#[allow(clippy::panic, reason = "a pending fake future fails the test")]
fn ready<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the deterministic fake must complete without waiting"),
    }
}
const FIRST: ReceiptRef = ReceiptRef([1; 16]);
const RETRY: ReceiptRef = ReceiptRef([2; 16]);

#[test]
fn redelivery_returns_original_result_and_applies_once() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: b"original bytes",
    };
    let mut db = Database::default();
    let mut acknowledgements = vec![];
    for (reference, proposed) in [(FIRST, "Applied"), (RETRY, "new candidate")] {
        let mut tx = db.transaction();
        let result = match ready(record(&mut tx, input, reference, proposed)).unwrap() {
            Recorded::Inserted { reference } => {
                assert_eq!(reference, FIRST);
                tx.staged.effects.push("effect");
                proposed
            }
            Recorded::Duplicate { reference, result } => {
                assert_eq!(reference, FIRST);
                result
            }
            Recorded::Conflict { .. } => panic!("identical input conflicted"),
        };
        ready(acknowledge_after_commit(
            async {
                tx.commit(false, false).await?;
                Ok::<_, &str>(result)
            },
            |result| {
                acknowledgements.push(result);
                std::future::ready(Ok::<_, &str>(()))
            },
        ))
        .unwrap();
    }
    assert_eq!(db.receipts.len(), 1);
    assert_eq!(db.effects, ["effect"]);
    assert_eq!(acknowledgements, ["Applied", "Applied"]);
}

#[test]
fn conflicting_bytes_stop_without_overwriting_original() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: b"original",
    };
    let mut db = Database::default();
    let mut tx = db.transaction();
    ready(record(&mut tx, input, FIRST, "Applied")).unwrap();
    ready(tx.commit(false, false)).unwrap();
    let original = db.clone();
    let mut tx = db.transaction();
    assert_eq!(
        ready(record(
            &mut tx,
            Delivery {
                payload: b"changed",
                ..input
            },
            RETRY,
            "new result"
        )),
        Ok(Recorded::Conflict { original: FIRST })
    );
    drop(tx);
    assert_eq!(db, original);
}

#[test]
fn crash_before_commit_discards_receipt_and_effect() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: b"original",
    };
    let mut db = Database::default();
    let mut tx = db.transaction();
    ready(record(&mut tx, input, FIRST, "Applied")).unwrap();
    tx.staged.effects.push("effect");
    drop(tx);
    assert_eq!(db, Database::default());
    let mut tx = db.transaction();
    assert_eq!(
        ready(record(&mut tx, input, RETRY, "Applied")),
        Ok(Recorded::Inserted { reference: RETRY })
    );
}

#[test]
fn crash_after_commit_and_unknown_commit_reply_both_redeliver_original() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: b"original",
    };
    for lose_reply in [false, true] {
        let mut db = Database::default();
        let mut tx = db.transaction();
        ready(record(
            &mut tx,
            input,
            FIRST,
            "NotApplied: retained for reconciliation",
        ))
        .unwrap();
        tx.staged.effects.push("hold");
        let committed = ready(tx.commit(false, lose_reply));
        assert_eq!(committed.is_err(), lose_reply);
        // Process dies here, without acknowledging. Redelivery uses a new proposed result.
        let mut tx = db.transaction();
        assert_eq!(
            ready(record(&mut tx, input, RETRY, "Applied")),
            Ok(Recorded::Duplicate {
                reference: FIRST,
                result: "NotApplied: retained for reconciliation",
            })
        );
        ready(tx.commit(false, false)).unwrap();
        assert_eq!(db.effects, ["hold"]);
        assert_eq!(db.receipts.len(), 1);
    }
}

#[test]
fn source_scopes_identity_and_reference_collisions_are_errors() {
    let one = Source::new("feed-one").unwrap();
    let two = Source::new("feed-two").unwrap();
    let id = EventId::new("x".repeat(256)).unwrap();
    let input = Delivery {
        source: &one,
        delivery_id: &id,
        payload: b"bytes",
    };
    let mut db = Database::default();
    let mut tx = db.transaction();
    ready(record(&mut tx, input, FIRST, "one")).unwrap();
    assert_eq!(
        ready(record(
            &mut tx,
            Delivery {
                source: &two,
                ..input
            },
            FIRST,
            "two"
        )),
        Err("reference collision")
    );
    assert_eq!(
        ready(record(
            &mut tx,
            Delivery {
                source: &two,
                ..input
            },
            RETRY,
            "two"
        )),
        Ok(Recorded::Inserted { reference: RETRY })
    );
    ready(tx.commit(false, false)).unwrap();
    assert_eq!(db.receipts.len(), 2);
    assert_eq!(std::mem::size_of::<ReceiptRef>(), 16);
}

#[test]
fn failed_commit_never_acknowledges_and_failed_ack_keeps_commit() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: b"bytes",
    };
    for (fail, lose_reply) in [(true, false), (false, true), (false, false)] {
        let mut db = Database::default();
        let mut tx = db.transaction();
        ready(record(&mut tx, input, FIRST, "Applied")).unwrap();
        tx.staged.effects.push("effect");
        let mut ack_called = false;
        let outcome = ready(acknowledge_after_commit(tx.commit(fail, lose_reply), |_| {
            ack_called = true;
            std::future::ready(Err("ack lost"))
        }));
        assert_eq!(ack_called, !fail && !lose_reply);
        assert_eq!(db.effects.is_empty(), fail);
        assert_eq!(db.receipts.is_empty(), fail);
        assert_eq!(
            outcome,
            Err(if fail {
                AcknowledgeError::Commit("unavailable")
            } else if lose_reply {
                AcknowledgeError::Commit("unknown outcome")
            } else {
                AcknowledgeError::Acknowledge("ack lost")
            })
        );
    }
}

#[test]
fn pending_commit_cannot_construct_an_acknowledgement() {
    let mut called = false;
    {
        let pending = acknowledge_after_commit(std::future::pending::<Result<(), ()>>(), |_| {
            called = true;
            std::future::ready(Ok::<_, ()>(()))
        });
        assert!(
            pin!(pending)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        // Cancel while commit is pending: the ack closure must never have run.
    }
    assert!(!called);
}
