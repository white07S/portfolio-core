#![allow(clippy::unwrap_used, reason = "test fixture helpers fail by panicking")]

use clock::Timestamp;
use ids::{AccountId, InstrumentId};
use journal::{
    BuildId, Codec, CodecError, Disposition, Invalid, Limits, MAX_MESSAGE_BYTES, Manifest, ManifestData,
    ManifestId, Record, RecordKind, RecordSeq, Snapshot, SourceKey, StreamId, Turn, TurnId,
};
use market_data::SourceTag;
use proptest::prelude::*;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Message {
    #[serde(rename = "start")]
    Start,
    #[serde(rename = "price")]
    Price {
        instrument: InstrumentId,
        #[serde(with = "journal::wire::decimal")]
        amount: Decimal,
    },
    // A storage-codec boundary fixture, not a node message.
    #[serde(rename = "text")]
    Text { text: String },
}

fn codec() -> Codec {
    Codec::new(Limits::new(4, 4096, 8192).unwrap())
}
fn input() -> Record<Message> {
    Record::input(
        StreamId::new([1; 16]),
        RecordSeq::FIRST,
        Timestamp::from_unix_nanos(-1),
        SourceTag::new(7),
        Some(SourceKey::new("receipt-1").unwrap()),
        Message::Start,
    )
    .unwrap()
}
fn turn() -> Turn<Message, Message> {
    let input = input();
    let output = Record::output(
        &input,
        0,
        SourceTag::new(8),
        Message::Price {
            instrument: InstrumentId::new("EXAMPLE").unwrap(),
            amount: Decimal::new(2500, 2),
        },
    )
    .unwrap();
    Turn::new(
        ManifestId::new([2; 16]),
        input,
        vec![output],
        Disposition::Applied,
    )
    .unwrap()
}
fn record_value() -> Value {
    serde_json::to_value(input()).unwrap()
}
fn rejects_record(value: &Value) {
    assert!(
        codec()
            .decode_record::<Message>(&serde_json::to_vec(value).unwrap())
            .is_err(),
        "{value}"
    );
}
fn rejects_turn(value: &Value) {
    assert!(
        codec()
            .decode_turn::<Message, Message>(&serde_json::to_vec(value).unwrap())
            .is_err(),
        "{value}"
    );
}

#[test]
fn positions_are_checked_and_reservations_cannot_wrap() {
    assert_eq!(RecordSeq::new(0), Ok(RecordSeq::BEFORE_FIRST));
    assert_eq!(RecordSeq::BEFORE_FIRST.next(), Ok(RecordSeq::FIRST));
    assert_eq!(RecordSeq::new(i64::MAX as u64), Ok(RecordSeq::MAX));
    assert_eq!(RecordSeq::new(u64::MAX), Err(Invalid::Position));
    assert_eq!(RecordSeq::MAX.next(), Err(Invalid::Exhausted));
    assert_eq!(RecordSeq::FIRST.checked_add(u64::MAX), Err(Invalid::Exhausted));
    let almost = RecordSeq::new((i64::MAX as u64) - 2).unwrap();
    assert_eq!(almost.checked_add(2), Ok(RecordSeq::MAX));
    assert_eq!(almost.checked_add(3), Err(Invalid::Exhausted));
    assert_eq!(TurnId::new(RecordSeq::BEFORE_FIRST), Err(Invalid::ZeroPosition));
    assert!(serde_json::from_str::<RecordSeq>("9223372036854775808").is_err());
    assert!(serde_json::from_str::<TurnId>("0").is_err());
    assert!(
        Record::input(
            StreamId::new([0; 16]),
            RecordSeq::BEFORE_FIRST,
            Timestamp::from_unix_nanos(0),
            SourceTag::new(0),
            None,
            Message::Start
        )
        .is_err()
    );
    assert!(Record::output(&input(), u64::MAX, SourceTag::new(0), Message::Start).is_err());
}

#[test]
fn record_encoding_is_explicit_stable_and_nanosecond_exact() {
    let mut buffer = [0; MAX_MESSAGE_BYTES];
    let len = codec().encode_record(&input(), &mut buffer).unwrap();
    assert_eq!(
        std::str::from_utf8(&buffer[..len]).unwrap(),
        concat!(
            "{\"format_version\":1,\"message_version\":3,\"kind\":\"input\",",
            "\"stream_id\":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],\"seq\":1,\"turn_id\":1,",
            "\"cause_seq\":null,\"output_index\":null,\"now\":-1,\"source\":7,",
            "\"source_key\":\"receipt-1\",\"payload\":\"start\"}"
        )
    );
    assert_eq!(codec().decode_record::<Message>(&buffer[..len]).unwrap(), input());
    for nanos in [i64::MIN, -1, 0, 1, i64::MAX] {
        let mut value = record_value();
        value["now"] = json!(nanos);
        let record: Record<Message> = codec()
            .decode_record(&serde_json::to_vec(&value).unwrap())
            .unwrap();
        assert_eq!(record.now().unix_nanos(), nanos);
    }
}

#[test]
fn turns_keep_the_input_even_without_outputs_and_footer_consumes_no_position() {
    for disposition in [Disposition::Applied, Disposition::NotApplied] {
        for count in 0..=4_u64 {
            let input = input();
            let outputs = (0..count)
                .map(|index| Record::output(&input, index, SourceTag::new(8), Message::Start).unwrap())
                .collect();
            let turn = Turn::new(ManifestId::new([2; 16]), input, outputs, disposition).unwrap();
            assert_eq!(turn.footer().record_count, count + 1);
            assert_eq!(turn.footer().end.get(), count + 1);
            for (index, output) in turn.outputs().iter().enumerate() {
                assert_eq!(output.kind(), RecordKind::Output);
                assert_eq!(output.cause_seq(), Some(turn.input().seq()));
                assert_eq!(output.output_index(), Some(index as u64));
                assert_eq!(output.source_key(), None);
            }
            let mut buffer = vec![0; codec().limits().turn_bytes()];
            let len = codec().encode_turn(&turn, &mut buffer).unwrap();
            assert_eq!(
                codec().decode_turn::<Message, Message>(&buffer[..len]).unwrap(),
                turn
            );
            let output = Record::output(turn.input(), 0, SourceTag::new(0), Message::Start).unwrap();
            assert!(Record::output(&output, 0, SourceTag::new(0), Message::Start).is_err());
        }
    }
}

#[test]
fn every_record_field_is_required_and_duplicates_unknown_fields_tags_versions_fail() {
    let original = record_value();
    for key in original.as_object().unwrap().keys() {
        let mut bad = original.clone();
        bad.as_object_mut().unwrap().remove(key);
        rejects_record(&bad);
    }
    for (field, invalid) in [
        ("format_version", json!(2)),
        ("message_version", json!(0)),
        ("message_version", json!(1)),
        ("message_version", json!(2)),
        ("format_version", json!("1")),
        ("message_version", json!(1.5)),
        ("kind", json!("future")),
        ("future", json!(1)),
        ("seq", json!(0)),
        ("seq", json!(-1)),
        ("seq", json!(u64::MAX)),
        ("seq", json!(2)),
        ("turn_id", json!(0)),
        ("turn_id", json!(2)),
        ("cause_seq", json!(1)),
        ("output_index", json!(0)),
        ("now", json!("0")),
        ("now", json!(u64::MAX)),
        ("source", json!(65536)),
        ("source", json!(-1)),
        ("source_key", json!("")),
        ("source_key", json!("has space")),
        ("source_key", json!("x".repeat(65))),
        ("stream_id", json!([1, 2])),
        ("payload", json!("future")),
        (
            "payload",
            json!({"price":{"instrument":"EXAMPLE","amount":"1","future":0}}),
        ),
    ] {
        let mut bad = original.clone();
        bad[field] = invalid;
        rejects_record(&bad);
    }
    let text = serde_json::to_string(&input()).unwrap();
    for bad in [
        text.replacen('{', "{\"seq\":1,", 1),
        text.replacen('{', "{\"s\\u0065q\":1,", 1),
        format!("{text} null"),
        text.replace(
            "\"start\"",
            "{\"price\":{\"instrument\":\"EXAMPLE\",\"amount\":\"1\",\"amount\":\"2\"}}",
        ),
    ] {
        assert!(codec().decode_record::<Message>(bad.as_bytes()).is_err());
    }
}

#[test]
fn output_metadata_and_turn_framing_are_validated_on_decode() {
    let original = serde_json::to_value(turn()).unwrap();
    for (field, invalid) in [
        ("seq", json!(3)),
        ("cause_seq", json!(null)),
        ("cause_seq", json!(2)),
        ("output_index", json!(null)),
        ("output_index", json!(1)),
        ("source_key", json!("receipt-2")),
        ("turn_id", json!(2)),
        ("kind", json!("input")),
        ("now", json!(0)),
        ("stream_id", json!(vec![3; 16])),
    ] {
        let mut bad = original.clone();
        bad["outputs"][0][field] = invalid;
        rejects_turn(&bad);
    }
    for field in [
        "format_version",
        "kind",
        "manifest_id",
        "input",
        "outputs",
        "footer",
    ] {
        let mut bad = original.clone();
        bad.as_object_mut().unwrap().remove(field);
        rejects_turn(&bad);
    }
    for (field, invalid) in [
        ("record_count", json!(1)),
        ("end", json!(1)),
        ("disposition", json!("future")),
        ("future", json!(0)),
    ] {
        let mut bad = original.clone();
        bad["footer"][field] = invalid;
        rejects_turn(&bad);
    }
    for field in ["record_count", "end", "disposition"] {
        let mut bad = original.clone();
        bad["footer"].as_object_mut().unwrap().remove(field);
        rejects_turn(&bad);
    }
    let mut bad = original.clone();
    bad["future"] = json!(0);
    rejects_turn(&bad);
    let mut bad = original.clone();
    bad["outputs"] = json!([]);
    rejects_turn(&bad);
    let mut bad = original;
    let input = bad["input"].clone();
    bad["outputs"].as_array_mut().unwrap().push(input);
    rejects_turn(&bad);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    capacity: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    instrument: InstrumentId,
    revision: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Interval {
    #[serde(with = "journal::wire::timestamp")]
    start: Timestamp,
    #[serde(with = "journal::wire::timestamp")]
    end: Timestamp,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Balance {
    account: AccountId,
    #[serde(with = "journal::wire::decimal")]
    amount: Decimal,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Counters {
    command: u64,
    timer: u64,
}
type TestManifest = Manifest<Config, Vec<Definition>, Vec<Interval>, Vec<Balance>, Counters>;
fn manifest() -> TestManifest {
    Manifest::new(
        StreamId::new([1; 16]),
        ManifestId::new([2; 16]),
        ManifestData {
            configuration: Config { capacity: 100 },
            definitions: vec![Definition {
                instrument: InstrumentId::new("EXAMPLE").unwrap(),
                revision: 1,
            }],
            calendar: vec![Interval {
                start: Timestamp::from_unix_nanos(-1),
                end: Timestamp::from_unix_nanos(100),
            }],
            initial_balances: vec![Balance {
                account: AccountId::new("ACC-0001").unwrap(),
                amount: Decimal::new(10000, 2),
            }],
            strategy_id: BuildId::new("strategy-v1").unwrap(),
            build_id: BuildId::new("build-v1").unwrap(),
            initial_counters: Counters { command: 0, timer: 0 },
        },
    )
}

#[test]
fn manifests_and_snapshots_round_trip_with_all_versions_and_required_data() {
    let mut buffer = [0; 8192];
    let manifest = manifest();
    let len = codec().encode_manifest(&manifest, &mut buffer).unwrap();
    let decoded: TestManifest = codec().decode_manifest(&buffer[..len]).unwrap();
    assert_eq!(decoded, manifest);
    assert!(
        std::str::from_utf8(&buffer[..len])
            .unwrap()
            .contains("\"amount\":\"100\"")
    );
    let snapshot = Snapshot::new(
        manifest.stream_id(),
        manifest.manifest_id(),
        RecordSeq::new(2).unwrap(),
        Counters { command: 4, timer: 3 },
    )
    .unwrap();
    let len = codec().encode_snapshot(&snapshot, &mut buffer).unwrap();
    assert_eq!(
        codec().decode_snapshot::<Counters>(&buffer[..len]).unwrap(),
        snapshot
    );
    assert!(
        Snapshot::new(
            manifest.stream_id(),
            manifest.manifest_id(),
            RecordSeq::BEFORE_FIRST,
            ()
        )
        .is_err()
    );
    let original = serde_json::to_value(&manifest).unwrap();
    for field in original.as_object().unwrap().keys() {
        let mut bad = original.clone();
        bad.as_object_mut().unwrap().remove(field);
        assert!(
            codec()
                .decode_manifest::<Config, Vec<Definition>, Vec<Interval>, Vec<Balance>, Counters>(
                    &serde_json::to_vec(&bad).unwrap()
                )
                .is_err()
        );
    }
    for field in original["data"].as_object().unwrap().keys() {
        let mut bad = original.clone();
        bad["data"].as_object_mut().unwrap().remove(field);
        assert!(
            codec()
                .decode_manifest::<Config, Vec<Definition>, Vec<Interval>, Vec<Balance>, Counters>(
                    &serde_json::to_vec(&bad).unwrap()
                )
                .is_err()
        );
    }
    for (field, value) in [
        ("format_version", json!(2)),
        ("manifest_version", json!(0)),
        ("kind", json!("snapshot")),
        ("future", json!(0)),
    ] {
        let mut bad = original.clone();
        bad[field] = value;
        assert!(
            codec()
                .decode_manifest::<Config, Vec<Definition>, Vec<Interval>, Vec<Balance>, Counters>(
                    &serde_json::to_vec(&bad).unwrap()
                )
                .is_err()
        );
    }
    let original = serde_json::to_value(snapshot).unwrap();
    for field in original.as_object().unwrap().keys() {
        let mut bad = original.clone();
        bad.as_object_mut().unwrap().remove(field);
        assert!(
            codec()
                .decode_snapshot::<Counters>(&serde_json::to_vec(&bad).unwrap())
                .is_err()
        );
    }
    for (field, value) in [
        ("format_version", json!(0)),
        ("state_version", json!(2)),
        ("kind", json!("turn")),
        ("at", json!(0)),
        ("future", json!(0)),
        ("state", json!({"command":1,"timer":2,"extra":3})),
    ] {
        let mut bad = original.clone();
        bad[field] = value;
        assert!(
            codec()
                .decode_snapshot::<Counters>(&serde_json::to_vec(&bad).unwrap())
                .is_err()
        );
    }
}

#[test]
fn decimal_text_refuses_json_numbers_and_precision_loss() {
    let mut value = record_value();
    for invalid in [
        json!(25),
        json!(25.5),
        json!("NaN"),
        json!("1.00000000000000000000000000001"),
        json!("79228162514264337593543950336"),
    ] {
        value["payload"] = json!({"price":{"instrument":"EXAMPLE","amount":invalid}});
        rejects_record(&value);
    }
    for text in [
        "-0.0000000000000000000000000001",
        "0.0000000000000000000000000001",
        "0",
        "25",
        "0.5",
        "-12.5",
        "7.9228162514264337593543950335",
        "79228162514264337593543950335",
        "-79228162514264337593543950335",
    ] {
        value["payload"] = json!({"price":{"instrument":"EXAMPLE","amount":text}});
        let decoded = codec()
            .decode_record::<Message>(&serde_json::to_vec(&value).unwrap())
            .unwrap();
        let mut bytes = [0; MAX_MESSAGE_BYTES];
        let len = codec().encode_record(&decoded, &mut bytes).unwrap();
        let encoded: Value = serde_json::from_slice(&bytes[..len]).unwrap();
        assert_eq!(encoded, value, "{text}");
    }
}

#[test]
fn decimal_text_refuses_noncanonical_spellings() {
    let mut value = record_value();
    for text in [
        "+1", " .5", ".5", "5.", "1_000", "00012", "00", "01.5", "-01", "-0", "-0.0", "0.0", "25.00", "1.20",
        "1e2", "0x10", " 1", "1 ",
    ] {
        value["payload"] = json!({"price":{"instrument":"EXAMPLE","amount":text}});
        rejects_record(&value);
    }
}

#[test]
fn record_wire_bound_counts_metadata_escaping_and_nested_whitespace() {
    let make = |text| {
        Record::input(
            StreamId::new([1; 16]),
            RecordSeq::FIRST,
            Timestamp::from_unix_nanos(0),
            SourceTag::new(0),
            None,
            Message::Text { text },
        )
        .unwrap()
    };
    let empty_len = serde_json::to_vec(&make(String::new())).unwrap().len();
    let exact = make("x".repeat(MAX_MESSAGE_BYTES - empty_len));
    let mut buffer = vec![0; codec().limits().turn_bytes()];
    assert_eq!(
        codec().encode_record(&exact, &mut buffer).unwrap(),
        MAX_MESSAGE_BYTES
    );
    assert_eq!(
        codec()
            .decode_record::<Message>(&buffer[..MAX_MESSAGE_BYTES])
            .unwrap(),
        exact
    );
    let over = make("x".repeat(MAX_MESSAGE_BYTES - empty_len + 1));
    assert!(matches!(
        codec().encode_record(&over, &mut buffer),
        Err(CodecError::TooLarge {
            limit: MAX_MESSAGE_BYTES
        })
    ));
    let encoded = serde_json::to_vec(&over).unwrap();
    assert!(matches!(
        codec().decode_record::<Message>(&encoded),
        Err(CodecError::TooLarge { .. })
    ));
    let frame: Turn<Message, Message> =
        Turn::new(ManifestId::new([2; 16]), exact, vec![], Disposition::Applied).unwrap();
    let len = codec().encode_turn(&frame, &mut buffer).unwrap();
    assert!(codec().decode_turn::<Message, Message>(&buffer[..len]).is_ok());
    let padded = std::str::from_utf8(&buffer[..len])
        .unwrap()
        .replacen("\"input\":{", "\"input\":{ ", 1);
    assert!(
        codec()
            .decode_turn::<Message, Message>(padded.as_bytes())
            .is_err()
    );
    let frame: Turn<Message, Message> =
        Turn::new(ManifestId::new([2; 16]), over, vec![], Disposition::Applied).unwrap();
    assert!(codec().encode_turn(&frame, &mut buffer).is_err());
    let escaped = make("\"".repeat(MAX_MESSAGE_BYTES / 2));
    assert!(codec().encode_record(&escaped, &mut buffer).is_err());
}

#[test]
fn configured_limits_and_buffer_exhaustion_fail_closed() {
    assert!(Limits::new(usize::MAX, 1, 1).is_err());
    assert!(Limits::new(1, 0, 1).is_err());
    assert!(Limits::new(1, 1, 0).is_err());
    let zero = Codec::new(Limits::new(0, 1, 1).unwrap());
    let mut buffer = [0xAA; 8192];
    assert!(matches!(
        zero.encode_turn(&turn(), &mut buffer),
        Err(CodecError::TooManyOutputs { max: 0 })
    ));
    assert!(matches!(
        zero.decode_turn::<Message, Message>(&serde_json::to_vec(&turn()).unwrap()),
        Err(CodecError::TooManyOutputs { max: 0 })
    ));
    assert!(matches!(
        zero.encode_manifest(&manifest(), &mut buffer),
        Err(CodecError::TooLarge { limit: 1 })
    ));
    assert!(matches!(
        zero.decode_manifest::<(), (), (), (), ()>(b"{}"),
        Err(CodecError::TooLarge { limit: 1 })
    ));
    let snapshot = Snapshot::new(
        StreamId::new([1; 16]),
        ManifestId::new([2; 16]),
        RecordSeq::FIRST,
        (),
    )
    .unwrap();
    assert!(matches!(
        zero.encode_snapshot(&snapshot, &mut buffer),
        Err(CodecError::TooLarge { limit: 1 })
    ));
    assert!(matches!(
        zero.decode_snapshot::<()>(b"{}"),
        Err(CodecError::TooLarge { limit: 1 })
    ));
    assert!(matches!(
        codec().encode_record(&input(), &mut buffer[..1]),
        Err(CodecError::BufferTooSmall { .. })
    ));
    assert!(buffer.iter().all(|byte| *byte == 0xAA));
    for (is_manifest, document) in [
        (true, serde_json::to_vec(&manifest()).unwrap()),
        (false, serde_json::to_vec(&snapshot).unwrap()),
    ] {
        let exact = Codec::new(Limits::new(0, document.len(), document.len()).unwrap());
        let over = Codec::new(Limits::new(0, document.len() - 1, document.len() - 1).unwrap());
        if is_manifest {
            let _: TestManifest = exact.decode_manifest(&document).unwrap();
            assert!(
                over.decode_manifest::<Config, Vec<Definition>, Vec<Interval>, Vec<Balance>, Counters>(
                    &document
                )
                .is_err()
            );
            assert_eq!(
                exact.encode_manifest(&manifest(), &mut buffer).unwrap(),
                document.len()
            );
            assert!(over.encode_manifest(&manifest(), &mut buffer).is_err());
        } else {
            assert!(exact.decode_snapshot::<()>(&document).is_ok());
            assert!(over.decode_snapshot::<()>(&document).is_err());
            assert_eq!(
                exact.encode_snapshot(&snapshot, &mut buffer).unwrap(),
                document.len()
            );
            assert!(over.encode_snapshot(&snapshot, &mut buffer).is_err());
        }
    }
}

#[test]
fn schema_objects_refuse_positional_arrays() {
    let input_array = json!([
        1,
        1,
        "input",
        vec![1; 16],
        1,
        1,
        null,
        null,
        -1,
        7,
        "receipt-1",
        "start"
    ]);
    rejects_record(&input_array);
    let turn_value = serde_json::to_value(turn()).unwrap();
    let mut bad = turn_value.clone();
    bad["input"] = input_array;
    rejects_turn(&bad);
    let mut bad = turn_value.clone();
    bad["footer"] = json!(["applied", 2, 2]);
    rejects_turn(&bad);
    rejects_turn(&json!([
        1,
        "turn",
        vec![2; 16],
        turn_value["input"],
        turn_value["outputs"],
        turn_value["footer"]
    ]));
    let value = serde_json::to_value(manifest()).unwrap();
    let bad = json!([
        1,
        1,
        "manifest",
        value["stream_id"],
        value["manifest_id"],
        value["data"]
    ]);
    assert!(
        codec()
            .decode_manifest::<Config, Vec<Definition>, Vec<Interval>, Vec<Balance>, Counters>(
                &serde_json::to_vec(&bad).unwrap()
            )
            .is_err()
    );
    assert!(
        codec()
            .decode_snapshot::<()>(
                &serde_json::to_vec(&json!([1, 1, "snapshot", vec![1; 16], vec![2; 16], 1, null])).unwrap()
            )
            .is_err()
    );
}

#[test]
fn fixed_metadata_sizes_are_pinned() {
    use std::mem::{align_of, size_of};
    assert_eq!(size_of::<RecordSeq>(), 8);
    assert_eq!(size_of::<TurnId>(), 8);
    assert_eq!(size_of::<StreamId>(), 16);
    assert_eq!(size_of::<ManifestId>(), 16);
    assert_eq!(size_of::<SourceKey>(), 65);
    assert_eq!(size_of::<BuildId>(), 65);
    assert_eq!(size_of::<Record<()>>(), 144);
    assert!(align_of::<Record<()>>() <= 16);
    assert_eq!(MAX_MESSAGE_BYTES, 16384);
}

proptest! {
    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..20000)) {
        let _ = codec().decode_record::<Message>(&bytes);
        let _ = codec().decode_turn::<Message, Message>(&bytes);
        let _ = codec().decode_manifest::<Config, Vec<Definition>, Vec<Interval>, Vec<Balance>, Counters>(&bytes);
        let _ = codec().decode_snapshot::<Counters>(&bytes);
    }

    #[test]
    fn arbitrary_valid_positions_and_times_round_trip(seq in 1_u64..=(i64::MAX as u64), now in any::<i64>(), source in any::<u16>()) {
        let input = Record::input(StreamId::new([1;16]), RecordSeq::new(seq).unwrap(), Timestamp::from_unix_nanos(now),
            SourceTag::new(source), None, Message::Start).unwrap();
        let mut buffer = [0; MAX_MESSAGE_BYTES];
        let len = codec().encode_record(&input, &mut buffer).unwrap();
        prop_assert_eq!(codec().decode_record::<Message>(&buffer[..len]).unwrap(), input);
    }
}
