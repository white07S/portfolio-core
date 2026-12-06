use std::collections::VecDeque;

use super::*;
use crate::{HeartbeatRange, PeerSet, Timeouts};

pub(super) const CLIENT: &str = "client";
pub(super) const SERVER: &str = "server";
pub(super) const HB: Duration = Duration::from_secs(5);

pub(super) fn ms(v: i64) -> Timestamp {
    Timestamp::from_unix_millis(v)
}

pub(super) fn id(raw: &str) -> CompId {
    CompId::new(raw).unwrap()
}

pub(super) fn hb(secs: u64) -> Heartbeat {
    Heartbeat::from_secs(secs).unwrap()
}

pub(super) fn initiator_config() -> Arc<Config> {
    let role = Role::Initiator {
        target: id(SERVER),
        heartbeat: Heartbeat::new(HB).unwrap(),
    };
    Arc::new(Config::new(id(CLIENT), role, Timeouts::default()).unwrap())
}

pub(super) fn acceptor_config() -> Arc<Config> {
    let role = Role::Acceptor {
        peers: PeerSet::new([id(CLIENT)]).unwrap(),
        heartbeats: HeartbeatRange::default(),
    };
    Arc::new(Config::new(id(SERVER), role, Timeouts::default()).unwrap())
}

pub(super) fn initiator() -> Session {
    Session::new(initiator_config(), ms(0))
}

pub(super) fn acceptor() -> Session {
    Session::new(acceptor_config(), ms(0))
}

pub(super) fn seq(n: u64) -> SeqNum {
    SeqNum::new(n).unwrap()
}

/// A message from `from` to the other party.
pub(super) fn msg(n: u64, from: &str, body: Body<u32>, at: Timestamp) -> Msg<u32> {
    let to = if from == SERVER { CLIENT } else { SERVER };
    Msg {
        seq: seq(n),
        sent_at: at,
        sender: id(from),
        target: id(to),
        body,
    }
}

pub(super) fn sent(actions: &[Action<u32>]) -> Vec<Msg<u32>> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Send(m) => Some(m.clone()),
            Action::Deliver(_) | Action::Disconnect => None,
        })
        .collect()
}

/// Delivered events other than phase changes.
pub(super) fn delivered(actions: &[Action<u32>]) -> Vec<Delivered<u32>> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Deliver(Delivered::StateChanged { .. }) | Action::Send(_) | Action::Disconnect => None,
            Action::Deliver(d) => Some(d.clone()),
        })
        .collect()
}

fn kinds(actions: &[Action<u32>]) -> Vec<&'static str> {
    sent(actions)
        .iter()
        .map(|m| match m.body {
            Body::Logon { .. } => "A",
            Body::Heartbeat { .. } => "0",
            Body::TestRequest { .. } => "1",
            Body::Reject { .. } => "3",
            Body::Logout { .. } => "5",
            Body::App(_) => "app",
        })
        .collect()
}

fn recv(s: &Session, m: Msg<u32>, now: Timestamp) -> (Session, Vec<Action<u32>>) {
    step(s, Event::Received { msg: m, now })
}

fn tick(s: &Session, now: i64) -> (Session, Vec<Action<u32>>) {
    step(s, Event::Tick { now: ms(now) })
}

/// Initiator and acceptor after a completed Logon exchange at t = 0.
pub(super) fn pair() -> (Session, Session) {
    let (i, a1) = step::<u32>(&initiator(), Event::Start { now: ms(0) });
    let logon = sent(&a1).remove(0);
    let (a, a2) = recv(&acceptor(), logon, ms(0));
    let (i, _) = recv(&i, sent(&a2).remove(0), ms(0));
    assert_eq!((i.phase(), a.phase()), (Phase::Active, Phase::Active));
    (i, a)
}

#[test]
fn logon_is_echoed_with_the_initiators_heartbeat() {
    let (i, a1) = step::<u32>(&initiator(), Event::Start { now: ms(0) });
    assert_eq!(kinds(&a1), ["A"]);
    let (a, a2) = recv(&acceptor(), sent(&a1).remove(0), ms(10));
    assert_eq!(kinds(&a2), ["A"]);
    assert_eq!(
        a.heartbeat(),
        Some(hb(5)),
        "the acceptor takes the initiator's HeartBtInt"
    );
    assert_eq!(a.peer(), Some(&id(CLIENT)));
    assert_eq!(
        delivered(&a2),
        [Delivered::Established {
            peer: id(CLIENT),
            heartbeat: hb(5)
        }]
    );
    let reply = sent(&a2).remove(0);
    assert_eq!((reply.sender, reply.target), (id(SERVER), id(CLIENT)));
    let (i, a3) = recv(&i, sent(&a2).remove(0), ms(20));
    assert_eq!(i.phase(), Phase::Active);
    assert_eq!(
        delivered(&a3),
        [Delivered::Established {
            peer: id(SERVER),
            heartbeat: hb(5)
        }]
    );
}

#[test]
fn acceptor_refuses_a_heartbeat_outside_its_range_and_unknown_initiators() {
    let logon = |from: &str, secs| msg(1, from, Body::Logon { heartbeat: hb(secs) }, ms(0));
    let (a, acts) = recv(&acceptor(), logon(CLIENT, 61), ms(0));
    assert_eq!(a.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts)[0],
        Delivered::Refused(Refusal::Rejected {
            ref_seq: seq(1),
            reason: RejectReason::ValueOutOfRange
        })
    );
    let (a, acts) = recv(&acceptor(), logon("intruder", 5), ms(0));
    assert_eq!(a.phase(), Phase::Closed);
    let reject = sent(&acts).remove(0);
    assert_eq!(
        reject.target,
        id("intruder"),
        "the refusal goes back to its sender"
    );
    assert!(matches!(
        reject.body,
        Body::Reject {
            reason: RejectReason::WrongSender,
            ..
        }
    ));
}

#[test]
fn anything_before_logon_or_no_logon_in_time_ends_the_connection() {
    let a = acceptor();
    let hb_msg = msg(1, CLIENT, Body::Heartbeat { test_req_id: None }, ms(0));
    let (a2, acts) = recv(&a, hb_msg, ms(1));
    assert_eq!(a2.phase(), Phase::Closed);
    assert_eq!(kinds(&acts), ["3", "5"], "reject, logout, disconnect");
    let (a3, acts) = tick(&a, 10_000);
    assert_eq!(a3.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts),
        [Delivered::Lost {
            reason: LogoutReason::LogonTimeout
        }]
    );
    let (_, acts) = tick(&a, 9_999);
    assert!(acts.is_empty());
}

#[test]
fn heartbeats_follow_quickfix_timing() {
    let (i, _) = pair();
    // Nothing sent for HeartBtInt -> Heartbeat (receiving keeps going, so no TestRequest).
    let (i, acts) = tick(&i, 4_999);
    assert!(acts.is_empty());
    let (_, acts) = tick(&i, 5_000);
    assert_eq!(kinds(&acts), ["0"]);
}

#[test]
fn silence_brings_a_test_request_at_1_2_and_disconnect_at_2_4_heartbeats() {
    let (i, _) = pair();
    let (i, acts) = tick(&i, 5_999);
    assert_eq!(kinds(&acts), ["0"], "a heartbeat first");
    let (i, acts) = tick(&i, 6_000);
    assert_eq!(kinds(&acts), ["1"], "1.2 x 5 s");
    let (i, acts) = tick(&i, 11_000);
    assert!(
        acts.is_empty(),
        "test request outstanding: no heartbeat, next request at 2.4 x would be the timeout"
    );
    let (i, acts) = tick(&i, 11_999);
    assert!(acts.is_empty());
    let (i, acts) = tick(&i, 12_000);
    assert_eq!(i.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts),
        [Delivered::Lost {
            reason: LogoutReason::HeartbeatTimeout
        }]
    );
}

#[test]
fn a_test_request_is_answered_with_its_id_and_clears_the_counter() {
    let (i, a) = pair();
    let (i, acts) = tick(&i, 6_000);
    let probe = sent(&acts).remove(0);
    let Body::TestRequest { id: probe_id } = probe.body else {
        panic!("{probe:?}");
    };
    let (_, acts) = recv(&a, probe, ms(6_001));
    let reply = sent(&acts).remove(0);
    assert_eq!(
        reply.body,
        Body::Heartbeat {
            test_req_id: Some(probe_id)
        }
    );
    let (i, _) = recv(&i, reply, ms(6_002));
    let (i, acts) = tick(&i, 11_002);
    assert_eq!(kinds(&acts), ["0"], "counter cleared: back to plain heartbeats");
    assert_eq!(i.phase(), Phase::Active);
}

#[test]
fn sequence_errors_end_the_session_and_say_which_number_was_expected() {
    let (_, a) = pair();
    let gap = msg(3, CLIENT, Body::Heartbeat { test_req_id: None }, ms(1));
    let (a2, acts) = recv(&a, gap.clone(), ms(1));
    assert_eq!(a2.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts),
        [
            Delivered::Refused(Refusal::OutOfSequence {
                expected: seq(2),
                received: seq(3)
            }),
            Delivered::Lost {
                reason: LogoutReason::SequenceError
            }
        ]
    );
    let dup = Msg { seq: seq(1), ..gap };
    let (a3, _) = recv(&a, dup, ms(1));
    assert_eq!(a3.phase(), Phase::Closed, "too low without PossDup");
}

#[test]
fn stale_sending_time_wrong_sender_and_wrong_target_are_rejected() {
    let (_, a) = pair();
    let old = msg(2, CLIENT, Body::Heartbeat { test_req_id: None }, ms(0));
    let (_, acts) = recv(&a, old.clone(), ms(120_001));
    assert_eq!(kinds(&acts), ["3", "5"]);
    for (m, reason) in [
        (
            Msg {
                sender: id("other"),
                ..old.clone()
            },
            RejectReason::WrongSender,
        ),
        (
            Msg {
                target: id("other"),
                ..old
            },
            RejectReason::WrongTarget,
        ),
    ] {
        let (s, acts) = recv(&a, m, ms(1));
        assert_eq!(s.phase(), Phase::Closed);
        assert_eq!(
            delivered(&acts)[0],
            Delivered::Refused(Refusal::Rejected {
                ref_seq: seq(2),
                reason
            })
        );
        assert!(sent(&acts).iter().any(|m| m.body
            == Body::Reject {
                ref_seq: Some(seq(2)),
                reason
            }));
    }
}

#[test]
fn logout_is_answered_and_tells_a_planned_stop_from_a_failure() {
    let (i, a) = pair();
    let (i2, acts) = step::<u32>(&i, Event::Close { now: ms(100) });
    assert_eq!(i2.phase(), Phase::LogoutSent { at: ms(100) });
    let logout = sent(&acts).remove(0);
    let (a2, acts) = recv(&a, logout, ms(101));
    assert_eq!(a2.phase(), Phase::Closed);
    assert_eq!(kinds(&acts), ["5"], "logout answered");
    assert_eq!(
        delivered(&acts),
        [Delivered::PeerLoggedOut {
            reason: LogoutReason::Shutdown
        }]
    );
    let (i3, acts) = recv(&i2, sent(&acts).remove(0), ms(102));
    assert_eq!(i3.phase(), Phase::Closed);
    assert_eq!(
        acts,
        [
            Action::Deliver(Delivered::StateChanged {
                from: Phase::LogoutSent { at: ms(100) },
                to: Phase::Closed,
                at: ms(102)
            }),
            Action::Disconnect
        ],
        "our logout acknowledged: just close"
    );
    let (_, acts) = tick(&i2, 2_100);
    assert_eq!(
        delivered(&acts),
        [Delivered::Lost {
            reason: LogoutReason::LogoutTimeout
        }]
    );
}

#[test]
fn application_messages_flow_only_on_an_active_session_and_are_never_dropped_silently() {
    let (_, acts) = step(&initiator(), Event::Send { msg: 7, now: ms(0) });
    assert_eq!(
        acts,
        [Action::Deliver(Delivered::Ignored {
            request: Request::Send,
            phase: Phase::Connected
        })]
    );
    let (i, a) = pair();
    let (_, acts) = step(&i, Event::Send { msg: 7, now: ms(1) });
    let (_, acts) = recv(&a, sent(&acts).remove(0), ms(2));
    assert_eq!(delivered(&acts), [Delivered::Alive, Delivered::App(7)]);
}

#[test]
fn close_before_active_and_garbage_after_our_logout_are_reported() {
    let (s, acts) = step::<u32>(&initiator(), Event::Close { now: ms(1) });
    assert_eq!(s.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts),
        [Delivered::Lost {
            reason: LogoutReason::Shutdown
        }]
    );
    let (i, _) = pair();
    let (i, _) = step::<u32>(&i, Event::Close { now: ms(1) });
    let (i, acts) = step::<u32>(
        &i,
        Event::Garbled {
            reason: Garbled::DuplicateField,
            now: ms(2),
        },
    );
    assert_eq!(i.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts),
        [
            Delivered::Refused(Refusal::Garbled(Garbled::DuplicateField)),
            Delivered::Lost {
                reason: LogoutReason::ProtocolError
            }
        ]
    );
    assert_eq!(kinds(&acts), ["3"], "no second Logout after ours");
}

#[test]
fn an_acceptor_cannot_address_garbage_before_logon_but_still_reports_it() {
    let (a, acts) = step::<u32>(
        &acceptor(),
        Event::Garbled {
            reason: Garbled::NotUtf8,
            now: ms(1),
        },
    );
    assert_eq!(a.phase(), Phase::Closed);
    assert!(sent(&acts).is_empty());
    assert_eq!(
        delivered(&acts),
        [
            Delivered::Refused(Refusal::Garbled(Garbled::NotUtf8)),
            Delivered::Lost {
                reason: LogoutReason::ProtocolError
            }
        ]
    );
}

#[test]
fn the_peer_rejecting_our_message_is_reported() {
    let (i, _) = pair();
    let body = Body::Reject {
        ref_seq: None,
        reason: RejectReason::Malformed,
    };
    let (i, acts) = recv(&i, msg(2, SERVER, body, ms(1)), ms(1));
    assert_eq!(i.phase(), Phase::Active);
    assert_eq!(
        delivered(&acts),
        [
            Delivered::Alive,
            Delivered::PeerRejected {
                ref_seq: None,
                reason: RejectReason::Malformed
            }
        ]
    );
}

type Queue = VecDeque<(i64, Msg<u32>)>;

/// Linear congruential generator; the seed is printed by the test that uses it.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        i64::try_from((self.0 >> 33).checked_rem(n).unwrap()).unwrap()
    }
}

/// One end's turn: take what has arrived, tick, put what it sends on the other queue.
fn advance(who: &mut Session, inbox: &mut Queue, outbox: &mut Queue, now: i64, rng: &mut Lcg) {
    let mut acts = Vec::new();
    while inbox.front().is_some_and(|(due, _)| *due <= now) {
        let (_, m) = inbox.pop_front().unwrap();
        let (s, x) = recv(who, m, ms(now));
        *who = s;
        acts.extend(x);
    }
    let (s, x) = tick(who, now);
    *who = s;
    acts.extend(x);
    for act in acts {
        match act {
            Action::Send(m) => {
                let due = now.checked_add(rng.below(2_000)).unwrap();
                let due = outbox.back().map_or(due, |(d, _)| due.max(*d));
                outbox.push_back((due, m));
            }
            Action::Disconnect => panic!("disconnected at {now} ms"),
            Action::Deliver(Delivered::Lost { reason }) => panic!("lost: {reason:?} at {now} ms"),
            Action::Deliver(_) => {}
        }
    }
}

/// Simulation: both ends exchange over a perfect channel with delays below half a heartbeat,
/// ticking every 250 ms for an hour. Nothing may time out and every message must arrive in
/// sequence.
#[test]
fn two_healthy_ends_stay_up_for_an_hour() {
    let seed = 0x5EED_00F1_u64;
    println!("seed {seed:#x}");
    let mut rng = Lcg(seed);
    let (mut i, mut a) = pair();
    let (mut to_a, mut to_i): (Queue, Queue) = (VecDeque::new(), VecDeque::new());
    for now in (250..=3_600_000).step_by(250) {
        advance(&mut i, &mut to_i, &mut to_a, now, &mut rng);
        advance(&mut a, &mut to_a, &mut to_i, now, &mut rng);
    }
    assert_eq!((i.phase(), a.phase()), (Phase::Active, Phase::Active));
}

/// Folds `events` through `step` from `start`, returning every intermediate session and the
/// concatenated actions.
fn replay(start: &Session, events: &[Event<u32>]) -> (Vec<Session>, Vec<Action<u32>>) {
    let mut sessions = vec![start.clone()];
    let mut actions = Vec::new();
    for e in events {
        let (next, acts) = step(sessions.last().unwrap(), e.clone());
        sessions.push(next);
        actions.extend(acts);
    }
    (sessions, actions)
}

/// The recorded inputs of a session that logs on, falls silent until it probes the peer,
/// receives an application message, and logs out.
fn recorded_inputs() -> Vec<Event<u32>> {
    vec![
        Event::Start { now: ms(0) },
        Event::Received {
            msg: msg(1, SERVER, Body::Logon { heartbeat: hb(5) }, ms(0)),
            now: ms(0),
        },
        Event::Tick { now: ms(5_000) },
        Event::Tick { now: ms(6_000) },
        Event::Send {
            msg: 11,
            now: ms(6_100),
        },
        Event::Received {
            msg: msg(2, SERVER, Body::App(12), ms(6_200)),
            now: ms(6_200),
        },
        Event::Close { now: ms(7_000) },
        Event::Received {
            msg: msg(
                3,
                SERVER,
                Body::Logout {
                    reason: LogoutReason::Shutdown,
                },
                ms(7_001),
            ),
            now: ms(7_001),
        },
    ]
}

#[test]
fn replaying_the_recorded_inputs_rebuilds_every_session_and_action() {
    let inputs = recorded_inputs();
    let (live, live_actions) = replay(&initiator(), &inputs);
    // A checkpoint with a probe outstanding: after the Tick at 6 s.
    let checkpoint = &live[4];
    assert_eq!(checkpoint.outstanding_test, Some(TestReqId::new(1)));
    assert_eq!(checkpoint.test_requests, 1);
    let (prefix, prefix_actions) = replay(&initiator(), &inputs[..4]);
    assert_eq!(prefix.last(), Some(checkpoint));
    // Resuming from the checkpoint gives the same end and the same remaining actions.
    let (rest, rest_actions) = replay(checkpoint, &inputs[4..]);
    assert_eq!(rest.last(), live.last());
    let mut joined = prefix_actions;
    joined.extend(rest_actions);
    assert_eq!(joined, live_actions);
    // A second full replay is identical, session by session.
    assert_eq!(
        replay(&initiator(), &inputs),
        (live.clone(), live_actions.clone())
    );
    // And the phases rebuilt from the reports match the live sessions.
    let mut rebuilt = Phase::Connected;
    for record in &live_actions {
        if let Action::Deliver(Delivered::StateChanged { from, to, .. }) = record {
            assert_eq!(*from, rebuilt);
            rebuilt = *to;
        }
    }
    assert_eq!(Some(rebuilt), live.last().map(Session::phase));
    assert_eq!(rebuilt, Phase::Closed);
}

#[test]
fn an_exhausted_inbound_sequence_ends_the_session_after_the_last_message() {
    let (_, mut a) = pair();
    let last = SeqNum::new(u64::MAX).unwrap();
    a.next_in = last;
    let (a, acts) = recv(&a, msg(u64::MAX, CLIENT, Body::App(5), ms(1)), ms(1));
    assert_eq!(a.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts),
        [
            Delivered::Alive,
            Delivered::App(5),
            Delivered::Lost {
                reason: LogoutReason::SequenceExhausted
            }
        ]
    );
    // Without the check the same number would be accepted again.
    let (again, _) = recv(&a, msg(u64::MAX, CLIENT, Body::App(5), ms(2)), ms(2));
    assert_eq!(again, a, "closed: nothing more is delivered");
}

#[test]
fn an_exhausted_outbound_sequence_sends_the_last_number_once_and_ends() {
    let (mut i, _) = pair();
    i.next_out = SeqNum::new(u64::MAX);
    let (i, acts) = step(&i, Event::Send { msg: 1, now: ms(1) });
    assert_eq!(
        sent(&acts).iter().map(|m| m.seq.get()).collect::<Vec<_>>(),
        [u64::MAX]
    );
    assert_eq!(i.phase(), Phase::Closed);
    assert_eq!(
        delivered(&acts),
        [Delivered::Lost {
            reason: LogoutReason::SequenceExhausted
        }]
    );
}

#[test]
fn unrelated_test_response_does_not_clear_pending_probe_including_id_wrap() {
    let (mut s, _) = pair();
    s.next_test_id = TestReqId::new(u32::MAX);
    let (s, _) = tick(&s, 6_000);
    let reply = |probe| {
        msg(
            2,
            SERVER,
            Body::Heartbeat {
                test_req_id: Some(TestReqId::new(probe)),
            },
            ms(6_000),
        )
    };
    let (after, _) = recv(&s, reply(7), ms(6_000));
    assert_eq!(after.outstanding_test, Some(TestReqId::new(u32::MAX)));
    let (after, _) = recv(&s, reply(u32::MAX), ms(6_000));
    assert_eq!(after.outstanding_test, None);
    assert_eq!(after.next_test_id, TestReqId::new(0));
}

#[test]
fn sending_time_accepts_the_boundary_but_rejects_future_skew() {
    let logon = |at| Event::Received {
        msg: msg(1, CLIENT, Body::Logon { heartbeat: hb(5) }, ms(at)),
        now: ms(0),
    };
    assert_eq!(step(&acceptor(), logon(120_000)).0.phase(), Phase::Active);
    assert_eq!(step(&acceptor(), logon(120_001)).0.phase(), Phase::Closed);
    assert_eq!(step(&acceptor(), logon(-120_000)).0.phase(), Phase::Active);
}
