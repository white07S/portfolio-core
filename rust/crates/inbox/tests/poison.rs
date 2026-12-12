use contracts::{EventId, Source};
use inbox::{
    Admission, Delivery, Poison, PoisonError, PoisonHandler, PoisonReason, Receipt, ReceiptRef,
    ReceiptTransaction, Recorded, acknowledge_after_commit, admit, park_and_alert, record,
};
use std::{
    future::Future,
    num::NonZeroU32,
    pin::pin,
    task::{Context, Poll, Waker},
};

#[derive(Default)]
struct Handler {
    parked: Vec<(String, String, Vec<u8>, PoisonReason)>,
    pending: bool,
    alerts: usize,
    fail_park: bool,
    fail_alert: bool,
    pause_alert: bool,
}
impl PoisonHandler for Handler {
    type Error = &'static str;
    async fn park(&mut self, poison: Poison<'_>) -> Result<(), Self::Error> {
        if self.fail_park {
            return Err("store unavailable");
        }
        let row = (
            poison.delivery.source.to_string(),
            poison.delivery.delivery_id.to_string(),
            poison.delivery.payload.to_vec(),
            poison.reason,
        );
        if !self.parked.contains(&row) {
            self.parked.push(row);
        }
        self.pending = true;
        Ok(())
    }
    async fn alert(&mut self, _: Poison<'_>) -> Result<(), Self::Error> {
        assert!(self.pending, "alert must follow durable parking");
        if self.pause_alert {
            std::future::pending::<()>().await;
        }
        if self.fail_alert {
            return Err("hook unavailable");
        }
        self.alerts = self.alerts.saturating_add(1);
        self.pending = false;
        Ok(())
    }
}
#[allow(clippy::panic, reason = "a pending fake future fails the test")]
fn ready<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("fake unexpectedly pending"),
    }
}
const VALID: &[u8] = br#"{"id":"event-1","source":"example-feed","subject":"events.orders","occurred_at_ms":0,"type":"order.acknowledged","version":2,"data":{"venue":"example-venue","account":"ACC-0001","client_order_id":"ord-1"}}"#;

// Models only the existing-receipt branch. Transaction rollback/visibility is covered by
// receipts.rs; this stub checks the handoff from conflict detection to poison handling.
struct ExistingReceipt(Receipt<&'static str>);

impl ReceiptTransaction<&'static str> for ExistingReceipt {
    type Error = ();

    async fn insert(
        &mut self,
        _: Delivery<'_>,
        _: ReceiptRef,
        _: &'static str,
    ) -> Result<Option<Receipt<&'static str>>, Self::Error> {
        Ok(Some(self.0.clone()))
    }
}

#[test]
fn a_decodable_conflict_is_parked_and_alerted_without_exhausting_retries() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let changed = String::from_utf8(VALID.to_vec())
        .unwrap()
        .replace("ord-1", "ord-2");
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: changed.as_bytes(),
    };
    let original = Receipt {
        reference: ReceiptRef([1; 16]),
        payload: VALID.to_vec(),
        result: "Applied",
    };
    let mut handler = Handler::default();
    assert!(matches!(
        ready(admit(input, 0, NonZeroU32::new(3).unwrap(), &mut handler)),
        Ok(Admission::Ready(_))
    ));
    assert!(handler.parked.is_empty());
    let mut transaction = ExistingReceipt(original.clone());
    assert_eq!(
        ready(record(&mut transaction, input, ReceiptRef([2; 16]), "candidate")),
        Ok(Recorded::Conflict {
            original: original.reference
        })
    );
    assert_eq!(transaction.0, original);
    drop(transaction); // The real adapter must roll back before parking.

    let poison = Poison {
        delivery: input,
        reason: PoisonReason::ConflictingDuplicate,
    };
    let mut acknowledged = false;
    // Both failures must prevent acknowledgement; a retry retains just one exact payload.
    handler.fail_park = true;
    let error = ready(acknowledge_after_commit(
        park_and_alert(poison, &mut handler),
        |_| {
            acknowledged = true;
            std::future::ready(Ok::<_, ()>(()))
        },
    ));
    assert_eq!(
        error,
        Err(inbox::AcknowledgeError::Commit(PoisonError::Park(
            "store unavailable"
        )))
    );
    assert!(!acknowledged);
    assert!(handler.parked.is_empty());
    assert_eq!(handler.alerts, 0);

    handler.fail_park = false;
    handler.fail_alert = true;
    let error = ready(acknowledge_after_commit(
        park_and_alert(poison, &mut handler),
        |_| {
            acknowledged = true;
            std::future::ready(Ok::<_, ()>(()))
        },
    ));
    assert_eq!(
        error,
        Err(inbox::AcknowledgeError::Commit(PoisonError::Alert(
            "hook unavailable"
        )))
    );
    assert!(!acknowledged);
    assert!(handler.pending);
    assert_eq!(handler.alerts, 0);

    handler.fail_alert = false;
    ready(acknowledge_after_commit(
        park_and_alert(poison, &mut handler),
        |_| {
            acknowledged = true;
            std::future::ready(Ok::<_, ()>(()))
        },
    ))
    .unwrap();
    assert!(acknowledged);
    assert_eq!(
        handler.parked,
        [(
            source.to_string(),
            id.to_string(),
            changed.into_bytes(),
            PoisonReason::ConflictingDuplicate
        )]
    );
    assert_eq!(handler.alerts, 1);
    assert!(!handler.pending);
}

#[test]
fn cancelled_conflict_alert_leaves_bytes_and_obligation_for_retry() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let poison = Poison {
        delivery: Delivery {
            source: &source,
            delivery_id: &id,
            payload: VALID,
        },
        reason: PoisonReason::ConflictingDuplicate,
    };
    let mut handler = Handler {
        pause_alert: true,
        ..Handler::default()
    };
    let mut acknowledged = false;
    {
        let pending = acknowledge_after_commit(park_and_alert(poison, &mut handler), |_| {
            acknowledged = true;
            std::future::ready(Ok::<_, ()>(()))
        });
        assert!(
            pin!(pending)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    assert!(!acknowledged);
    assert_eq!(
        handler.parked,
        [(
            source.to_string(),
            id.to_string(),
            VALID.to_vec(),
            PoisonReason::ConflictingDuplicate
        )]
    );
    assert!(handler.pending);
    assert_eq!(handler.alerts, 0);
    handler.pause_alert = false;
    ready(park_and_alert(poison, &mut handler)).unwrap();
    assert_eq!(handler.parked.len(), 1);
    assert!(!handler.pending);
    assert_eq!(handler.alerts, 1);
}

#[test]
fn poison_is_retained_and_alerted_before_returning_parked() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let unknown_version = String::from_utf8(VALID.to_vec())
        .unwrap()
        .replace("\"version\":2", "\"version\":3");
    let unknown_type = String::from_utf8(VALID.to_vec())
        .unwrap()
        .replace("order.acknowledged", "future.event");
    for (payload, failures, reason) in [
        (b"not json".as_slice(), 0, PoisonReason::Undecodable),
        (unknown_version.as_bytes(), 0, PoisonReason::UnknownVersion),
        (unknown_type.as_bytes(), 0, PoisonReason::UnknownType),
        (VALID, 3, PoisonReason::MaxDeliveries),
        (VALID, u32::MAX, PoisonReason::MaxDeliveries),
    ] {
        let mut handler = Handler::default();
        let input = Delivery {
            source: &source,
            delivery_id: &id,
            payload,
        };
        assert!(
            matches!(ready(admit(input, failures, NonZeroU32::new(3).unwrap(), &mut handler)), Ok(Admission::Parked(r)) if r == reason)
        );
        assert_eq!(
            handler.parked,
            [(source.to_string(), id.to_string(), payload.to_vec(), reason)]
        );
        assert_eq!(handler.alerts, 1);
        assert!(!handler.pending);
    }
}

#[test]
fn a_valid_last_allowed_attempt_is_admitted_without_parking() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let mut handler = Handler::default();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: VALID,
    };
    assert!(matches!(
        ready(admit(input, 2, NonZeroU32::new(3).unwrap(), &mut handler)),
        Ok(Admission::Ready(_))
    ));
    assert!(handler.parked.is_empty());
    assert_eq!(handler.alerts, 0);
}

#[test]
fn failed_parking_never_alerts_and_failed_alert_is_retryable_without_losing_bytes() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: b"bad bytes",
    };
    let max = NonZeroU32::new(1).unwrap();
    let mut handler = Handler {
        fail_park: true,
        ..Handler::default()
    };
    assert!(matches!(
        ready(admit(input, 0, max, &mut handler)),
        Err(PoisonError::Park("store unavailable"))
    ));
    assert!(handler.parked.is_empty());
    assert_eq!(handler.alerts, 0);
    handler.fail_park = false;
    handler.fail_alert = true;
    assert!(matches!(
        ready(admit(input, 0, max, &mut handler)),
        Err(PoisonError::Alert("hook unavailable"))
    ));
    assert_eq!(handler.parked.len(), 1);
    assert!(handler.pending);
    handler.fail_alert = false;
    assert!(matches!(
        ready(admit(input, 0, max, &mut handler)),
        Ok(Admission::Parked(_))
    ));
    assert_eq!(handler.parked.len(), 1);
    assert_eq!(handler.alerts, 1);
    // The same external key carrying different poison bytes must not disappear.
    ready(admit(
        Delivery {
            payload: b"other bad bytes",
            ..input
        },
        0,
        max,
        &mut handler,
    ))
    .unwrap();
    assert_eq!(handler.parked.len(), 2);
}

#[test]
fn cancellation_after_parking_leaves_an_alert_recoverable_without_redelivery() {
    let source = Source::new("example-feed").unwrap();
    let id = EventId::new("event-1").unwrap();
    let input = Delivery {
        source: &source,
        delivery_id: &id,
        payload: b"bad bytes",
    };
    let mut handler = Handler {
        pause_alert: true,
        ..Handler::default()
    };
    {
        let pending = admit(input, 0, NonZeroU32::new(1).unwrap(), &mut handler);
        assert!(
            pin!(pending)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    assert_eq!(handler.parked.len(), 1);
    assert!(handler.pending);
    assert_eq!(handler.alerts, 0);
    // Recovery drains the durable pending obligation without needing broker redelivery.
    handler.pause_alert = false;
    ready(handler.alert(Poison {
        delivery: input,
        reason: PoisonReason::Undecodable,
    }))
    .unwrap();
    assert!(!handler.pending);
    assert_eq!(handler.alerts, 1);
}
