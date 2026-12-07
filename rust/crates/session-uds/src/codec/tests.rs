#![expect(
    clippy::arithmetic_side_effects,
    reason = "tests compute sizes and counts from small constants"
)]

use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config as RunnerConfig, RngAlgorithm, TestRng, TestRunner};
use serde_json::json;
use session::{MAX_COMP_ID_LEN, Timestamp};

use super::*;
use crate::test_support::{CLIENT, Note, Notes, Raw, SERVER, id};

fn msg<A>(n: u64, body: Body<A>) -> Msg<A> {
    Msg {
        seq: SeqNum::new(n).unwrap(),
        sent_at: Timestamp::from_unix_millis(1_790_183_618_681),
        sender: id(CLIENT),
        target: id(SERVER),
        body,
    }
}

fn all() -> Vec<Msg<Note>> {
    vec![
        msg(
            1,
            Body::Logon {
                heartbeat: Heartbeat::from_secs(5).unwrap(),
            },
        ),
        msg(2, Body::Heartbeat { test_req_id: None }),
        msg(
            3,
            Body::Heartbeat {
                test_req_id: Some(TestReqId::new(7)),
            },
        ),
        msg(
            4,
            Body::TestRequest {
                id: TestReqId::new(8),
            },
        ),
        msg(
            5,
            Body::Reject {
                ref_seq: SeqNum::new(3),
                reason: RejectReason::Malformed,
            },
        ),
        msg(
            6,
            Body::Reject {
                ref_seq: None,
                reason: RejectReason::WrongTarget,
            },
        ),
        msg(
            7,
            Body::Logout {
                reason: LogoutReason::Shutdown,
            },
        ),
        msg(8, Body::App(Note::Text("a \"quoted\"\nline".into()))),
        msg(9, Body::App(Note::Level(42))),
    ]
}

#[test]
fn every_message_round_trips_on_one_line() {
    for m in all() {
        let line = encode(&Notes, &m).unwrap();
        assert!(line.ends_with('\n') && line.matches('\n').count() == 1, "{line}");
        assert_eq!(decode(&Notes, &line), Ok(m), "{line}");
    }
}

#[test]
fn the_wire_uses_fix_tag_numbers_and_puts_application_fields_under_app() {
    let line = encode(&Notes, &all()[0]).unwrap();
    for tag in [
        r#""35":"A""#,
        r#""34":1"#,
        r#""49":"client""#,
        r#""56":"server""#,
        r#""108":5"#,
        r#""141":"Y""#,
    ] {
        assert!(line.contains(tag), "{tag} in {line}");
    }
    let line = encode(&Notes, &all()[8]).unwrap();
    assert!(line.contains(r#""35":"UL""#), "{line}");
    assert!(line.contains(r#""app":{"level":42}"#), "{line}");
}

#[test]
fn decoding_is_strict_and_says_why() {
    let ok = r#"{"35":"0","34":2,"52":1,"49":"server","56":"client"}"#;
    assert!(decode(&Notes, ok).is_ok());
    for (bad, why) in [
        (
            r#"{"35":"0","34":2,"52":1,"49":"server","56":"client","x":1}"#,
            Garbled::UnknownField,
        ),
        (r#"{"35":"0","34":2,"52":1,"49":"server"}"#, Garbled::MissingField),
        (
            r#"{"35":"0","34":0,"52":1,"49":"server","56":"client"}"#,
            Garbled::OutOfRange,
        ),
        (
            r#"{"35":"0","34":2,"52":1,"49":"bad name","56":"client"}"#,
            Garbled::InvalidCompId,
        ),
        (
            r#"{"35":"D","34":2,"52":1,"49":"server","56":"client"}"#,
            Garbled::UnknownMsgType,
        ),
        (
            r#"{"35":"A","34":1,"52":1,"49":"server","56":"client","108":5,"141":"N"}"#,
            Garbled::ResetFlagNotSet,
        ),
        (
            r#"{"35":"A","34":1,"52":1,"49":"server","56":"client","108":0,"141":"Y"}"#,
            Garbled::OutOfRange,
        ),
        (
            r#"{"35":"1","34":2,"52":1,"49":"server","56":"client","112":-1}"#,
            Garbled::WrongType,
        ),
        (
            r#"{"35":"1","34":2,"52":1,"49":"server","56":"client","112":4294967296}"#,
            Garbled::OutOfRange,
        ),
        (
            r#"{"35":"0","34":2.0,"52":1,"49":"server","56":"client"}"#,
            Garbled::WrongType,
        ),
        (
            r#"{"35":"5","34":2,"52":1,"49":"server","56":"client","58":"bored"}"#,
            Garbled::UnknownReason,
        ),
        (
            r#"{"35":"0","34":1,"34":2,"52":0,"49":"server","56":"client"}"#,
            Garbled::DuplicateField,
        ),
        (
            r#"{"35":"UT","34":2,"52":1,"49":"server","56":"client","app":{"text":"a","text":"b"}}"#,
            Garbled::DuplicateField,
        ),
        (
            r#"{"35":"UT","34":2,"52":1,"49":"server","56":"client","app":{"text":[{"k":1,"k":2}]}}"#,
            Garbled::DuplicateField,
        ),
        (
            r#"{"35":"UT","34":2,"52":1,"49":"server","56":"client","app":"text"}"#,
            Garbled::WrongType,
        ),
        (
            r#"{"35":"UX","34":2,"52":1,"49":"server","56":"client","app":{}}"#,
            Garbled::UnknownAppMsgType,
        ),
        (
            r#"{"35":"UT","34":2,"52":1,"49":"server","56":"client","app":{"text":1}}"#,
            Garbled::InvalidAppPayload,
        ),
        (r"[1,2]", Garbled::NotAnObject),
        (r#"{"35":"0""#, Garbled::NotAnObject),
        ("", Garbled::NotAnObject),
        ("8=FIX.4.4\u{1}9=5\u{1}35=0\u{1}", Garbled::NotAnObject),
    ] {
        assert_eq!(decode(&Notes, bad), Err(why), "{bad}");
    }
}

/// A valid application line of exactly `len` bytes, padding the raw payload's string.
fn line_of(len: usize) -> String {
    let frame = |pad: &str| {
        format!(r#"{{"35":"UR","34":2,"52":1,"49":"server","56":"client","app":{{"p":"{pad}"}}}}"#)
    };
    let overhead = frame("").len();
    frame(&"x".repeat(len.checked_sub(overhead).unwrap()))
}

#[test]
fn exactly_max_line_is_accepted_and_one_more_byte_is_refused() {
    let longest = line_of(MAX_LINE);
    assert_eq!(longest.len(), MAX_LINE);
    assert!(decode(&Raw, &longest).is_ok());
    assert!(
        decode(&Raw, &format!("{longest}\n")).is_ok(),
        "the newline is not counted"
    );
    let over = line_of(MAX_LINE + 1);
    assert_eq!(decode(&Raw, &over), Err(Garbled::TooLong));
}

#[test]
fn the_encoder_refuses_payloads_that_are_not_one_object_or_too_long() {
    let app = |payload: &str| msg(2, Body::App(payload.to_owned()));
    for bad in ["[]", "1", "\"x\"", "{", r#"{"a":1,"a":2}"#, ""] {
        assert_eq!(
            encode(&Raw, &app(bad)),
            Err(EncodeError::PayloadNotAnObject),
            "{bad}"
        );
    }
    let overhead = r#"{"p":""}"#.len();
    let longest = format!(r#"{{"p":"{}"}}"#, "x".repeat(MAX_APP_PAYLOAD - overhead));
    assert!(encode(&Raw, &app(&longest)).is_ok());
    let over = format!(r#"{{"p":"{}"}}"#, "x".repeat(MAX_APP_PAYLOAD - overhead + 1));
    assert_eq!(
        encode(&Raw, &app(&over)),
        Err(EncodeError::PayloadTooLong {
            len: MAX_APP_PAYLOAD + 1,
            max: MAX_APP_PAYLOAD
        })
    );
}

#[test]
fn the_largest_header_with_the_largest_payload_fits_a_line() {
    let longest_id = CompId::new(&"c".repeat(MAX_COMP_ID_LEN)).unwrap();
    let overhead = r#"{"p":""}"#.len();
    let payload = format!(r#"{{"p":"{}"}}"#, "x".repeat(MAX_APP_PAYLOAD - overhead));
    let m = Msg {
        seq: SeqNum::new(u64::MAX).unwrap(),
        sent_at: Timestamp::from_unix_millis(i64::MIN),
        sender: longest_id.clone(),
        target: longest_id,
        body: Body::App(payload),
    };
    struct LongType;
    impl AppCodec for LongType {
        type Msg = String;
        fn msg_type(&self, _: &String) -> AppMsgType {
            AppMsgType::new("U1234567").unwrap()
        }
        fn encode(&self, msg: &String) -> String {
            msg.clone()
        }
        fn decode(&self, _: &AppMsgType, payload: &str) -> Result<String, AppDecodeError> {
            Ok(payload.to_owned())
        }
    }
    let line = encode(&LongType, &m).unwrap();
    assert!(line.len() <= MAX_LINE + 1, "{}", line.len());
}

#[test]
fn application_msg_types_are_user_defined_names() {
    for good in ["U1", "UT", "U1234567", "Uabc"] {
        assert!(AppMsgType::new(good).is_ok(), "{good}");
    }
    for bad in ["", "U", "A", "0", "X1", "U12345678", "U-1", "u1"] {
        assert_eq!(AppMsgType::new(bad), Err(InvalidAppMsgType), "{bad}");
    }
}

// ---- property tests -------------------------------------------------------------------------

/// The fields of a valid message, as (key, value) pairs in wire order.
fn valid_fields() -> impl Strategy<Value = Vec<(String, Value)>> {
    let header = (1_u64..=u64::MAX, any::<i64>()).prop_map(|(seq, at)| {
        vec![
            ("34".to_owned(), json!(seq)),
            ("52".to_owned(), json!(at)),
            ("49".to_owned(), json!(SERVER)),
            ("56".to_owned(), json!(CLIENT)),
        ]
    });
    let body = prop_oneof![
        (1_u64..=3600).prop_map(|hb| vec![("35", json!("A")), ("108", json!(hb)), ("141", json!("Y"))]),
        Just(vec![("35", json!("0"))]),
        any::<u32>().prop_map(|id| vec![("35", json!("0")), ("112", json!(id))]),
        any::<u32>().prop_map(|id| vec![("35", json!("1")), ("112", json!(id))]),
        (1_u64..=u64::MAX, 0..RejectReason::ALL.len()).prop_map(|(n, r)| vec![
            ("35", json!("3")),
            ("45", json!(n)),
            ("373", json!(RejectReason::ALL[r].as_str()))
        ]),
        (0..LogoutReason::ALL.len())
            .prop_map(|r| vec![("35", json!("5")), ("58", json!(LogoutReason::ALL[r].as_str()))]),
        ".{0,40}".prop_map(|t| vec![("35", json!("UT")), ("app", json!({ "text": t }))]),
        any::<u64>().prop_map(|l| vec![("35", json!("UL")), ("app", json!({ "level": l }))]),
    ];
    (header, body).prop_map(|(mut fields, body)| {
        fields.extend(body.into_iter().map(|(k, v)| (k.to_owned(), v)));
        fields
    })
}

/// Keys whose absence makes the message invalid (the optional ones are 112 in a Heartbeat and
/// 45 in a Reject).
fn required(fields: &[(String, Value)], key: &str) -> bool {
    let msg_type = fields
        .iter()
        .find(|(k, _)| k == "35")
        .and_then(|(_, v)| v.as_str());
    !matches!((msg_type, key), (Some("0"), "112") | (Some("3"), "45"))
}

/// A value of a JSON type the field `key` does not take.
fn wrong_type(key: &str, pick: usize) -> Value {
    let not_string = [json!(1), json!(true), json!(null), json!([]), json!({})];
    let not_integer = [json!("1"), json!(true), json!(null), json!([]), json!(1.5)];
    let not_object = [json!("x"), json!(1), json!(true), json!(null), json!([])];
    let choices = match key {
        "35" | "49" | "56" | "141" | "373" | "58" => not_string,
        "app" => not_object,
        _ => not_integer,
    };
    choices[pick % choices.len()].clone()
}

#[derive(Debug, Clone)]
enum Mutation {
    /// Repeat the field at this index (with this replacement value, if any).
    Duplicate(usize, Option<i64>),
    /// Repeat a key inside the application payload.
    DuplicateInPayload,
    /// Add an unknown key.
    Unknown(String),
    /// Replace the value at this index with one of the wrong JSON type.
    WrongType(usize, usize),
    /// Remove the field at this index.
    Remove(usize),
}

fn mutation() -> impl Strategy<Value = Mutation> {
    prop_oneof![
        (any::<usize>(), proptest::option::of(any::<i64>())).prop_map(|(i, v)| Mutation::Duplicate(i, v)),
        Just(Mutation::DuplicateInPayload),
        "[a-z][a-z0-9]{0,6}".prop_map(Mutation::Unknown),
        (any::<usize>(), any::<usize>()).prop_map(|(i, p)| Mutation::WrongType(i, p)),
        any::<usize>().prop_map(Mutation::Remove),
    ]
}

/// The JSON text of `fields` in order, keeping duplicates (which `serde_json::Value` cannot).
fn render(fields: &[(String, Value)]) -> String {
    let body: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{}:{v}", Value::String(k.clone())))
        .collect();
    format!("{{{}}}", body.join(","))
}

/// Applies `m` and returns the line with the error the decoder must give, or `None` when the
/// mutation does not apply (such as removing an optional field).
fn mutate(mut fields: Vec<(String, Value)>, m: &Mutation) -> Option<(String, Garbled)> {
    let n = fields.len();
    let expect = match m {
        Mutation::Duplicate(i, value) => {
            let (k, v) = fields[i % n].clone();
            let v = value.map_or(v, |x| json!(x));
            fields.insert(i % (n + 1), (k, v));
            Garbled::DuplicateField
        }
        Mutation::DuplicateInPayload => {
            let (_, payload) = fields.iter().find(|(k, _)| k == "app")?;
            let (k, v) = payload.as_object()?.iter().next()?;
            let text = format!("{{{}:{v},{}:{v}}}", json!(k), json!(k));
            let line = render(&fields).replacen(&payload.to_string(), &text, 1);
            return Some((line, Garbled::DuplicateField));
        }
        Mutation::Unknown(key) => {
            if BTreeMap::from_iter(fields.iter().cloned()).contains_key(key) || key == "app" {
                return None;
            }
            fields.push((key.clone(), json!(0)));
            Garbled::UnknownField
        }
        Mutation::WrongType(i, pick) => {
            let key = fields[i % n].0.clone();
            fields[i % n].1 = wrong_type(&key, *pick);
            Garbled::WrongType
        }
        Mutation::Remove(i) => {
            let (key, _) = fields.remove(i % n);
            if !required(&fields, &key) {
                return None;
            }
            Garbled::MissingField
        }
    };
    Some((render(&fields), expect))
}

proptest! {
    #[test]
    fn valid_objects_in_any_key_order_decode_and_round_trip(
        fields in valid_fields().prop_shuffle(),
    ) {
        let line = render(&fields);
        let decoded = decode(&Notes, &line);
        prop_assert!(decoded.is_ok(), "{line}: {decoded:?}");
        let mut decoded = decoded.unwrap();
        let encoded = encode(&Notes, &decoded).unwrap();
        decoded.sent_at = Timestamp::from_unix_millis(decoded.sent_at.unix_millis());
        prop_assert_eq!(decode(&Notes, &encoded), Ok(decoded));
    }

    #[test]
    fn each_strict_check_refuses_its_mutation(
        fields in valid_fields().prop_shuffle(),
        m in mutation(),
    ) {
        if let Some((line, want)) = mutate(fields, &m) {
            prop_assert_eq!(decode(&Notes, &line), Err(want), "{} after {:?}", line, m);
        }
    }

    #[test]
    fn the_decoder_never_panics_on_arbitrary_text(text in any::<String>()) {
        if let Ok(mut m) = decode(&Raw, &text) {
            // The decoder takes any payload that fits the line; the encoder keeps room for the
            // header, so a larger payload decodes but is refused on the way back.
            match encode(&Raw, &m) {
                Ok(line) => {
                    m.sent_at = Timestamp::from_unix_millis(m.sent_at.unix_millis());
                    prop_assert_eq!(decode(&Raw, &line), Ok(m));
                },
                Err(EncodeError::PayloadTooLong { .. }) => {}
                Err(e) => prop_assert!(false, "a decoded message must encode: {}", e),
            }
        }
    }

    #[test]
    fn the_decoder_never_panics_on_damaged_valid_lines(
        fields in valid_fields(),
        cut in any::<usize>(),
        at in any::<usize>(),
        byte in any::<u8>(),
    ) {
        let line = render(&fields).into_bytes();
        let mut damaged = line.clone();
        damaged.truncate(cut % (line.len() + 1));
        let mut replaced = line;
        let i = at % replaced.len();
        replaced[i] = byte;
        for bytes in [damaged, replaced] {
            let text = String::from_utf8_lossy(&bytes);
            let _ = decode(&Notes, &text);
        }
    }
}

/// The mutation generator reaches every strict check, not only the parser: over a fixed-seed
/// sample, each expected refusal occurs and is the one the decoder gives.
#[test]
fn the_mutation_generator_reaches_every_strict_check() {
    let mut runner = TestRunner::new_with_rng(
        RunnerConfig::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &[7; 32]),
    );
    let strategy = (valid_fields().prop_shuffle(), mutation());
    let mut seen = BTreeMap::new();
    for _ in 0..2_000 {
        let (fields, m) = strategy.new_tree(&mut runner).unwrap().current();
        if let Some((line, want)) = mutate(fields, &m) {
            assert_eq!(decode(&Notes, &line), Err(want), "{line}");
            *seen.entry(want.as_str()).or_insert(0_u32) += 1;
        }
    }
    for check in [
        Garbled::DuplicateField,
        Garbled::UnknownField,
        Garbled::WrongType,
        Garbled::MissingField,
    ] {
        assert!(
            seen.get(check.as_str()).is_some_and(|n| *n >= 50),
            "{check} reached {seen:?}"
        );
    }
}

// ---- depth ----------------------------------------------------------------------------------

/// `levels` nested arrays around a zero, e.g. `[[0]]` for 2.
fn nested(levels: usize) -> String {
    format!("{}0{}", "[".repeat(levels), "]".repeat(levels))
}

/// A Raw application line whose total nesting is `depth` (message object, payload object, then
/// arrays).
fn line_of_depth(depth: usize) -> String {
    format!(
        r#"{{"35":"UR","34":2,"52":1,"49":"server","56":"client","app":{{"n":{}}}}}"#,
        nested(depth - 2)
    )
}

#[test]
fn nesting_up_to_max_depth_is_accepted_and_one_more_level_is_refused() {
    assert!(decode(&Raw, &line_of_depth(MAX_DEPTH)).is_ok());
    assert_eq!(decode(&Raw, &line_of_depth(MAX_DEPTH + 1)), Err(Garbled::TooDeep));
}

#[test]
fn deep_nesting_is_refused_before_parsing_without_exhausting_the_stack() {
    // 2047 nested arrays: 4095 bytes, within the line limit.
    let arrays = nested(2047);
    assert_eq!(arrays.len(), 4095);
    assert_eq!(decode(&Raw, &arrays), Err(Garbled::TooDeep));
    let objects = format!("{}{}", r#"{"a":"#.repeat(600), "}".repeat(600));
    assert!(objects.len() <= MAX_LINE);
    assert_eq!(decode(&Raw, &objects), Err(Garbled::TooDeep));
    // Inside the application payload of an otherwise valid message.
    let in_payload = format!(
        r#"{{"35":"UR","34":2,"52":1,"49":"server","56":"client","app":{{"n":{}}}}}"#,
        nested(1900)
    );
    assert!(in_payload.len() <= MAX_LINE);
    assert_eq!(decode(&Raw, &in_payload), Err(Garbled::TooDeep));
}

#[test]
fn brackets_inside_strings_do_not_count_as_nesting() {
    let text = format!(r#"{{"s":"{}\"{}"}}"#, "[".repeat(100), "{".repeat(100));
    let line = format!(r#"{{"35":"UR","34":2,"52":1,"49":"server","56":"client","app":{text}}}"#);
    assert!(decode(&Raw, &line).is_ok());
}

#[test]
fn the_encoder_accepts_max_app_depth_and_what_it_accepts_decodes() {
    let app = |levels: usize| msg(2, Body::App(format!(r#"{{"n":{}}}"#, nested(levels))));
    let deepest = app(MAX_APP_DEPTH - 1);
    let line = encode(&Raw, &deepest).unwrap();
    assert_eq!(decode(&Raw, &line), Ok(deepest));
    assert_eq!(
        encode(&Raw, &app(MAX_APP_DEPTH)),
        Err(EncodeError::PayloadTooDeep { max: MAX_APP_DEPTH })
    );
}

/// A canonical payload (as `serde_json` prints it) with nesting `depth` and a string of
/// `pad` bytes, and its total compact length.
fn payload(depth: usize, pad: usize) -> String {
    json!({ "n": serde_json::from_str::<Value>(&nested(depth - 1)).unwrap(), "p": "x".repeat(pad) })
        .to_string()
}

/// Messages around the encoder's limits: depth from 1 to one past `MAX_APP_DEPTH`, payload
/// length around `MAX_APP_PAYLOAD`, the longest CompIds and sequence numbers.
fn boundary_messages() -> impl Strategy<Value = Msg<String>> {
    let depth = prop_oneof![1..=4_usize, (MAX_APP_DEPTH - 2)..=(MAX_APP_DEPTH + 1)];
    let size = prop_oneof![0..64_usize, (MAX_APP_PAYLOAD - 140)..=(MAX_APP_PAYLOAD - 40)];
    let ids = prop_oneof![Just(1_usize), Just(MAX_COMP_ID_LEN)];
    (depth, size, ids, 1_u64..=u64::MAX, any::<i64>()).prop_map(|(depth, pad, id_len, seq, at)| {
        let id = CompId::new(&"c".repeat(id_len)).unwrap();
        Msg {
            seq: SeqNum::new(seq).unwrap(),
            sent_at: Timestamp::from_unix_nanos(at),
            sender: id.clone(),
            target: id,
            body: Body::App(payload(depth, pad)),
        }
    })
}

proptest! {
    /// Accepted messages preserve their payload and round timestamps down to wire milliseconds.
    #[test]
    fn whatever_the_encoder_accepts_decodes_at_wire_precision(mut m in boundary_messages()) {
        if let Ok(line) = encode(&Raw, &m) {
            m.sent_at = Timestamp::from_unix_millis(m.sent_at.unix_millis());
            prop_assert_eq!(decode(&Raw, &line), Ok(m));
        }
    }
}

/// The generator of the law above reaches both limits from both sides.
#[test]
fn the_boundary_generator_reaches_the_depth_and_size_limits() {
    let mut runner = TestRunner::new_with_rng(
        RunnerConfig::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &[3; 32]),
    );
    let strategy = boundary_messages();
    let mut seen = BTreeMap::new();
    for _ in 0..2_000 {
        let mut m = strategy.new_tree(&mut runner).unwrap().current();
        let outcome = match encode(&Raw, &m) {
            Ok(line) => {
                m.sent_at = Timestamp::from_unix_millis(m.sent_at.unix_millis());
                assert_eq!(decode(&Raw, &line), Ok(m.clone()));
                let Body::App(p) = &m.body else { unreachable!() };
                if p.len() > MAX_APP_PAYLOAD - 40 && within_depth(p, MAX_APP_DEPTH - 1) {
                    "accepted near the size limit"
                } else if !within_depth(p, MAX_APP_DEPTH - 1) {
                    "accepted at the depth limit"
                } else {
                    "accepted"
                }
            }
            Err(EncodeError::PayloadTooDeep { .. }) => "refused too deep",
            Err(EncodeError::PayloadTooLong { .. }) => "refused too long",
            Err(e) => panic!("{e}"),
        };
        *seen.entry(outcome).or_insert(0_u32) += 1;
    }
    for outcome in [
        "accepted near the size limit",
        "accepted at the depth limit",
        "refused too deep",
        "refused too long",
    ] {
        assert!(seen.get(outcome).is_some_and(|n| *n >= 20), "{outcome}: {seen:?}");
    }
}

#[test]
fn a_payload_between_the_encoder_budget_and_the_line_limit_decodes_but_does_not_re_encode() {
    let payload = |len: usize| format!(r#"{{"p":"{}"}}"#, "x".repeat(len - r#"{"p":""}"#.len()));
    let frame = |p: &str| format!(r#"{{"35":"UR","34":2,"52":1,"49":"server","56":"client","app":{p}}}"#);
    // At the budget: both directions.
    let at_budget = decode(&Raw, &frame(&payload(MAX_APP_PAYLOAD))).unwrap();
    assert_eq!(decode(&Raw, &encode(&Raw, &at_budget).unwrap()), Ok(at_budget));
    // One byte over the budget, and the largest that still fits the line: decoded, delivered,
    // refused on re-encode.
    let largest = MAX_LINE - frame("").len();
    for len in [MAX_APP_PAYLOAD + 1, largest] {
        let line = frame(&payload(len));
        assert!(line.len() <= MAX_LINE);
        let m = decode(&Raw, &line).unwrap();
        assert_eq!(
            encode(&Raw, &m),
            Err(EncodeError::PayloadTooLong {
                len,
                max: MAX_APP_PAYLOAD
            })
        );
    }
    assert_eq!(decode(&Raw, &frame(&payload(largest + 1))), Err(Garbled::TooLong));
}

#[test]
fn sending_time_rounds_down_to_wire_milliseconds() {
    for (nanos, millis) in [(1_999_999, 1), (-1, -1), (-1_000_001, -2)] {
        let mut msg = msg(1, Body::Heartbeat { test_req_id: None });
        msg.sent_at = Timestamp::from_unix_nanos(nanos);
        let line = encode(&Notes, &msg).unwrap();
        let wire: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(wire["52"], millis);
        let decoded = decode(&Notes, &line).unwrap();
        assert_eq!(decoded.sent_at, Timestamp::from_unix_millis(millis));
        assert!(decoded.sent_at <= msg.sent_at);
    }
}
