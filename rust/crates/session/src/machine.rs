//! A FIX-style session between two named parties, with QuickFIX's timing:
//! - Logon (A) first; the acceptor answers with its own Logon carrying the same HeartBtInt.
//!   Anything else first, or no completed Logon within the logon timeout, ends the connection.
//! - Heartbeat (0) when nothing was sent for HeartBtInt (and no TestRequest is outstanding).
//! - TestRequest (1) when nothing was received for 1.2 x (n + 1) x HeartBtInt; the peer
//!   answers with a Heartbeat echoing its id. Silence for 2.4 x HeartBtInt: the peer is dead.
//! - Logout (5) is answered with Logout, then both sides close; the logout timeout bounds it.
//! - Every message carries MsgSeqNum (34), SendingTime (52), SenderCompID (49) and
//!   TargetCompID (56). A wrong number, a SendingTime off by more than the configured latency,
//!   or a wrong CompId ends the session.
//!
//! Left out on purpose: ResendRequest (2), SequenceReset (4), PossDupFlag and message
//! persistence. A sequence gap ends the session, and the next Logon starts both sides at 1
//! again (ResetOnLogon). Application messages are opaque values of type `A`.
//!
//! [`step`] is the only function that changes a session; it returns its effects as data.

use std::sync::Arc;
use std::time::Duration;

use crate::{
    CompId, Config, Garbled, Heartbeat, LogoutReason, RejectReason, Role, SeqNum, TestReqId, Timestamp,
};

/// A message body. `A` is the application's own message type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body<A> {
    /// A: every Logon resets sequence numbers (ResetSeqNumFlag 141 = Y).
    Logon { heartbeat: Heartbeat },
    /// 0: `test_req_id` (112) when answering a TestRequest.
    Heartbeat { test_req_id: Option<TestReqId> },
    /// 1
    TestRequest { id: TestReqId },
    /// 3: `ref_seq` = RefSeqNum (45), absent when the refused frame had no readable number.
    Reject {
        ref_seq: Option<SeqNum>,
        reason: RejectReason,
    },
    /// 5: reason in Text (58).
    Logout { reason: LogoutReason },
    /// An application message.
    App(A),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg<A> {
    /// MsgSeqNum (34), from 1 per connection.
    pub seq: SeqNum,
    /// SendingTime (52).
    pub sent_at: Timestamp,
    /// SenderCompID (49).
    pub sender: CompId,
    /// TargetCompID (56).
    pub target: CompId,
    pub body: Body<A>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Connected; Logon not yet sent (initiator) or not yet received (acceptor).
    Connected,
    /// The initiator's Logon is out, the answer has not arrived.
    LogonSent,
    Active,
    /// We sent Logout at `at` and wait for the peer's.
    LogoutSent {
        at: Timestamp,
    },
    /// Terminal.
    Closed,
}

/// A local request, named in [`Delivered::Ignored`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Start,
    Close,
    Send,
}

/// Why we refused what the peer sent. The session ends after every refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The frame could not be decoded.
    Garbled(Garbled),
    /// A decoded message was refused with a Reject.
    Rejected { ref_seq: SeqNum, reason: RejectReason },
    /// MsgSeqNum was not the expected one (a gap, a duplicate or a replay).
    OutOfSequence { expected: SeqNum, received: SeqNum },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event<A> {
    /// The initiator's first action after connecting.
    Start {
        now: Timestamp,
    },
    Received {
        msg: Msg<A>,
        now: Timestamp,
    },
    /// A frame that could not be decoded.
    Garbled {
        reason: Garbled,
        now: Timestamp,
    },
    Tick {
        now: Timestamp,
    },
    /// Send an application message. Only an active session sends it.
    Send {
        msg: A,
        now: Timestamp,
    },
    /// The transport ended or failed; no further writes are possible.
    Disconnected {
        now: Timestamp,
    },
    /// Local orderly stop.
    Close {
        now: Timestamp,
    },
}

/// What the session tells its owner. Every failure is reported with its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivered<A> {
    /// Every phase change, first among the step's actions.
    StateChanged {
        from: Phase,
        to: Phase,
        at: Timestamp,
    },
    Established {
        peer: CompId,
        heartbeat: Heartbeat,
    },
    /// A valid message from the peer: it is alive.
    Alive,
    /// An application message from the peer.
    App(A),
    /// The peer refused one of our messages (the session continues).
    PeerRejected {
        ref_seq: Option<SeqNum>,
        reason: RejectReason,
    },
    /// The peer ended the session with this reason.
    PeerLoggedOut {
        reason: LogoutReason,
    },
    /// We refused what the peer sent; a `Lost` follows.
    Refused(Refusal),
    /// A local request that does not apply in this phase; nothing was done.
    Ignored {
        request: Request,
        phase: Phase,
    },
    /// The session ended without the peer's Logout: we ended it (the reason says why, and
    /// `Shutdown` means a local stop before the session was active), or the connection broke.
    Lost {
        reason: LogoutReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action<A> {
    Send(Msg<A>),
    Deliver(Delivered<A>),
    /// Close the connection now.
    Disconnect,
}

/// One connection's session state. Build it with [`Session::new`], change it with [`step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    config: Arc<Config>,
    phase: Phase,
    /// The peer, known once Logon succeeded.
    peer: Option<CompId>,
    /// Set from the configuration for an initiator and by the Logon for an acceptor; always
    /// set once the session is active.
    heartbeat: Option<Heartbeat>,
    /// `None` once every number has been sent on this connection.
    next_out: Option<SeqNum>,
    next_in: SeqNum,
    connected_at: Timestamp,
    last_sent: Timestamp,
    last_received: Timestamp,
    test_requests: u32,
    outstanding_test: Option<TestReqId>,
    next_test_id: TestReqId,
}

impl Session {
    /// A fresh connection, opened at `now`.
    #[must_use]
    pub fn new(config: Arc<Config>, now: Timestamp) -> Self {
        let heartbeat = match config.role() {
            Role::Initiator { heartbeat, .. } => Some(*heartbeat),
            Role::Acceptor { .. } => None,
        };
        Self {
            config,
            phase: Phase::Connected,
            peer: None,
            heartbeat,
            next_out: Some(SeqNum::FIRST),
            next_in: SeqNum::FIRST,
            connected_at: now,
            last_sent: now,
            last_received: now,
            test_requests: 0,
            outstanding_test: None,
            next_test_id: TestReqId::new(1),
        }
    }

    #[must_use]
    pub fn phase(&self) -> Phase {
        self.phase
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The peer once Logon succeeded.
    #[must_use]
    pub fn peer(&self) -> Option<&CompId> {
        self.peer.as_ref()
    }

    /// The agreed heartbeat; `None` for an acceptor before Logon.
    #[must_use]
    pub fn heartbeat(&self) -> Option<Heartbeat> {
        self.heartbeat
    }

    fn is_initiator(&self) -> bool {
        matches!(self.config.role(), Role::Initiator { .. })
    }
}

struct Out<A> {
    s: Session,
    actions: Vec<Action<A>>,
    /// The sender of the message being handled, so that an acceptor can address a refusal
    /// before Logon has named the peer.
    reply_to: Option<CompId>,
    /// A sequence number could not advance in this step; the session ends with it.
    exhausted: bool,
}

impl<A> Out<A> {
    fn target(&self) -> Option<CompId> {
        match (&self.s.peer, self.s.config.role()) {
            (Some(peer), Role::Initiator { .. } | Role::Acceptor { .. }) => Some(peer.clone()),
            (None, Role::Initiator { target, .. }) => Some(target.clone()),
            (None, Role::Acceptor { .. }) => self.reply_to.clone(),
        }
    }

    /// Queues a message to the peer. Only an acceptor refusing an unreadable frame before
    /// Logon has nobody to address; it sends nothing and the refusal is still reported.
    fn send(&mut self, body: Body<A>, now: Timestamp) {
        let Some(target) = self.target() else {
            return;
        };
        let Some(seq) = self.s.next_out else {
            self.exhausted = true;
            return;
        };
        let msg = Msg {
            seq,
            sent_at: now,
            sender: self.s.config.me().clone(),
            target,
            body,
        };
        self.s.next_out = seq.next();
        if self.s.next_out.is_none() {
            self.exhausted = true;
        }
        self.s.last_sent = now;
        self.actions.push(Action::Send(msg));
    }

    fn deliver(&mut self, d: Delivered<A>) {
        self.actions.push(Action::Deliver(d));
    }

    fn close(&mut self) {
        self.s.phase = Phase::Closed;
        self.actions.push(Action::Disconnect);
    }

    /// Ends the session after a refusal: report it, send the Reject (if any) and our Logout
    /// (unless one is out already), disconnect, report the loss.
    fn refuse(
        &mut self,
        now: Timestamp,
        refusal: Refusal,
        reject: Option<(Option<SeqNum>, RejectReason)>,
        reason: LogoutReason,
    ) {
        self.deliver(Delivered::Refused(refusal));
        if let Some((ref_seq, why)) = reject {
            self.send(Body::Reject { ref_seq, reason: why }, now);
        }
        match self.s.phase {
            Phase::Connected | Phase::LogonSent | Phase::Active => {
                self.send(Body::Logout { reason }, now);
            }
            Phase::LogoutSent { .. } | Phase::Closed => {}
        }
        self.lose(reason);
    }

    fn reject(&mut self, now: Timestamp, ref_seq: SeqNum, reason: RejectReason) {
        self.refuse(
            now,
            Refusal::Rejected { ref_seq, reason },
            Some((Some(ref_seq), reason)),
            match reason {
                RejectReason::StaleSendingTime => LogoutReason::StaleSendingTime,
                RejectReason::Malformed
                | RejectReason::WrongSender
                | RejectReason::WrongTarget
                | RejectReason::ValueOutOfRange
                | RejectReason::NotExpected => LogoutReason::ProtocolError,
            },
        );
    }

    fn out_of_sequence(&mut self, now: Timestamp, expected: SeqNum, received: SeqNum) {
        self.refuse(
            now,
            Refusal::OutOfSequence { expected, received },
            None,
            LogoutReason::SequenceError,
        );
    }

    /// Close without a Logout and report why.
    fn lose(&mut self, reason: LogoutReason) {
        self.close();
        self.deliver(Delivered::Lost { reason });
    }

    fn ignore(&mut self, request: Request) {
        let phase = self.s.phase;
        self.deliver(Delivered::Ignored { request, phase });
    }
}

/// `k` tenths of `d`, exactly (integer milliseconds).
fn tenths(d: Duration, k: u64) -> Duration {
    let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(ms.saturating_mul(k).saturating_div(10))
}

/// The transition function: the next session and what to do, as data. Pure: all time comes
/// in with the event. A closed session ignores every event and returns no actions.
#[must_use]
pub fn step<A>(session: &Session, event: Event<A>) -> (Session, Vec<Action<A>>) {
    let mut o = Out {
        s: session.clone(),
        actions: Vec::new(),
        reply_to: None,
        exhausted: false,
    };
    if o.s.phase == Phase::Closed {
        return (o.s, o.actions);
    }
    let at = match &event {
        Event::Start { now }
        | Event::Received { now, .. }
        | Event::Garbled { now, .. }
        | Event::Tick { now }
        | Event::Send { now, .. }
        | Event::Close { now }
        | Event::Disconnected { now } => *now,
    };
    match event {
        Event::Disconnected { .. } => o.lose(LogoutReason::Disconnected),
        Event::Start { now } => start(&mut o, now),
        Event::Garbled { reason, now } => o.refuse(
            now,
            Refusal::Garbled(reason),
            Some((None, RejectReason::Malformed)),
            LogoutReason::ProtocolError,
        ),
        Event::Received { msg, now } => received(&mut o, msg, now),
        Event::Tick { now } => tick(&mut o, now),
        Event::Send { msg, now } => match o.s.phase {
            Phase::Active => o.send(Body::App(msg), now),
            Phase::Connected | Phase::LogonSent | Phase::LogoutSent { .. } | Phase::Closed => {
                o.ignore(Request::Send);
            }
        },
        Event::Close { now } => match o.s.phase {
            Phase::Active => {
                o.send(
                    Body::Logout {
                        reason: LogoutReason::Shutdown,
                    },
                    now,
                );
                o.s.phase = Phase::LogoutSent { at: now };
            }
            // Nothing is established, so there is no Logout to exchange.
            Phase::Connected | Phase::LogonSent => o.lose(LogoutReason::Shutdown),
            Phase::LogoutSent { .. } | Phase::Closed => o.ignore(Request::Close),
        },
    }
    // Checked after the step's own effects, so the last numbered message is still handled.
    if o.exhausted && o.s.phase != Phase::Closed {
        o.lose(LogoutReason::SequenceExhausted);
    }
    if session.phase != o.s.phase {
        o.actions.insert(
            0,
            Action::Deliver(Delivered::StateChanged {
                from: session.phase,
                to: o.s.phase,
                at,
            }),
        );
    }
    (o.s, o.actions)
}

fn start<A>(o: &mut Out<A>, now: Timestamp) {
    let proposal = match o.s.config.role() {
        Role::Initiator { heartbeat, .. } => Some(*heartbeat),
        Role::Acceptor { .. } => None,
    };
    if let (Some(heartbeat), Phase::Connected) = (proposal, o.s.phase) {
        o.send(Body::Logon { heartbeat }, now);
        o.s.phase = Phase::LogonSent;
    } else {
        o.ignore(Request::Start);
    }
}

fn received<A>(o: &mut Out<A>, msg: Msg<A>, now: Timestamp) {
    o.s.last_received = now;
    o.reply_to = Some(msg.sender.clone());
    // SendingTime accuracy (QuickFIX: CheckLatency / MaxLatency).
    let skew = if msg.sent_at > now {
        msg.sent_at.since(now)
    } else {
        now.since(msg.sent_at)
    };
    if skew > o.s.config.timeouts().max_latency() {
        o.reject(now, msg.seq, RejectReason::StaleSendingTime);
        return;
    }
    match o.s.phase {
        Phase::Connected | Phase::LogonSent => logon(o, msg, now),
        Phase::Active | Phase::LogoutSent { .. } => active(o, msg, now),
        Phase::Closed => {}
    }
}

fn logon<A>(o: &mut Out<A>, msg: Msg<A>, now: Timestamp) {
    let Body::Logon { heartbeat } = msg.body else {
        o.reject(now, msg.seq, RejectReason::NotExpected);
        return;
    };
    if msg.seq != SeqNum::FIRST {
        o.out_of_sequence(now, SeqNum::FIRST, msg.seq);
        return;
    }
    if msg.target != *o.s.config.me() {
        o.reject(now, msg.seq, RejectReason::WrongTarget);
        return;
    }
    let config = Arc::clone(&o.s.config);
    let (sender_ok, heartbeat_ok, expected_phase) = match config.role() {
        Role::Initiator {
            target,
            heartbeat: ours,
        } => (msg.sender == *target, heartbeat == *ours, Phase::LogonSent),
        Role::Acceptor { peers, heartbeats } => (
            peers.contains(&msg.sender),
            heartbeats.contains(heartbeat),
            Phase::Connected,
        ),
    };
    if !sender_ok {
        o.reject(now, msg.seq, RejectReason::WrongSender);
    } else if o.s.phase != expected_phase {
        // An initiator that receives a Logon before sending its own.
        o.reject(now, msg.seq, RejectReason::NotExpected);
    } else if !heartbeat_ok {
        o.reject(now, msg.seq, RejectReason::ValueOutOfRange);
    } else {
        o.s.heartbeat = Some(heartbeat);
        o.s.peer = Some(msg.sender.clone());
        o.s.next_in = SeqNum::AFTER_LOGON;
        if !o.s.is_initiator() {
            o.send(Body::Logon { heartbeat }, now);
        }
        o.s.phase = Phase::Active;
        o.deliver(Delivered::Established {
            peer: msg.sender,
            heartbeat,
        });
    }
}

fn active<A>(o: &mut Out<A>, msg: Msg<A>, now: Timestamp) {
    if Some(&msg.sender) != o.s.peer.as_ref() {
        o.reject(now, msg.seq, RejectReason::WrongSender);
        return;
    }
    if msg.target != *o.s.config.me() {
        o.reject(now, msg.seq, RejectReason::WrongTarget);
        return;
    }
    if msg.seq != o.s.next_in {
        // Too low: a duplicate or a replay (no PossDup here). Too high: a gap. Either is a bug
        // on a reliable stream; the session restarts from 1 on the next Logon.
        let expected = o.s.next_in;
        o.out_of_sequence(now, expected, msg.seq);
        return;
    }
    match o.s.next_in.next() {
        Some(next) => o.s.next_in = next,
        None => o.exhausted = true,
    }
    match msg.body {
        Body::Heartbeat { test_req_id } => {
            if test_req_id.is_some() && test_req_id == o.s.outstanding_test {
                o.s.test_requests = 0;
                o.s.outstanding_test = None;
            }
            o.deliver(Delivered::Alive);
        }
        Body::TestRequest { id } => {
            o.send(
                Body::Heartbeat {
                    test_req_id: Some(id),
                },
                now,
            );
            o.deliver(Delivered::Alive);
        }
        Body::App(app) => {
            o.deliver(Delivered::Alive);
            o.deliver(Delivered::App(app));
        }
        Body::Reject { ref_seq, reason } => {
            o.deliver(Delivered::Alive);
            o.deliver(Delivered::PeerRejected { ref_seq, reason });
        }
        Body::Logout { reason } => match o.s.phase {
            Phase::LogoutSent { .. } => o.close(),
            Phase::Connected | Phase::LogonSent | Phase::Active | Phase::Closed => {
                o.send(
                    Body::Logout {
                        reason: LogoutReason::Shutdown,
                    },
                    now,
                );
                o.deliver(Delivered::PeerLoggedOut { reason });
                o.close();
            }
        },
        Body::Logon { .. } => o.reject(now, msg.seq, RejectReason::NotExpected),
    }
}

fn tick<A>(o: &mut Out<A>, now: Timestamp) {
    let timeouts = *o.s.config.timeouts();
    match o.s.phase {
        Phase::Connected | Phase::LogonSent => {
            if now.since(o.s.connected_at) >= timeouts.logon() {
                o.lose(LogoutReason::LogonTimeout);
            }
        }
        Phase::LogoutSent { at } => {
            if now.since(at) >= timeouts.logout() {
                o.lose(LogoutReason::LogoutTimeout);
            }
        }
        Phase::Active => {
            let Some(hb) = o.s.heartbeat.map(Heartbeat::as_duration) else {
                return;
            };
            let silent = now.since(o.s.last_received);
            if silent >= tenths(hb, 24) {
                o.lose(LogoutReason::HeartbeatTimeout);
                return;
            }
            let pending = u64::from(o.s.test_requests);
            if silent >= tenths(hb, pending.saturating_add(1).saturating_mul(12)) {
                let id = o.s.next_test_id;
                o.s.next_test_id = id.next();
                o.s.test_requests = o.s.test_requests.saturating_add(1);
                o.s.outstanding_test = Some(id);
                o.send(Body::TestRequest { id }, now);
            } else if now.since(o.s.last_sent) >= hb && o.s.test_requests == 0 {
                o.send(Body::Heartbeat { test_req_id: None }, now);
            }
        }
        Phase::Closed => {}
    }
}

#[cfg(test)]
mod matrix;
#[cfg(test)]
mod tests;
