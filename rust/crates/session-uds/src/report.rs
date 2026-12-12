//! What the transport tells its owner: every session event and every transport failure.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use session::Delivered;

use crate::codec::EncodeError;

/// Numbers the connections of one `accept` or `initiate` run, from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnectionId(u64);

impl ConnectionId {
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The first id, then each next one; `None` once 2^64 - 1 ids are used.
    pub(crate) fn following(previous: Option<Self>) -> Option<Self> {
        match previous {
            None => Some(Self(1)),
            Some(Self(n)) => n.checked_add(1).map(Self),
        }
    }
}

impl fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// An I/O error reduced to what can be copied into a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoFailure {
    pub kind: io::ErrorKind,
    /// The operating system's error number, when there is one.
    pub os_code: Option<i32>,
}

impl From<&io::Error> for IoFailure {
    fn from(e: &io::Error) -> Self {
        Self {
            kind: e.kind(),
            os_code: e.raw_os_error(),
        }
    }
}

/// Why a peer was not trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerProblem {
    /// The peer process runs as a user other than the expected one.
    WrongUid { uid: u32 },
    /// The peer's credentials could not be read.
    CredentialsUnavailable(IoFailure),
}

/// Why the acceptor turned a connection away before any session started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefuseReason {
    Peer(PeerProblem),
    TooManyConnections { limit: usize },
}

/// Why a connection attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectFailure {
    Io(IoFailure),
    TimedOut,
    Peer(PeerProblem),
}

/// Why a stream stopped working; the session's `Lost` report follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFailure {
    Read(IoFailure),
    Write(IoFailure),
    WriteTimedOut,
    /// A message the session decided to send could not be encoded.
    Encode(EncodeError),
}

/// One record for the owner. Session events carry their connection; the rest describe the
/// transport itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report<A> {
    /// Something a connection's session decided, in order per connection.
    Session {
        connection: ConnectionId,
        event: Delivered<A>,
    },
    /// The application message could not be encoded and was not sent. The session goes on;
    /// the next value is tried when it arrives.
    NotSent {
        connection: ConnectionId,
        error: EncodeError,
    },
    /// The connection's stream failed.
    StreamFailed {
        connection: ConnectionId,
        error: StreamFailure,
    },
    /// The connection had not finished when its shutdown deadline passed and was cut off; its
    /// Logout exchange did not complete. Each connection reports its session's change to
    /// `Closed` exactly once:
    /// - cut off by its own task while the session was open: `Forced`, then the change to
    ///   `Closed` and `Lost { reason: Disconnected }`;
    /// - cut off while writing after the session had already closed (answering the peer's
    ///   Logout, say): the change to `Closed` and its reason came first, and `Forced` is last;
    /// - aborted by the acceptor (a task stuck past the deadline): `Forced` is last, and the
    ///   change to `Closed` appears only if the session reached it before.
    Forced { connection: ConnectionId },
    /// The connection's task panicked (in the report callback or the codec). It ended without
    /// its final reports; the acceptor drains the other connections and returns the first
    /// such failure.
    TaskFailed { connection: ConnectionId },
    /// The acceptor closed a new connection without starting a session.
    Refused { reason: RefuseReason },
    /// `accept` failed. With `retry_in` it is temporary and retried after that delay; without,
    /// it is fatal and the acceptor drains its connections and returns the error.
    AcceptFailed {
        error: IoFailure,
        retry_in: Option<Duration>,
    },
    /// A connection attempt failed; the next one follows after `retry_in`.
    ConnectFailed {
        error: ConnectFailure,
        retry_in: Duration,
    },
    /// The initiator's connection ended; the next attempt follows after `retry_in`.
    Reconnecting { retry_in: Duration },
}

/// The owner's receiver of reports. Called synchronously, in order for each connection, and
/// before the wire effects of the same decision; calls for different connections may run
/// concurrently. It must return promptly and must not panic: the transport neither queues nor
/// drops reports, so persisting them (or deciding not to) is the owner's job.
pub type Reports<A> = Arc<dyn Fn(Report<A>) + Send + Sync>;
