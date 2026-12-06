#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test fails by panicking"
)]

//! Every event: its golden JSON (the wire format, fixed), its round trip, and the version rule.

use contracts::{
    DecodeError, Envelope, Event, EventId, GatewayLoginChanged, LoginState, LogoutReason, SequenceNumbers,
    SessionLogon, SessionLogout, SessionPeerDead, SessionPeerStatusChanged, Source, Subject,
};

const SEQ: SequenceNumbers = SequenceNumbers {
    last_sent: 7,
    last_received: 9,
};
const SEQ_JSON: &str = r#"{"last_sent":7,"last_received":9}"#;

fn envelope(event: Event) -> Envelope {
    Envelope {
        id: EventId::new("evt-1").unwrap(),
        occurred_at_ms: 1_700_000_000_123,
        source: Source::new("gateway-a").unwrap(),
        subject: Subject::new("events.test").unwrap(),
        event,
    }
}

fn golden(event_type: &str, data: &str) -> String {
    format!(
        r#"{{"id":"evt-1","type":"{event_type}","version":1,"occurred_at_ms":1700000000123,"source":"gateway-a","subject":"events.test","data":{data}}}"#
    )
}

fn cases() -> Vec<(Event, String)> {
    vec![
        (
            Event::GatewayLoginChanged(GatewayLoginChanged {
                state: LoginState::LoggedIn,
            }),
            golden("gateway.login_state_changed", r#"{"state":"logged_in"}"#),
        ),
        (
            Event::GatewayLoginChanged(GatewayLoginChanged {
                state: LoginState::LoggedOut,
            }),
            golden("gateway.login_state_changed", r#"{"state":"logged_out"}"#),
        ),
        (
            Event::SessionLogon(SessionLogon {
                peer: "broker".into(),
                sequence: SEQ,
            }),
            golden(
                "session.logon",
                &format!(r#"{{"peer":"broker","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionLogout(SessionLogout {
                peer: Some("broker".into()),
                reason: LogoutReason::HeartbeatTimeout,
                sequence: SEQ,
            }),
            golden(
                "session.logout",
                &format!(r#"{{"peer":"broker","reason":"heartbeat_timeout","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionLogout(SessionLogout {
                peer: None,
                reason: LogoutReason::LogonTimeout,
                sequence: SEQ,
            }),
            golden(
                "session.logout",
                &format!(r#"{{"peer":null,"reason":"logon_timeout","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionPeerDead(SessionPeerDead {
                peer: "broker".into(),
                sequence: SEQ,
            }),
            golden(
                "session.peer_dead",
                &format!(r#"{{"peer":"broker","sequence":{SEQ_JSON}}}"#),
            ),
        ),
        (
            Event::SessionPeerStatusChanged(SessionPeerStatusChanged {
                peer: "broker".into(),
                status: "degraded".into(),
                sequence: SEQ,
            }),
            golden(
                "session.peer_status_changed",
                &format!(r#"{{"peer":"broker","status":"degraded","sequence":{SEQ_JSON}}}"#),
            ),
        ),
    ]
}

#[test]
fn every_event_encodes_to_its_golden_json() {
    for (event, json) in cases() {
        assert_eq!(envelope(event).encode().unwrap(), json);
    }
}

#[test]
fn every_event_decodes_from_its_golden_json_and_round_trips() {
    for (event, json) in cases() {
        let decoded = Envelope::decode(json.as_bytes()).unwrap();
        assert_eq!(decoded, envelope(event));
        assert_eq!(
            Envelope::decode(decoded.encode().unwrap().as_bytes()).unwrap(),
            decoded
        );
    }
}

#[test]
fn every_logout_reason_round_trips_and_matches_the_session_crate() {
    let ours: Vec<String> = [
        LogoutReason::Shutdown,
        LogoutReason::HeartbeatTimeout,
        LogoutReason::LogonTimeout,
        LogoutReason::LogoutTimeout,
        LogoutReason::SequenceError,
        LogoutReason::SequenceExhausted,
        LogoutReason::StaleSendingTime,
        LogoutReason::ProtocolError,
        LogoutReason::Disconnected,
    ]
    .iter()
    .map(|r| serde_json::to_value(r).unwrap().as_str().unwrap().to_owned())
    .collect();
    let theirs: Vec<&str> = session::LogoutReason::ALL.iter().map(|r| r.as_str()).collect();
    assert_eq!(ours, theirs);
    for name in &ours {
        let r: LogoutReason = serde_json::from_value(name.clone().into()).unwrap();
        assert_eq!(
            serde_json::to_value(r).unwrap(),
            serde_json::Value::from(name.clone())
        );
    }
}

#[test]
fn an_added_field_is_ignored() {
    let json = golden(
        "gateway.login_state_changed",
        r#"{"state":"logged_in","since":5}"#,
    )
    .replace(r#""version":1,"#, r#""version":1,"trace":"x","#);
    assert!(Envelope::decode(json.as_bytes()).is_ok());
}

#[test]
fn an_unknown_version_is_refused() {
    let json = golden("session.logon", "{}").replace(r#""version":1"#, r#""version":2"#);
    match Envelope::decode(json.as_bytes()) {
        Err(DecodeError::UnsupportedVersion {
            event_type,
            version: 2,
            supported: 1,
        }) => assert_eq!(event_type, "session.logon"),
        other => panic!("{other:?}"),
    }
    let zero = golden("session.logon", "{}").replace(r#""version":1"#, r#""version":0"#);
    assert!(matches!(
        Envelope::decode(zero.as_bytes()),
        Err(DecodeError::UnsupportedVersion { version: 0, .. })
    ));
}

#[test]
fn unknown_types_bad_data_and_bad_envelopes_are_refused() {
    assert!(matches!(
        Envelope::decode(golden("market.tick", "{}").as_bytes()),
        Err(DecodeError::UnknownType(t)) if t == "market.tick"
    ));
    assert!(matches!(
        Envelope::decode(golden("session.logon", r#"{"peer":"b"}"#).as_bytes()),
        Err(DecodeError::InvalidData { .. })
    ));
    assert!(matches!(
        Envelope::decode(
            golden(
                "session.logout",
                &format!(r#"{{"peer":"b","reason":"nope","sequence":{SEQ_JSON}}}"#)
            )
            .as_bytes()
        ),
        Err(DecodeError::InvalidData { .. })
    ));
    assert!(matches!(Envelope::decode(b"[]"), Err(DecodeError::Malformed(_))));
    let empty_id = golden("session.logon", "{}").replace("evt-1", "");
    assert!(matches!(
        Envelope::decode(empty_id.as_bytes()),
        Err(DecodeError::InvalidField { field: "id", .. })
    ));
}
