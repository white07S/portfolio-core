//! Every (role, reachable phase, event) cell with its expected next phase and effects.
//!
//! States are reached by driving the machine, never by editing its fields, so only reachable
//! cells are listed. Effects are written as short words: `send <MsgType> [reason]`, the
//! delivered event's name, and `disconnect`. Phase changes are checked separately: present,
//! first, and only when the phase changes.

use super::tests::{CLIENT, SERVER, acceptor, hb, initiator, msg, sent};
use super::*;

const T: Timestamp = Timestamp::from_unix_millis(1_000);
const T0: Timestamp = Timestamp::from_unix_millis(0);
/// Long after every deadline.
const LATE: Timestamp = Timestamp::from_unix_millis(3_600_000);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum E {
    Start,
    Tick,
    TickLate,
    Close,
    Garbled,
    Disconnected,
    Send,
    Logon,
    /// A Logon proposing 7 s instead of the initiator's 5 s (inside the acceptor's range).
    LogonOtherHb,
    /// A Logon one past the expected sequence number.
    LogonSkipsSeq,
    Heartbeat,
    TestRequest,
    Reject,
    Logout,
    App,
}

const EVENTS: [E; 15] = [
    E::Start,
    E::Tick,
    E::TickLate,
    E::Close,
    E::Garbled,
    E::Disconnected,
    E::Send,
    E::Logon,
    E::LogonOtherHb,
    E::LogonSkipsSeq,
    E::Heartbeat,
    E::TestRequest,
    E::Reject,
    E::Logout,
    E::App,
];

type Row = (E, Phase, &'static [&'static str]);

const NOTHING: &[&str] = &[];
const REJECT_NOT_EXPECTED: &[&str] = &[
    "refused rejected not_expected",
    "send 3 not_expected",
    "send 5 protocol_error",
    "disconnect",
    "lost protocol_error",
];
const GARBLED: &[&str] = &[
    "refused garbled",
    "send 3 malformed",
    "send 5 protocol_error",
    "disconnect",
    "lost protocol_error",
];
const OUT_OF_SEQUENCE: &[&str] = &[
    "refused out_of_sequence",
    "send 5 sequence_error",
    "disconnect",
    "lost sequence_error",
];
const LOST_DISCONNECTED: &[&str] = &["disconnect", "lost disconnected"];
const LOST_LOGON_TIMEOUT: &[&str] = &["disconnect", "lost logon_timeout"];
const LOST_SHUTDOWN: &[&str] = &["disconnect", "lost shutdown"];

const INITIATOR_CONNECTED: [Row; 15] = [
    (E::Start, Phase::LogonSent, &["send A"]),
    (E::Tick, Phase::Connected, NOTHING),
    (E::TickLate, Phase::Closed, LOST_LOGON_TIMEOUT),
    (E::Close, Phase::Closed, LOST_SHUTDOWN),
    (E::Garbled, Phase::Closed, GARBLED),
    (E::Disconnected, Phase::Closed, LOST_DISCONNECTED),
    (E::Send, Phase::Connected, &["ignored send"]),
    (E::Logon, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::LogonOtherHb, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::LogonSkipsSeq, Phase::Closed, OUT_OF_SEQUENCE),
    (E::Heartbeat, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::TestRequest, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::Reject, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::Logout, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::App, Phase::Closed, REJECT_NOT_EXPECTED),
];

const INITIATOR_LOGON_SENT: [Row; 15] = [
    (E::Start, Phase::LogonSent, &["ignored start"]),
    (E::Tick, Phase::LogonSent, NOTHING),
    (E::TickLate, Phase::Closed, LOST_LOGON_TIMEOUT),
    (E::Close, Phase::Closed, LOST_SHUTDOWN),
    (E::Garbled, Phase::Closed, GARBLED),
    (E::Disconnected, Phase::Closed, LOST_DISCONNECTED),
    (E::Send, Phase::LogonSent, &["ignored send"]),
    (E::Logon, Phase::Active, &["established"]),
    (
        E::LogonOtherHb,
        Phase::Closed,
        &[
            "refused rejected value_out_of_range",
            "send 3 value_out_of_range",
            "send 5 protocol_error",
            "disconnect",
            "lost protocol_error",
        ],
    ),
    (E::LogonSkipsSeq, Phase::Closed, OUT_OF_SEQUENCE),
    (E::Heartbeat, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::TestRequest, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::Reject, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::Logout, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::App, Phase::Closed, REJECT_NOT_EXPECTED),
];

const ACCEPTOR_CONNECTED: [Row; 15] = [
    (E::Start, Phase::Connected, &["ignored start"]),
    (E::Tick, Phase::Connected, NOTHING),
    (E::TickLate, Phase::Closed, LOST_LOGON_TIMEOUT),
    (E::Close, Phase::Closed, LOST_SHUTDOWN),
    // Nobody to address before Logon: reported, nothing sent.
    (
        E::Garbled,
        Phase::Closed,
        &["refused garbled", "disconnect", "lost protocol_error"],
    ),
    (E::Disconnected, Phase::Closed, LOST_DISCONNECTED),
    (E::Send, Phase::Connected, &["ignored send"]),
    (E::Logon, Phase::Active, &["send A", "established"]),
    (E::LogonOtherHb, Phase::Active, &["send A", "established"]),
    (E::LogonSkipsSeq, Phase::Closed, OUT_OF_SEQUENCE),
    (E::Heartbeat, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::TestRequest, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::Reject, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::Logout, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::App, Phase::Closed, REJECT_NOT_EXPECTED),
];

/// The same for both roles once Logon is done.
const ACTIVE: [Row; 15] = [
    (E::Start, Phase::Active, &["ignored start"]),
    (E::Tick, Phase::Active, NOTHING),
    (
        E::TickLate,
        Phase::Closed,
        &["disconnect", "lost heartbeat_timeout"],
    ),
    (E::Close, Phase::LogoutSent { at: T }, &["send 5 shutdown"]),
    (E::Garbled, Phase::Closed, GARBLED),
    (E::Disconnected, Phase::Closed, LOST_DISCONNECTED),
    (E::Send, Phase::Active, &["send app"]),
    (E::Logon, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::LogonOtherHb, Phase::Closed, REJECT_NOT_EXPECTED),
    (E::LogonSkipsSeq, Phase::Closed, OUT_OF_SEQUENCE),
    (E::Heartbeat, Phase::Active, &["alive"]),
    (E::TestRequest, Phase::Active, &["send 0 answer", "alive"]),
    (E::Reject, Phase::Active, &["alive", "peer_rejected"]),
    (
        E::Logout,
        Phase::Closed,
        &["send 5 shutdown", "peer_logged_out shutdown", "disconnect"],
    ),
    (E::App, Phase::Active, &["alive", "app"]),
];

/// The same for both roles after our Logout (sent at T0): no second Logout is sent.
const LOGOUT_SENT: [Row; 15] = [
    (E::Start, Phase::LogoutSent { at: T0 }, &["ignored start"]),
    (E::Tick, Phase::LogoutSent { at: T0 }, NOTHING),
    (E::TickLate, Phase::Closed, &["disconnect", "lost logout_timeout"]),
    (E::Close, Phase::LogoutSent { at: T0 }, &["ignored close"]),
    (
        E::Garbled,
        Phase::Closed,
        &[
            "refused garbled",
            "send 3 malformed",
            "disconnect",
            "lost protocol_error",
        ],
    ),
    (E::Disconnected, Phase::Closed, LOST_DISCONNECTED),
    (E::Send, Phase::LogoutSent { at: T0 }, &["ignored send"]),
    (
        E::Logon,
        Phase::Closed,
        &[
            "refused rejected not_expected",
            "send 3 not_expected",
            "disconnect",
            "lost protocol_error",
        ],
    ),
    (
        E::LogonOtherHb,
        Phase::Closed,
        &[
            "refused rejected not_expected",
            "send 3 not_expected",
            "disconnect",
            "lost protocol_error",
        ],
    ),
    (
        E::LogonSkipsSeq,
        Phase::Closed,
        &["refused out_of_sequence", "disconnect", "lost sequence_error"],
    ),
    (E::Heartbeat, Phase::LogoutSent { at: T0 }, &["alive"]),
    (
        E::TestRequest,
        Phase::LogoutSent { at: T0 },
        &["send 0 answer", "alive"],
    ),
    (
        E::Reject,
        Phase::LogoutSent { at: T0 },
        &["alive", "peer_rejected"],
    ),
    (E::Logout, Phase::Closed, &["disconnect"]),
    (E::App, Phase::LogoutSent { at: T0 }, &["alive", "app"]),
];

const CLOSED: [Row; 15] = [
    (E::Start, Phase::Closed, NOTHING),
    (E::Tick, Phase::Closed, NOTHING),
    (E::TickLate, Phase::Closed, NOTHING),
    (E::Close, Phase::Closed, NOTHING),
    (E::Garbled, Phase::Closed, NOTHING),
    (E::Disconnected, Phase::Closed, NOTHING),
    (E::Send, Phase::Closed, NOTHING),
    (E::Logon, Phase::Closed, NOTHING),
    (E::LogonOtherHb, Phase::Closed, NOTHING),
    (E::LogonSkipsSeq, Phase::Closed, NOTHING),
    (E::Heartbeat, Phase::Closed, NOTHING),
    (E::TestRequest, Phase::Closed, NOTHING),
    (E::Reject, Phase::Closed, NOTHING),
    (E::Logout, Phase::Closed, NOTHING),
    (E::App, Phase::Closed, NOTHING),
];

fn drive(s: Session, events: Vec<Event<u32>>) -> Session {
    events.into_iter().fold(s, |s, e| step(&s, e).0)
}

fn logon_from(from: &str) -> Event<u32> {
    Event::Received {
        msg: msg(1, from, Body::Logon { heartbeat: hb(5) }, T0),
        now: T0,
    }
}

/// Every reachable (role, phase), built through the machine at T0, with its expected rows.
fn cells() -> Vec<(&'static str, Session, [Row; 15])> {
    let i_active = || drive(initiator(), vec![Event::Start { now: T0 }, logon_from(SERVER)]);
    let a_active = || drive(acceptor(), vec![logon_from(CLIENT)]);
    vec![
        ("initiator connected", initiator(), INITIATOR_CONNECTED),
        (
            "initiator logon_sent",
            drive(initiator(), vec![Event::Start { now: T0 }]),
            INITIATOR_LOGON_SENT,
        ),
        ("initiator active", i_active(), ACTIVE),
        (
            "initiator logout_sent",
            drive(i_active(), vec![Event::Close { now: T0 }]),
            LOGOUT_SENT,
        ),
        (
            "initiator closed",
            drive(i_active(), vec![Event::Disconnected { now: T0 }]),
            CLOSED,
        ),
        ("acceptor connected", acceptor(), ACCEPTOR_CONNECTED),
        ("acceptor active", a_active(), ACTIVE),
        (
            "acceptor logout_sent",
            drive(a_active(), vec![Event::Close { now: T0 }]),
            LOGOUT_SENT,
        ),
        (
            "acceptor closed",
            drive(a_active(), vec![Event::Disconnected { now: T0 }]),
            CLOSED,
        ),
    ]
}

/// The event `e` as it would arrive in `s`: inbound messages come from the right peer with the
/// sequence number `s` expects next (1 before Logon, 2 after).
fn event(s: &Session, e: E) -> Event<u32> {
    let peer = if s.is_initiator() { SERVER } else { CLIENT };
    let n = s.next_in.get();
    let received = |n, body| Event::Received {
        msg: msg(n, peer, body, T),
        now: T,
    };
    match e {
        E::Start => Event::Start { now: T },
        E::Tick => Event::Tick { now: T },
        E::TickLate => Event::Tick { now: LATE },
        E::Close => Event::Close { now: T },
        E::Garbled => Event::Garbled {
            reason: Garbled::WrongType,
            now: T,
        },
        E::Disconnected => Event::Disconnected { now: T },
        E::Send => Event::Send { msg: 9, now: T },
        E::Logon => received(n, Body::Logon { heartbeat: hb(5) }),
        E::LogonOtherHb => received(n, Body::Logon { heartbeat: hb(7) }),
        E::LogonSkipsSeq => received(n.saturating_add(1), Body::Logon { heartbeat: hb(5) }),
        E::Heartbeat => received(n, Body::Heartbeat { test_req_id: None }),
        E::TestRequest => received(
            n,
            Body::TestRequest {
                id: TestReqId::new(4),
            },
        ),
        E::Reject => received(
            n,
            Body::Reject {
                ref_seq: SeqNum::new(1),
                reason: RejectReason::NotExpected,
            },
        ),
        E::Logout => received(
            n,
            Body::Logout {
                reason: LogoutReason::Shutdown,
            },
        ),
        E::App => received(n, Body::App(3)),
    }
}

fn describe(action: &Action<u32>) -> Option<String> {
    Some(match action {
        Action::Send(m) => match &m.body {
            Body::Logon { .. } => "send A".into(),
            Body::Heartbeat { test_req_id: None } => "send 0".into(),
            Body::Heartbeat { test_req_id: Some(_) } => "send 0 answer".into(),
            Body::TestRequest { .. } => "send 1".into(),
            Body::Reject { reason, .. } => format!("send 3 {reason}"),
            Body::Logout { reason } => format!("send 5 {reason}"),
            Body::App(_) => "send app".into(),
        },
        Action::Disconnect => "disconnect".into(),
        Action::Deliver(d) => match d {
            Delivered::StateChanged { .. } => return None,
            Delivered::Established { .. } => "established".into(),
            Delivered::Alive => "alive".into(),
            Delivered::App(_) => "app".into(),
            Delivered::PeerRejected { .. } => "peer_rejected".into(),
            Delivered::PeerLoggedOut { reason } => format!("peer_logged_out {reason}"),
            Delivered::Refused(Refusal::Garbled(_)) => "refused garbled".into(),
            Delivered::Refused(Refusal::Rejected { reason, .. }) => {
                format!("refused rejected {reason}")
            }
            Delivered::Refused(Refusal::OutOfSequence { .. }) => "refused out_of_sequence".into(),
            Delivered::Ignored { request, .. } => {
                format!("ignored {}", format!("{request:?}").to_lowercase())
            }
            Delivered::Lost { reason } => format!("lost {reason}"),
        },
    })
}

#[test]
fn every_cell_has_its_expected_next_phase_and_effects() {
    let mut checked = 0_u32;
    for (name, before, rows) in cells() {
        let listed: Vec<E> = rows.iter().map(|(e, ..)| *e).collect();
        assert_eq!(listed, EVENTS, "{name}: one row per event, in order");
        for (e, want_phase, want_effects) in rows {
            let input = event(&before, e);
            let (after, actions) = step(&before, input.clone());
            let cell = format!("{name} + {e:?}");
            assert_eq!(after.phase(), want_phase, "{cell}: next phase");
            let effects: Vec<String> = actions.iter().filter_map(describe).collect();
            assert_eq!(effects, want_effects, "{cell}: effects");

            let changes: Vec<&Action<u32>> = actions
                .iter()
                .filter(|a| matches!(a, Action::Deliver(Delivered::StateChanged { .. })))
                .collect();
            if before.phase() == after.phase() {
                assert!(changes.is_empty(), "{cell}: no phase change reported");
            } else {
                let want = Action::Deliver(Delivered::StateChanged {
                    from: before.phase(),
                    to: after.phase(),
                    at: if e == E::TickLate { LATE } else { T },
                });
                assert_eq!(changes, [&want], "{cell}: one phase change");
                assert_eq!(actions.first(), Some(&want), "{cell}: reported first");
            }
            for m in sent(&actions) {
                assert_eq!(&m.sender, before.config().me(), "{cell}: sent as ourselves");
            }
            assert_eq!(
                step(&before, input),
                (after.clone(), actions),
                "{cell}: deterministic"
            );
            if before.phase() == Phase::Closed {
                assert_eq!(after, before, "{cell}: closed is terminal");
            }
            checked = checked.saturating_add(1);
        }
    }
    assert_eq!(checked, 9 * 15);
}
