//! Transport configuration: checked when built, neutral defaults, nothing clamped.

use std::time::Duration;

use session::ConfigError;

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

/// `id` as a user or group id. The largest `u32` is the kernel's "no id" (to `chown`, "leave
/// it as it is"), so it names nobody.
fn unix_id(option: &'static str, id: u32) -> Result<u32, ConfigError> {
    const MAX: u32 = u32::MAX - 1;
    if id > MAX {
        return Err(ConfigError::CountOutOfRange {
            option,
            value: u64::from(id),
            min: 0,
            max: u64::from(MAX),
        });
    }
    Ok(id)
}

/// A delay that doubles after each failure, from `min` up to `max`, and restarts at `min`
/// after a success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    min: Duration,
    max: Duration,
}

const BACKOFF_FLOOR: Duration = Duration::from_millis(10);
const BACKOFF_CEILING: Duration = Duration::from_secs(3600);

impl Backoff {
    fn new(option: &'static str, min: Duration, max: Duration) -> Result<Self, ConfigError> {
        let min = bounded(option, min, BACKOFF_FLOOR, BACKOFF_CEILING)?;
        let max = bounded(option, max, BACKOFF_FLOOR, BACKOFF_CEILING)?;
        if min > max {
            return Err(ConfigError::Inverted { option });
        }
        Ok(Self { min, max })
    }

    #[must_use]
    pub fn min(&self) -> Duration {
        self.min
    }

    #[must_use]
    pub fn max(&self) -> Duration {
        self.max
    }

    /// The delay after `previous`: twice as long, at most `max`.
    #[must_use]
    pub fn after(&self, previous: Duration) -> Duration {
        previous.saturating_mul(2).clamp(self.min, self.max)
    }
}

/// How the Unix-socket transport behaves. Build with `TransportConfig::default()` and the
/// `with_*` methods; each refuses a value outside its documented bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportConfig {
    max_connections: usize,
    io_timeout: Duration,
    tick: Duration,
    reconnect: Backoff,
    accept_retry: Backoff,
    peer_uid: Option<u32>,
    socket_group: Option<u32>,
}

impl Default for TransportConfig {
    /// 8 connections, 2 s I/O timeout, 250 ms tick, reconnect 1 s to 30 s, accept retry 100 ms
    /// to 5 s; the peer is this process's own user, with no socket group.
    fn default() -> Self {
        Self {
            max_connections: 8,
            io_timeout: Duration::from_secs(2),
            tick: Duration::from_millis(250),
            reconnect: Backoff {
                min: Duration::from_secs(1),
                max: Duration::from_secs(30),
            },
            accept_retry: Backoff {
                min: Duration::from_millis(100),
                max: Duration::from_secs(5),
            },
            peer_uid: None,
            socket_group: None,
        }
    }
}

impl TransportConfig {
    /// Connections an acceptor serves at once; one more is turned away and reported. 1 to 1024.
    pub fn with_max_connections(self, max_connections: usize) -> Result<Self, ConfigError> {
        const MAX: usize = 1024;
        if !(1..=MAX).contains(&max_connections) {
            return Err(ConfigError::CountOutOfRange {
                option: "max_connections",
                value: u64::try_from(max_connections).unwrap_or(u64::MAX),
                min: 1,
                max: 1024,
            });
        }
        Ok(Self {
            max_connections,
            ..self
        })
    }

    /// Bound on one connect, one write and the stale-socket probe. 10 ms to 60 s.
    pub fn with_io_timeout(self, io_timeout: Duration) -> Result<Self, ConfigError> {
        let io_timeout = bounded(
            "io_timeout",
            io_timeout,
            Duration::from_millis(10),
            Duration::from_secs(60),
        )?;
        Ok(Self { io_timeout, ..self })
    }

    /// How often each session checks its deadlines. 10 ms to 1 s: never longer than the shortest
    /// heartbeat, so no deadline is noticed more than one tick late.
    pub fn with_tick(self, tick: Duration) -> Result<Self, ConfigError> {
        let tick = bounded("tick", tick, Duration::from_millis(10), Duration::from_secs(1))?;
        Ok(Self { tick, ..self })
    }

    /// The initiator's delay between connection attempts. Each bound 10 ms to 1 h, min <= max.
    pub fn with_reconnect(self, min: Duration, max: Duration) -> Result<Self, ConfigError> {
        let reconnect = Backoff::new("reconnect", min, max)?;
        Ok(Self { reconnect, ..self })
    }

    /// The acceptor's delay after a temporary `accept` failure (such as running out of file
    /// descriptors). Each bound 10 ms to 1 h, min <= max.
    pub fn with_accept_retry(self, min: Duration, max: Duration) -> Result<Self, ConfigError> {
        let accept_retry = Backoff::new("accept_retry", min, max)?;
        Ok(Self { accept_retry, ..self })
    }

    /// The one user the peer must run as, at either end; unset, this process's own effective
    /// uid. Any uid but `u32::MAX`. An acceptor that selects another user also needs
    /// [`Self::with_socket_group`].
    pub fn with_peer_uid(self, uid: u32) -> Result<Self, ConfigError> {
        let peer_uid = Some(unix_id("peer_uid", uid)?);
        Ok(Self { peer_uid, ..self })
    }

    /// The group through which another user reaches the acceptor's socket. Any gid but
    /// `u32::MAX`. [`accept`](crate::accept) requires it exactly when [`Self::with_peer_uid`]
    /// names another user, and [`initiate`](crate::initiate) refuses it.
    pub fn with_socket_group(self, gid: u32) -> Result<Self, ConfigError> {
        let socket_group = Some(unix_id("socket_group", gid)?);
        Ok(Self { socket_group, ..self })
    }

    #[must_use]
    pub fn peer_uid(&self) -> Option<u32> {
        self.peer_uid
    }

    #[must_use]
    pub fn socket_group(&self) -> Option<u32> {
        self.socket_group
    }

    #[must_use]
    pub fn max_connections(&self) -> usize {
        self.max_connections
    }

    #[must_use]
    pub fn io_timeout(&self) -> Duration {
        self.io_timeout
    }

    #[must_use]
    pub fn tick(&self) -> Duration {
        self.tick
    }

    #[must_use]
    pub fn reconnect(&self) -> Backoff {
        self.reconnect
    }

    #[must_use]
    pub fn accept_retry(&self) -> Backoff {
        self.accept_retry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_are_inclusive_and_refusals_name_the_option() {
        let c = TransportConfig::default();
        assert!(c.with_max_connections(1).is_ok());
        assert!(c.with_max_connections(1024).is_ok());
        for n in [0, 1025] {
            assert!(matches!(
                c.with_max_connections(n),
                Err(ConfigError::CountOutOfRange {
                    option: "max_connections",
                    ..
                })
            ));
        }
        assert!(c.with_tick(Duration::from_secs(1)).is_ok());
        assert!(matches!(
            c.with_tick(Duration::from_millis(1001)),
            Err(ConfigError::OutOfRange { option: "tick", .. })
        ));
        assert!(c.with_io_timeout(Duration::from_millis(9)).is_err());
        assert_eq!(
            c.with_reconnect(Duration::from_secs(2), Duration::from_secs(1)),
            Err(ConfigError::Inverted { option: "reconnect" })
        );
        assert!(matches!(
            c.with_accept_retry(Duration::ZERO, Duration::from_secs(1)),
            Err(ConfigError::OutOfRange {
                option: "accept_retry",
                ..
            })
        ));
    }

    #[test]
    fn the_peer_and_group_default_to_unset_and_refuse_the_no_id_value() {
        let c = TransportConfig::default();
        assert_eq!((c.peer_uid(), c.socket_group()), (None, None));
        let c = c
            .with_peer_uid(0)
            .unwrap()
            .with_socket_group(u32::MAX - 1)
            .unwrap();
        assert_eq!((c.peer_uid(), c.socket_group()), (Some(0), Some(u32::MAX - 1)));
        assert!(matches!(
            c.with_peer_uid(u32::MAX),
            Err(ConfigError::CountOutOfRange {
                option: "peer_uid",
                ..
            })
        ));
        assert!(matches!(
            c.with_socket_group(u32::MAX),
            Err(ConfigError::CountOutOfRange {
                option: "socket_group",
                ..
            })
        ));
    }

    #[test]
    fn backoff_doubles_up_to_its_maximum() {
        let b = TransportConfig::default().reconnect();
        let delays: Vec<u64> = std::iter::successors(Some(b.min()), |d| Some(b.after(*d)))
            .take(7)
            .map(|d| d.as_secs())
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);
    }
}
