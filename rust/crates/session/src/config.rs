//! Session configuration: every value is checked when it is built, and nothing is clamped.

use std::fmt;
use std::time::Duration;

use crate::{CompId, InvalidCompId};

/// Shortest heartbeat interval the protocol allows.
pub const MIN_HEARTBEAT: Duration = Duration::from_secs(1);
/// Longest heartbeat interval the protocol allows.
pub const MAX_HEARTBEAT: Duration = Duration::from_secs(3600);

/// A configuration value that cannot be used. Each variant names the option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    OutOfRange {
        option: &'static str,
        value: Duration,
        min: Duration,
        max: Duration,
    },
    CountOutOfRange {
        option: &'static str,
        value: u64,
        min: u64,
        max: u64,
    },
    NotWholeSeconds {
        option: &'static str,
        value: Duration,
    },
    /// A range whose lower end is above its upper end.
    Inverted {
        option: &'static str,
    },
    CompId {
        option: &'static str,
        error: InvalidCompId,
    },
    NoPeers,
    DuplicatePeer(CompId),
    /// A session cannot talk to itself: a peer has our own CompId.
    PeerIsSelf(CompId),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange {
                option,
                value,
                min,
                max,
            } => write!(f, "{option}: {value:?} is outside {min:?}..={max:?}"),
            Self::CountOutOfRange {
                option,
                value,
                min,
                max,
            } => write!(f, "{option}: {value} is outside {min}..={max}"),
            Self::NotWholeSeconds { option, value } => {
                write!(f, "{option}: {value:?} is not a whole number of seconds")
            }
            Self::Inverted { option } => write!(f, "{option}: the minimum is above the maximum"),
            Self::CompId { option, error } => write!(f, "{option}: {error}"),
            Self::NoPeers => f.write_str("peers: at least one peer is required"),
            Self::DuplicatePeer(peer) => write!(f, "peers: {peer} is listed twice"),
            Self::PeerIsSelf(peer) => write!(f, "peers: {peer} is this session's own CompId"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// `value` if it lies in `min..=max`, otherwise the error naming `option`.
fn bounded(
    option: &'static str,
    value: Duration,
    min: Duration,
    max: Duration,
) -> Result<Duration, ConfigError> {
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(ConfigError::OutOfRange {
            option,
            value,
            min,
            max,
        })
    }
}

/// HeartBtInt (108): whole seconds in `MIN_HEARTBEAT..=MAX_HEARTBEAT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Heartbeat(u32);

impl Heartbeat {
    /// Refuses a fractional or out-of-range interval rather than rounding or clamping it.
    pub fn new(interval: Duration) -> Result<Self, ConfigError> {
        if interval.subsec_nanos() != 0 {
            return Err(ConfigError::NotWholeSeconds {
                option: "heartbeat",
                value: interval,
            });
        }
        let interval = bounded("heartbeat", interval, MIN_HEARTBEAT, MAX_HEARTBEAT)?;
        u32::try_from(interval.as_secs())
            .map(Self)
            .map_err(|_| ConfigError::OutOfRange {
                option: "heartbeat",
                value: interval,
                min: MIN_HEARTBEAT,
                max: MAX_HEARTBEAT,
            })
    }

    pub fn from_secs(secs: u64) -> Result<Self, ConfigError> {
        Self::new(Duration::from_secs(secs))
    }

    #[must_use]
    pub const fn as_secs(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn as_duration(self) -> Duration {
        Duration::from_secs(self.0 as u64)
    }
}

/// The heartbeat intervals an acceptor agrees to, inclusive. Default 1 s to 60 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatRange {
    min: Heartbeat,
    max: Heartbeat,
}

impl HeartbeatRange {
    pub fn new(min: Heartbeat, max: Heartbeat) -> Result<Self, ConfigError> {
        if min > max {
            return Err(ConfigError::Inverted {
                option: "heartbeat_range",
            });
        }
        Ok(Self { min, max })
    }

    #[must_use]
    pub fn contains(&self, heartbeat: Heartbeat) -> bool {
        (self.min..=self.max).contains(&heartbeat)
    }

    #[must_use]
    pub fn min(&self) -> Heartbeat {
        self.min
    }

    #[must_use]
    pub fn max(&self) -> Heartbeat {
        self.max
    }
}

impl Default for HeartbeatRange {
    fn default() -> Self {
        Self {
            min: Heartbeat(1),
            max: Heartbeat(60),
        }
    }
}

/// The acceptor's allowed initiators: at least one, no repeats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSet(Vec<CompId>);

impl PeerSet {
    pub fn new(peers: impl IntoIterator<Item = CompId>) -> Result<Self, ConfigError> {
        let mut set = Vec::new();
        for peer in peers {
            if set.contains(&peer) {
                return Err(ConfigError::DuplicatePeer(peer));
            }
            set.push(peer);
        }
        if set.is_empty() {
            return Err(ConfigError::NoPeers);
        }
        Ok(Self(set))
    }

    #[must_use]
    pub fn contains(&self, peer: &CompId) -> bool {
        self.0.contains(peer)
    }

    pub fn iter(&self) -> impl Iterator<Item = &CompId> {
        self.0.iter()
    }
}

/// Which end of the connection this session is, with what that end alone needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// Sends the first Logon, proposing `heartbeat`; talks only to `target`.
    Initiator { target: CompId, heartbeat: Heartbeat },
    /// Answers a Logon from one of `peers` whose heartbeat lies in `heartbeats`.
    Acceptor {
        peers: PeerSet,
        heartbeats: HeartbeatRange,
    },
}

/// Deadlines of the session protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    logon: Duration,
    logout: Duration,
    max_latency: Duration,
}

impl Default for Timeouts {
    /// Logon 10 s, Logout 2 s, SendingTime tolerance 120 s.
    fn default() -> Self {
        Self {
            logon: Duration::from_secs(10),
            logout: Duration::from_secs(2),
            max_latency: Duration::from_secs(120),
        }
    }
}

impl Timeouts {
    /// How long a connection may take to complete Logon. 1 s to 300 s.
    pub fn with_logon(self, logon: Duration) -> Result<Self, ConfigError> {
        let logon = bounded(
            "logon_timeout",
            logon,
            Duration::from_secs(1),
            Duration::from_secs(300),
        )?;
        Ok(Self { logon, ..self })
    }

    /// How long to wait for the peer to answer our Logout. 100 ms to 60 s.
    pub fn with_logout(self, logout: Duration) -> Result<Self, ConfigError> {
        let logout = bounded(
            "logout_timeout",
            logout,
            Duration::from_millis(100),
            Duration::from_secs(60),
        )?;
        Ok(Self { logout, ..self })
    }

    /// Largest accepted difference between a message's SendingTime and our clock. 1 s to 1 h.
    pub fn with_max_latency(self, max_latency: Duration) -> Result<Self, ConfigError> {
        let max_latency = bounded(
            "max_latency",
            max_latency,
            Duration::from_secs(1),
            Duration::from_secs(3600),
        )?;
        Ok(Self { max_latency, ..self })
    }

    #[must_use]
    pub fn logon(&self) -> Duration {
        self.logon
    }

    #[must_use]
    pub fn logout(&self) -> Duration {
        self.logout
    }

    #[must_use]
    pub fn max_latency(&self) -> Duration {
        self.max_latency
    }
}

/// Everything one end of a session is configured with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    me: CompId,
    role: Role,
    timeouts: Timeouts,
}

impl Config {
    pub fn new(me: CompId, role: Role, timeouts: Timeouts) -> Result<Self, ConfigError> {
        let talks_to_self = match &role {
            Role::Initiator { target, .. } => *target == me,
            Role::Acceptor { peers, .. } => peers.contains(&me),
        };
        if talks_to_self {
            return Err(ConfigError::PeerIsSelf(me));
        }
        Ok(Self { me, role, timeouts })
    }

    #[must_use]
    pub fn me(&self) -> &CompId {
        &self.me
    }

    #[must_use]
    pub fn role(&self) -> &Role {
        &self.role
    }

    #[must_use]
    pub fn timeouts(&self) -> &Timeouts {
        &self.timeouts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: &str) -> CompId {
        CompId::new(raw).unwrap()
    }

    #[test]
    fn heartbeat_is_refused_not_clamped() {
        assert_eq!(Heartbeat::from_secs(1).map(Heartbeat::as_secs), Ok(1));
        assert_eq!(Heartbeat::from_secs(3600).map(Heartbeat::as_secs), Ok(3600));
        assert!(matches!(
            Heartbeat::from_secs(0),
            Err(ConfigError::OutOfRange {
                option: "heartbeat",
                ..
            })
        ));
        assert!(matches!(
            Heartbeat::from_secs(3601),
            Err(ConfigError::OutOfRange {
                option: "heartbeat",
                ..
            })
        ));
        assert!(matches!(
            Heartbeat::new(Duration::from_millis(1500)),
            Err(ConfigError::NotWholeSeconds { .. })
        ));
        assert!(matches!(
            Heartbeat::from_secs(u64::MAX),
            Err(ConfigError::OutOfRange { .. })
        ));
    }

    #[test]
    fn timeouts_have_neutral_defaults_and_inclusive_bounds() {
        let t = Timeouts::default();
        assert_eq!(
            (t.logon(), t.logout(), t.max_latency()),
            (
                Duration::from_secs(10),
                Duration::from_secs(2),
                Duration::from_secs(120)
            )
        );
        assert!(t.with_logon(Duration::from_secs(1)).is_ok());
        assert!(t.with_logon(Duration::from_secs(300)).is_ok());
        assert!(t.with_logon(Duration::from_millis(999)).is_err());
        assert!(t.with_logon(Duration::from_secs(301)).is_err());
        assert!(t.with_logout(Duration::from_millis(100)).is_ok());
        assert!(t.with_logout(Duration::from_millis(99)).is_err());
        assert!(t.with_logout(Duration::from_secs(61)).is_err());
        assert!(t.with_max_latency(Duration::from_secs(3600)).is_ok());
        assert!(matches!(
            t.with_max_latency(Duration::ZERO),
            Err(ConfigError::OutOfRange {
                option: "max_latency",
                ..
            })
        ));
    }

    #[test]
    fn identities_are_checked() {
        let hb = Heartbeat::from_secs(5).unwrap();
        assert_eq!(PeerSet::new([]), Err(ConfigError::NoPeers));
        assert_eq!(
            PeerSet::new([id("a"), id("a")]),
            Err(ConfigError::DuplicatePeer(id("a")))
        );
        let initiator = Role::Initiator {
            target: id("a"),
            heartbeat: hb,
        };
        assert_eq!(
            Config::new(id("a"), initiator, Timeouts::default()),
            Err(ConfigError::PeerIsSelf(id("a")))
        );
        let acceptor = Role::Acceptor {
            peers: PeerSet::new([id("b"), id("a")]).unwrap(),
            heartbeats: HeartbeatRange::default(),
        };
        assert!(Config::new(id("a"), acceptor, Timeouts::default()).is_err());
        assert_eq!(
            HeartbeatRange::new(Heartbeat::from_secs(9).unwrap(), hb),
            Err(ConfigError::Inverted {
                option: "heartbeat_range"
            })
        );
    }
}
