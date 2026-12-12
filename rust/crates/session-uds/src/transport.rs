//! The two ends: `accept` owns a socket and serves many connections; `initiate` keeps one
//! connection up. Both stop cooperatively and report every connection's end.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use session::{Config, Role};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::{self, JoinError, JoinSet};
use tokio::time::{Sleep, sleep, sleep_until, timeout};

use crate::codec::AppCodec;
use crate::config::TransportConfig;
use crate::connection::{Shared, drain_budget, run_connection};
use crate::report::{ConnectFailure, ConnectionId, IoFailure, RefuseReason, Report, Reports};
use crate::socket::{BoundSocket, check_peer, euid};
use crate::timer::deadline_after;

/// Everything one end needs: where, who, how, and the application's codec.
pub struct Endpoint<C: AppCodec> {
    pub socket: PathBuf,
    pub session: Config,
    pub transport: TransportConfig,
    pub codec: C,
}

#[derive(Debug)]
pub enum TransportError {
    /// `accept` was given an initiator's configuration, or `initiate` an acceptor's.
    WrongRole,
    /// `accept` was told to accept another user without a socket group to reach it through.
    SocketGroupRequired,
    /// A socket group was given to `initiate`, or to `accept` with a peer of its own user.
    SocketGroupNotUsed,
    UnsafeDirectory(PathBuf),
    NotASocket(PathBuf),
    AlreadyRunning(PathBuf),
    Io(io::Error),
    /// `accept` failed in a way retrying cannot fix; connections were drained first.
    Accept(io::Error),
    /// A connection task panicked; the other connections were drained first.
    Task(JoinError),
    /// 2^64 - 1 connections in one run.
    ConnectionIdsExhausted,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongRole => f.write_str("the session configuration is for the other end"),
            Self::SocketGroupRequired => f.write_str("accepting another user requires a socket group"),
            Self::SocketGroupNotUsed => f.write_str("a socket group is only for accepting another user"),
            Self::UnsafeDirectory(p) => write!(
                f,
                "{} must be owned by this uid with mode 0700, or for a socket group have that group \
                 and mode 02710",
                p.display()
            ),
            Self::NotASocket(p) => write!(f, "{} is not an owned socket", p.display()),
            Self::AlreadyRunning(p) => write!(f, "{} is already in use", p.display()),
            Self::Io(e) => write!(f, "{e}"),
            Self::Accept(e) => write!(f, "accept failed: {e}"),
            Self::Task(e) => write!(f, "connection task failed: {e}"),
            Self::ConnectionIdsExhausted => f.write_str("connection ids exhausted"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Where new connections come from: the bound listener, or a scripted source in tests.
pub(crate) trait Incoming: Send {
    /// Cancel safe: dropping the future loses no connection.
    fn next(&mut self) -> impl Future<Output = io::Result<UnixStream>> + Send;
}

impl Incoming for UnixListener {
    async fn next(&mut self) -> io::Result<UnixStream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

/// Errors that retrying `accept` cannot fix: the listening socket itself is unusable. Anything
/// else (out of file descriptors or memory, an aborted connection, an interrupted call) is
/// temporary.
fn is_fatal(e: &io::Error) -> bool {
    use rustix::io::Errno;
    let fatal = [
        Errno::BADF,
        Errno::INVAL,
        Errno::NOTSOCK,
        Errno::OPNOTSUPP,
        Errno::FAULT,
    ];
    e.raw_os_error()
        .is_some_and(|code| fatal.iter().any(|f| f.raw_os_error() == code))
}

/// The one uid this end trusts: the configured peer, or else its own as it is now. Asked for
/// each connection, since a process may change its effective uid.
fn expected_peer(transport: &TransportConfig) -> u32 {
    transport.peer_uid().unwrap_or_else(euid)
}

/// Binds `endpoint.socket` and serves at most `max_connections` peers at once, each a session
/// as the acceptor. Every peer must run as [`TransportConfig::peer_uid`], by default this
/// process's user; another user needs [`TransportConfig::socket_group`]. `outgoing` holds the
/// latest application message for every connection.
///
/// Stop by setting `stop` to true (or dropping its sender), then await the future: intake
/// stops, every connection exchanges Logout or reaches its deadline, each end is reported, and
/// the socket is removed. A connection still open when its drain deadline passes (the logout
/// timeout plus one tick) is cut off and reported as `Forced`. A temporary `accept` failure is
/// reported and retried after a bounded backoff, during which finished and failed connections
/// are still collected. A fatal one, or a panicking connection task (each reported as
/// `TaskFailed`), drains the other connections the same way; the first failure is returned.
///
/// # Cancel safety
/// Dropping the future aborts all connections without Logout or terminal reports, and removes
/// the socket. Use `stop` for a recorded, orderly end.
pub async fn accept<C: AppCodec>(
    endpoint: Endpoint<C>,
    outgoing: watch::Receiver<Option<C::Msg>>,
    reports: Reports<C::Msg>,
    stop: watch::Receiver<bool>,
) -> Result<(), TransportError> {
    accept_with_clock(
        Arc::new(clock::RealClock::new()),
        endpoint,
        outgoing,
        reports,
        stop,
    )
    .await
}

/// Like [`accept`], with a supplied clock shared by all connections in this run.
/// The clock must never step backwards. Runtime sleeps and deadlines still use Tokio time.
pub async fn accept_with_clock<C: AppCodec>(
    clock: Arc<dyn clock::Clock + Send + Sync>,
    endpoint: Endpoint<C>,
    outgoing: watch::Receiver<Option<C::Msg>>,
    reports: Reports<C::Msg>,
    stop: watch::Receiver<bool>,
) -> Result<(), TransportError> {
    if !matches!(endpoint.session.role(), Role::Acceptor { .. }) {
        return Err(TransportError::WrongRole);
    }
    let group = endpoint.transport.socket_group();
    match (expected_peer(&endpoint.transport) != euid(), group) {
        (true, None) => return Err(TransportError::SocketGroupRequired),
        (false, Some(_)) => return Err(TransportError::SocketGroupNotUsed),
        (true, Some(_)) | (false, None) => {}
    }
    let (_bound, listener) =
        BoundSocket::bind(endpoint.socket, endpoint.transport.io_timeout(), group).await?;
    let shared = Arc::new(Shared {
        codec: endpoint.codec,
        clock,
        session: Arc::new(endpoint.session),
        transport: endpoint.transport,
        reports,
        #[cfg(test)]
        faults: crate::test_support::Faults::default(),
    });
    serve(listener, shared, outgoing, stop).await
}

pub(crate) async fn serve<C: AppCodec, I: Incoming>(
    mut incoming: I,
    shared: Arc<Shared<C>>,
    outgoing: watch::Receiver<Option<C::Msg>>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), TransportError> {
    let report = |r: Report<C::Msg>| (shared.reports)(r);
    let limit = shared.transport.max_connections();
    let retry = shared.transport.accept_retry();
    // Connections watch this, not the caller's `stop`, so that a failure here drains them too.
    let (drain, draining) = watch::channel(false);
    let mut tasks = JoinSet::new();
    let mut connections: HashMap<task::Id, ConnectionId> = HashMap::new();
    let mut last_id = None;
    let mut delay = retry.min();
    // While set, `accept` is not called; finished and failed tasks are still collected.
    let mut backoff: Option<Pin<Box<Sleep>>> = None;
    let mut failure = None;
    loop {
        let accepted = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => break,
            Some(joined) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                if let Some(error) = collect(joined, &mut connections, &report) {
                    failure = Some(error);
                    break;
                }
                continue;
            }
            () = wait(&mut backoff), if backoff.is_some() => {
                backoff = None;
                continue;
            }
            accepted = incoming.next(), if backoff.is_none() => accepted,
        };
        let stream = match accepted {
            Ok(stream) => stream,
            Err(e) if is_fatal(&e) => {
                report(Report::AcceptFailed {
                    error: IoFailure::from(&e),
                    retry_in: None,
                });
                failure = Some(TransportError::Accept(e));
                break;
            }
            Err(e) => {
                report(Report::AcceptFailed {
                    error: IoFailure::from(&e),
                    retry_in: Some(delay),
                });
                backoff = Some(Box::pin(sleep(delay)));
                delay = retry.after(delay);
                continue;
            }
        };
        delay = retry.min();
        if let Err(problem) = check_peer(&stream, expected_peer(&shared.transport)) {
            report(Report::Refused {
                reason: RefuseReason::Peer(problem),
            });
            continue;
        }
        if tasks.len() >= limit {
            report(Report::Refused {
                reason: RefuseReason::TooManyConnections { limit },
            });
            continue;
        }
        let Some(id) = ConnectionId::following(last_id) else {
            failure = Some(TransportError::ConnectionIdsExhausted);
            break;
        };
        last_id = Some(id);
        let (shared, outgoing, draining) = (Arc::clone(&shared), outgoing.clone(), draining.clone());
        let task = tasks.spawn(async move {
            run_connection(&shared, id, stream, outgoing, draining).await;
            #[cfg(test)]
            if shared.faults.hang_on_exit {
                std::future::pending::<()>().await;
            }
        });
        connections.insert(task.id(), id);
    }
    drop(incoming);
    // `draining` receivers live in the tasks, so this send succeeds while any is running; when
    // none is, there is nobody to tell.
    let _ = drain.send(true);
    // Each connection closes itself within its drain budget. This backstop, one tick later,
    // only matters if a task stops making progress (a report callback that blocks, say).
    let deadline = deadline_after(drain_budget(&shared).saturating_add(shared.transport.tick()));
    let mut aborted = false;
    loop {
        let joined = tokio::select! {
            biased;
            joined = tasks.join_next_with_id() => joined,
            () = sleep_until(deadline), if !aborted => {
                tasks.abort_all();
                aborted = true;
                continue;
            }
        };
        let Some(joined) = joined else { break };
        if let Some(error) = collect(joined, &mut connections, &report) {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Records how a connection task ended: a panic is reported and returned as an error, an abort
/// at the drain deadline is reported as forced.
fn collect<A>(
    joined: Result<(task::Id, ()), JoinError>,
    connections: &mut HashMap<task::Id, ConnectionId>,
    report: &impl Fn(Report<A>),
) -> Option<TransportError> {
    match joined {
        Ok((task, ())) => {
            connections.remove(&task);
            None
        }
        Err(e) => {
            let connection = connections.remove(&e.id());
            if e.is_cancelled() {
                if let Some(connection) = connection {
                    report(Report::Forced { connection });
                }
                None
            } else {
                if let Some(connection) = connection {
                    report(Report::TaskFailed { connection });
                }
                Some(TransportError::Task(e))
            }
        }
    }
}

/// Waits for the backoff, if there is one.
async fn wait(backoff: &mut Option<Pin<Box<Sleep>>>) {
    if let Some(sleep) = backoff {
        sleep.as_mut().await;
    }
}

/// Connects to `endpoint.socket` and runs a session as the initiator, reconnecting with a
/// bounded backoff (reset after a session that became active) until stopped. Whatever answers
/// must run as [`TransportConfig::peer_uid`], by default this process's user. Every failed
/// attempt, refused peer and reconnect is reported. Only the latest application message is
/// sent after each Logon; nothing is replayed.
///
/// Stop by setting `stop` to true (or dropping its sender), then await the future: the session
/// exchanges Logout or reaches its deadline, and its end is reported.
///
/// # Cancel safety
/// Dropping the future closes the connection at once, without Logout or terminal reports.
pub async fn initiate<C: AppCodec>(
    endpoint: Endpoint<C>,
    outgoing: watch::Receiver<Option<C::Msg>>,
    reports: Reports<C::Msg>,
    stop: watch::Receiver<bool>,
) -> Result<(), TransportError> {
    initiate_with_clock(
        Arc::new(clock::RealClock::new()),
        endpoint,
        outgoing,
        reports,
        stop,
    )
    .await
}

/// Like [`initiate`], with a supplied clock shared by all connections in this run.
/// The clock must never step backwards. Runtime sleeps and deadlines still use Tokio time.
pub async fn initiate_with_clock<C: AppCodec>(
    clock: Arc<dyn clock::Clock + Send + Sync>,
    endpoint: Endpoint<C>,
    outgoing: watch::Receiver<Option<C::Msg>>,
    reports: Reports<C::Msg>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), TransportError> {
    if !matches!(endpoint.session.role(), Role::Initiator { .. }) {
        return Err(TransportError::WrongRole);
    }
    if endpoint.transport.socket_group().is_some() {
        return Err(TransportError::SocketGroupNotUsed);
    }
    let socket = endpoint.socket;
    let shared = Shared {
        codec: endpoint.codec,
        clock,
        session: Arc::new(endpoint.session),
        transport: endpoint.transport,
        reports,
        #[cfg(test)]
        faults: crate::test_support::Faults::default(),
    };
    let report = |r: Report<C::Msg>| (shared.reports)(r);
    let backoff = shared.transport.reconnect();
    let mut delay = backoff.min();
    let mut last_id = None;
    loop {
        let connected = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Ok(()),
            connected = timeout(shared.transport.io_timeout(), UnixStream::connect(&socket)) => connected,
        };
        let failure = match connected {
            Ok(Ok(stream)) => match check_peer(&stream, expected_peer(&shared.transport)) {
                Ok(()) => {
                    let id =
                        ConnectionId::following(last_id).ok_or(TransportError::ConnectionIdsExhausted)?;
                    last_id = Some(id);
                    if run_connection(&shared, id, stream, outgoing.clone(), stop.clone()).await {
                        delay = backoff.min();
                    }
                    if *stop.borrow() || stop.has_changed().is_err() {
                        return Ok(());
                    }
                    report(Report::Reconnecting { retry_in: delay });
                    None
                }
                Err(problem) => Some(ConnectFailure::Peer(problem)),
            },
            Ok(Err(e)) => Some(ConnectFailure::Io(IoFailure::from(&e))),
            Err(_) => Some(ConnectFailure::TimedOut),
        };
        if let Some(error) = failure {
            report(Report::ConnectFailed {
                error,
                retry_in: delay,
            });
        }
        tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Ok(()),
            () = sleep(delay) => {}
        }
        delay = backoff.after(delay);
    }
}

#[cfg(test)]
mod tests;
