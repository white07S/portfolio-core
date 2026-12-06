//! The first events. Each struct is one event type's `data` at its current version (1).

use serde::{Deserialize, Serialize};

/// The sequence numbers at the moment of a session change: the last number sent and the last
/// number received on the connection, `0` while none has been. (The `session` crate numbers
/// messages from 1 on every connection.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceNumbers {
    pub last_sent: u64,
    pub last_received: u64,
}

/// Whether a broker gateway is logged in to its broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    LoggedIn,
    LoggedOut,
}

/// Why a session ended. The names are those of `session::LogoutReason`; a test keeps the two
/// lists equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogoutReason {
    Shutdown,
    HeartbeatTimeout,
    LogonTimeout,
    LogoutTimeout,
    SequenceError,
    SequenceExhausted,
    StaleSendingTime,
    ProtocolError,
    Disconnected,
}

/// `gateway.login_state_changed`: a broker gateway's login state changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayLoginChanged {
    pub state: LoginState,
}

/// `session.logon`: a session with `peer` became active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLogon {
    /// The peer's CompId.
    pub peer: String,
    pub sequence: SequenceNumbers,
}

/// `session.logout`: a session ended, announced by the peer or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLogout {
    /// The peer's CompId; `null` when the session ended before Logon identified one (a logon
    /// timeout, a disconnect on a fresh acceptor).
    pub peer: Option<String>,
    pub reason: LogoutReason,
    pub sequence: SequenceNumbers,
}

/// `session.peer_dead`: `peer` was silent past its deadline and is declared dead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPeerDead {
    pub peer: String,
    pub sequence: SequenceNumbers,
}

/// `session.peer_status_changed`: the status `peer` reports about itself changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPeerStatusChanged {
    pub peer: String,
    /// The peer's own word for its status, passed on as reported.
    pub status: String,
    pub sequence: SequenceNumbers,
}

/// Every event this crate defines, at the version this crate writes and reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    GatewayLoginChanged(GatewayLoginChanged),
    SessionLogon(SessionLogon),
    SessionLogout(SessionLogout),
    SessionPeerDead(SessionPeerDead),
    SessionPeerStatusChanged(SessionPeerStatusChanged),
}

pub(crate) const GATEWAY_LOGIN_CHANGED: &str = "gateway.login_state_changed";
pub(crate) const SESSION_LOGON: &str = "session.logon";
pub(crate) const SESSION_LOGOUT: &str = "session.logout";
pub(crate) const SESSION_PEER_DEAD: &str = "session.peer_dead";
pub(crate) const SESSION_PEER_STATUS_CHANGED: &str = "session.peer_status_changed";

impl Event {
    /// The wire `type`.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::GatewayLoginChanged(_) => GATEWAY_LOGIN_CHANGED,
            Self::SessionLogon(_) => SESSION_LOGON,
            Self::SessionLogout(_) => SESSION_LOGOUT,
            Self::SessionPeerDead(_) => SESSION_PEER_DEAD,
            Self::SessionPeerStatusChanged(_) => SESSION_PEER_STATUS_CHANGED,
        }
    }

    /// The version of this event's `data` that this crate writes.
    #[must_use]
    pub fn version(&self) -> u32 {
        1
    }
}

/// An event's `data` as it is written: the fields of the event's own struct, in order.
impl Serialize for Event {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::GatewayLoginChanged(e) => e.serialize(serializer),
            Self::SessionLogon(e) => e.serialize(serializer),
            Self::SessionLogout(e) => e.serialize(serializer),
            Self::SessionPeerDead(e) => e.serialize(serializer),
            Self::SessionPeerStatusChanged(e) => e.serialize(serializer),
        }
    }
}
