//! Exercise publication through the private driver while public startup still refuses it.

use super::*;
use contracts::{DataDefect, Envelope, Event, NodeData};
use journal::{Append, Appended, Destination, Obligation, Record, Turn};
use node::{DataFact, Fact, InputData, MarketData, OutputData};
use serde_json::Value;

async fn publishing() -> (Database, tempfile::TempDir, Value) {
    let (db, secrets, mut doc) = data_only().await;
    doc["publication"] = json!({
        "relay": doc["node"]["writer"], "urls": ["nats://127.0.0.1:4222"],
        "publisher": "example", "subject": "data.example"
    });
    (db, secrets, doc)
}

pub(super) fn bar(
    open: i64,
    close: i64,
    received: i64,
    generation: u32,
    sequence: u64,
) -> data_engine::Observation {
    bar_at(open, close, received, generation, sequence, "10.25")
}

/// The same bar, which closed at the price `last`.
pub(super) fn bar_at(
    open: i64,
    close: i64,
    received: i64,
    generation: u32,
    sequence: u64,
    last: &str,
) -> data_engine::Observation {
    let above = last.parse::<rust_decimal::Decimal>().unwrap() > rust_decimal::Decimal::from(11);
    let high = if above { last } else { "11" };
    let InputData(Input::Market(MarketData::Observation(observation))) = serde_json::from_value(json!({
        "market": {"observation": {
            "value": {"bar": [{
                "header": {"source": 1, "instrument": "ACME", "event_time": close, "receive_time": received},
                "open_time": open, "open": "10", "high": high, "low": "9", "close": last, "volume": "5"
            }, 1]},
            "revision": 1, "generation": generation, "sequence": sequence
        }}
    }))
    .unwrap() else {
        unreachable!()
    };
    observation
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn history_refusal_timer_and_recovery_publish_each_output_in_record_order() {
    let (mut db, _secrets, doc) = publishing().await;
    let config = load(&doc);
    let now = 144_000_000_000_001;
    let manual = Arc::new(Manual(AtomicI64::new(now)));
    let clock = SharedClock(manual.clone());
    let mut driver = Driver::restore(&config, clock, vec![]).await.unwrap();
    let mut idle = Sources::default();
    applied(driver.runner.turn(&mut idle).await.unwrap(), 10);

    // History arrives at the second close. Its last bar starts a new generation.
    let first = bar(32_400_000_000_000, 57_600_000_000_000, now, 1, 1);
    let second = bar(118_800_000_000_000, 144_000_000_000_000, now, 2, 2);
    let mut feed = Feed::new(1);
    let external = |market| External::new(SourceTag::new(1), None, Input::Market(market)).unwrap();
    feed.inputs = VecDeque::from([
        external(MarketData::Observation(first)),
        external(MarketData::Recovery(second)),
        external(MarketData::Observation(second)),
    ]);
    for _ in 0..3 {
        applied(driver.runner.turn(&mut feed).await.unwrap(), 1);
    }

    let late = 230_402_000_000_000;
    for due in [144_002_000_000_000, late] {
        manual.0.store(due, Ordering::SeqCst);
        applied(driver.runner.turn(&mut idle).await.unwrap(), 10);
    }
    let third = bar(205_200_000_000_000, 230_400_000_000_000, late, 3, 3);
    feed.inputs.push_back(external(MarketData::Recovery(third)));
    applied(driver.runner.turn(&mut feed).await.unwrap(), 1);
    driver.runner.into_journal().close().await.unwrap();

    check_outbox(&config, &mut db, [first, second, third]).await;
    db.close().await;
}

async fn check_outbox(config: &Config, db: &mut Database, bars: [data_engine::Observation; 3]) {
    let mut reader = config
        .open_reader(PgConnection::connect(db.url("writer").as_str()).await.unwrap())
        .await
        .unwrap();
    let mut expected = Vec::new();
    let mut obligations = Vec::new();
    while let Some(page) = reader.next_page().await.unwrap() {
        for turn in page {
            for output in turn.outputs() {
                let seq = i64::try_from(output.seq().get()).unwrap();
                if let OutputData::Fact(Fact::Data(fact)) = output.payload() {
                    obligations.push((seq, 3, true));
                    expected.push((
                        journal_postgres::event_id(output.stream_id(), output.seq()).unwrap(),
                        output.now().unix_nanos().div_euclid(1_000_000),
                        *fact,
                        matches!(turn.input().payload().0, Input::Timer(_)),
                    ));
                } else if matches!(output.payload(), OutputData::Notice(_)) {
                    obligations.push((seq, 2, false));
                }
            }
        }
    }
    reader.close().await.unwrap();
    let stored: Vec<(i64, i32, bool)> =
        sqlx::query_as("SELECT seq, destination, projected FROM journal_obligation ORDER BY seq")
            .fetch_all(&mut db.owner)
            .await
            .unwrap();
    assert_eq!(stored, obligations);
    let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT id, subject, payload, sent_at IS NULL AND attempts = 0 FROM outbox ORDER BY seq",
    )
    .fetch_all(&mut db.owner)
    .await
    .unwrap();
    assert_eq!(rows.len(), expected.len());
    let mut admissions = Vec::new();
    let mut recoveries = Vec::new();
    let mut duplicate = false;
    let mut missed = false;
    for ((id, subject, payload, untouched), (key, time, fact, timer)) in rows.into_iter().zip(expected) {
        let envelope = Envelope::decode(payload.as_bytes()).unwrap();
        assert!(untouched);
        assert_eq!(id, key.as_str());
        assert_eq!(envelope.id, key);
        assert_eq!(envelope.source.as_str(), "example");
        assert_eq!(envelope.subject.as_str(), "data.example");
        assert_eq!(subject, envelope.subject.as_str());
        assert_eq!(envelope.occurred_at_ms, time);
        let Event::NodeData(data) = envelope.event else {
            panic!("expected node.data")
        };
        check_fact(fact, &data);
        if let DataFact::Admitted(a) = fact {
            admissions.push(a.observation);
        }
        if let DataFact::Recovered(r) = fact {
            recoveries.push((r.generation, r.sequence));
        }
        duplicate |= matches!(
            data,
            NodeData::Refused {
                reason: contracts::DataRefusal::DuplicateData,
                ..
            }
        );
        missed |= timer
            && matches!(data, NodeData::Quality { defects, .. } if defects.contains(&DataDefect::MissingBar));
    }
    assert_eq!(admissions, bars);
    assert_eq!(recoveries, [(2, 2), (3, 3)]);
    assert!(duplicate && missed);
}

fn check_fact(fact: DataFact, data: &NodeData) {
    let key = contracts::DataStream {
        source: 1,
        instrument: ids::InstrumentId::new("ACME").unwrap(),
        kind: contracts::StreamKind::Bar { interval: 1 },
    };
    let defects = |set: data_engine::Defects| {
        if set.is_empty() {
            vec![]
        } else {
            assert_eq!(set, data_engine::Defects::MISSING_BAR);
            vec![DataDefect::MissingBar]
        }
    };
    let expected = match fact {
        DataFact::Admitted(a) => {
            let obs = a.observation;
            let data_engine::Value::Bar(bar, _) = obs.value else {
                unreachable!()
            };
            NodeData::Admitted {
                sample: contracts::StreamObservation::new(
                    key,
                    contracts::Observation::Bar {
                        open_time_ns: bar.open_time.unix_nanos(),
                        open: "10".into(),
                        high: "11".into(),
                        low: "9".into(),
                        close: "10.25".into(),
                        volume: "5".into(),
                    },
                )
                .unwrap(),
                revision: 1,
                generation: obs.generation,
                sequence: obs.sequence,
                event_time_ns: bar.header.event_time.unix_nanos(),
                receive_time_ns: bar.header.receive_time.unix_nanos(),
                continuity: contracts::Continuity::IngressCounter,
                freshness: serde_json::from_value(json!(a.freshness.wire_name())).unwrap(),
                defects: defects(a.defects),
                missing: None,
            }
        }
        DataFact::Refused(r) => NodeData::Refused {
            source: 1,
            instrument: key.instrument,
            known_instrument: true,
            position: Some(contracts::StreamPosition {
                generation: 2,
                sequence: 2,
            }),
            reason: serde_json::from_value(json!(r.reason.wire_name())).unwrap(),
        },
        DataFact::Quality(q) => NodeData::Quality {
            stream: key,
            freshness: serde_json::from_value(json!(q.freshness.wire_name())).unwrap(),
            defects: defects(q.defects),
            missing: None,
        },
        DataFact::Recovered(r) => NodeData::Recovered {
            stream: key,
            generation: r.generation,
            sequence: r.sequence,
            cleared: defects(r.cleared),
        },
        DataFact::Accepted(_) | DataFact::Rejected(_) => panic!("unexpected local fact"),
    };
    assert_eq!(*data, expected);
}

async fn counts(db: &mut Database) -> (i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT committed_end, (SELECT count(*) FROM journal_turn),
         (SELECT count(*) FROM inbox_receipt), (SELECT count(*) FROM journal_obligation),
         (SELECT count(*) FROM outbox) FROM journal_stream",
    )
    .fetch_one(&mut db.owner)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn bad_mapping_rolls_back_even_a_previous_row_and_retry_after_lost_reply_is_unique() {
    let (mut db, _secrets, doc) = publishing().await;
    let config = load(&doc);
    let codec = Codec::new(config.runtime().unwrap().0.limits);
    let mut writer = store::open(store::connect(&config).await.unwrap(), &config, codec)
        .await
        .unwrap();
    let receipts = [journal_postgres::InputReceipt {
        index: 0,
        reference: inbox::ReceiptRef([7; 16]),
        delivery: inbox::Delivery {
            source: &contracts::Source::new("feed").unwrap(),
            delivery_id: &contracts::EventId::new("revision").unwrap(),
            payload: b"revision",
        },
    }];
    let source = SourceTag::new(1);
    let instrument = ids::InstrumentId::new("ACME").unwrap();
    let revision = MarketData::InstrumentRevision {
        instrument,
        revision: 3,
    };
    let input = Record::input(
        config.manifest.stream_id(),
        RecordSeq::new(1).unwrap(),
        Timestamp::from_unix_nanos(1),
        source,
        Some(journal_postgres::source_key(receipts[0].reference).unwrap()),
        InputData(Input::Market(revision)),
    )
    .unwrap();
    let refused = OutputData::<CommandData>::Fact(Fact::Data(DataFact::Refused(data_engine::Rejection {
        reason: data_engine::Refusal::UnknownRevision,
        source,
        instrument,
        known_instrument: true,
        position: None,
    })));
    let owed = |seq| Obligation {
        seq,
        destination: Destination(3),
    };
    let local = OutputData::<CommandData>::Fact(Fact::Data(DataFact::Accepted(revision)));
    for bad in [json!({"unknown":true}), serde_json::to_value(local).unwrap()] {
        let first = Record::output(&input, 0, source, json!(refused)).unwrap();
        let second = Record::output(&input, 1, source, bad).unwrap();
        let obligations = [owed(first.seq()), owed(second.seq())];
        let turns = [Turn::new(
            config.manifest.manifest_id(),
            input.clone(),
            vec![first, second],
            Disposition::Applied,
        )
        .unwrap()];
        let append = Append {
            expected_end: RecordSeq::BEFORE_FIRST,
            turns: &turns,
            obligations: &obligations,
        };
        assert!(matches!(
            writer.append_with_receipts(append, &receipts).await,
            Err(journal_postgres::Error::Store(StoreError::InvalidObligations))
        ));
        assert_eq!(counts(&mut db).await, (0, 0, 0, 0, 0));
    }

    let first = Record::output(&input, 0, source, refused).unwrap();
    let end = first.seq();
    let turns = [Turn::new(
        config.manifest.manifest_id(),
        input,
        vec![first],
        Disposition::Applied,
    )
    .unwrap()];
    let obligations = [owed(end)];
    let append = || Append {
        expected_end: RecordSeq::BEFORE_FIRST,
        turns: &turns,
        obligations: &obligations,
    };
    // Discard the commit reply. Resolve the outcome from the durable record on a fresh session.
    let _ = writer.append_with_receipts(append(), &receipts).await;
    writer.close().await.unwrap();
    let mut writer = store::open(store::connect(&config).await.unwrap(), &config, codec)
        .await
        .unwrap();
    let document = writer.turn_for_output(end).await.unwrap();
    assert_eq!(
        node::decode_turn::<CommandData>(codec, &document, &mut vec![0; document.len()]).unwrap(),
        turns[0]
    );
    assert_eq!(counts(&mut db).await, (2, 1, 1, 1, 1));
    assert_eq!(
        writer.append_with_receipts(append(), &receipts).await.unwrap(),
        Appended::Retried { end }
    );
    assert_eq!(counts(&mut db).await, (2, 1, 1, 1, 1));
    writer.close().await.unwrap();
    db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn publication_is_fixed_when_the_stream_is_written() {
    for enabled in [false, true] {
        let (mut db, _secrets, published) = publishing().await;
        let mut local = published.clone();
        local.as_object_mut().unwrap().remove("publication");
        let (original, changed) = if enabled {
            (&published, &local)
        } else {
            (&local, &published)
        };
        let close = 57_600_000_000_000;
        let clock = SharedClock(Arc::new(Manual(AtomicI64::new(close))));
        let mut driver = Driver::restore(&load(original), clock.clone(), vec![])
            .await
            .unwrap();
        applied(driver.runner.turn(&mut Sources::default()).await.unwrap(), 10);
        let sample = bar(32_400_000_000_000, close, close, 1, 1);
        let mut feed = Feed::new(1);
        feed.inputs =
            VecDeque::from([
                External::new(feed.tag, None, Input::Market(MarketData::Observation(sample))).unwrap(),
            ]);
        applied(driver.runner.turn(&mut feed).await.unwrap(), 1);
        driver.runner.into_journal().close().await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox")
            .fetch_one(&mut db.owner)
            .await
            .unwrap();
        assert_eq!(rows, i64::from(enabled));
        let before = stored(&mut db.owner).await;
        let mut alternatives = vec![changed.clone()];
        if enabled {
            for (field, value) in [("subject", "data.other"), ("publisher", "other")] {
                let mut rerouted = published.clone();
                rerouted["publication"][field] = json!(value);
                alternatives.push(rerouted);
            }
        }
        for doc in alternatives {
            assert!(matches!(
                Driver::restore(&load(&doc), clock.clone(), vec![]).await,
                Err(Error::ManifestMismatch)
            ));
            assert_eq!(stored(&mut db.owner).await, before);
        }
        db.close().await;
    }
}
