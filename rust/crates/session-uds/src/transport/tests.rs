#![expect(
    clippy::disallowed_methods,
    reason = "tests await the handle of every task they spawn, and read the paused clock to measure virtual time"
)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use rustix::io::Errno;
use session::{Body, Delivered, Heartbeat, HeartbeatRange, LogoutReason, Msg, PeerSet, Phase, Role, SeqNum};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::*;
use crate::connection::drain_budget;
use crate::report::PeerProblem;
use crate::test_support::{
    CLIENT, HB, Note, Notes, SERVER, TestClock, acceptor_config, directory, id, initiator_config, phase,
    reports, shared, socket_path, until,
};
use crate::{check_acceptor_socket_path, codec};
use clock::Clock;

impl Incoming for mpsc::Receiver<io::Result<UnixStream>> {
    async fn next(&mut self) -> io::Result<UnixStream> {
        match self.recv().await {
            Some(result) => result,
            None => std::future::pending().await,
        }
    }
}

fn endpoint(socket: &Path, session: Config, transport: TransportConfig) -> Endpoint<Notes> {
    Endpoint {
        socket: socket.to_owned(),
        session,
        transport,
        codec: Notes,
    }
}

fn from_client(n: u64, body: Body<Note>) -> String {
    let m = Msg {
        seq: SeqNum::new(n).unwrap(),
        sent_at: TestClock::new().now(),
        sender: id(CLIENT),
        target: id(SERVER),
        body,
    };
    codec::encode(&Notes, &m).unwrap()
}

async fn read_msg(peer: &mut BufReader<UnixStream>) -> Msg<Note> {
    let mut line = String::new();
    peer.read_line(&mut line).await.unwrap();
    codec::decode(&Notes, &line).unwrap()
}

/// A hand-driven initiator that has completed Logon.
async fn logged_on(stream: UnixStream) -> BufReader<UnixStream> {
    let mut peer = BufReader::new(stream);
    let logon = from_client(
        1,
        Body::Logon {
            heartbeat: Heartbeat::new(HB).unwrap(),
        },
    );
    peer.get_mut().write_all(logon.as_bytes()).await.unwrap();
    assert!(matches!(read_msg(&mut peer).await.body, Body::Logon { .. }));
    peer
}

/// Reads the acceptor's Logout and answers it.
async fn answer_logout(peer: &mut BufReader<UnixStream>) {
    assert!(matches!(read_msg(peer).await.body, Body::Logout { .. }));
    let reply = from_client(
        2,
        Body::Logout {
            reason: LogoutReason::Shutdown,
        },
    );
    peer.get_mut().write_all(reply.as_bytes()).await.unwrap();
}

fn is_active(p: Phase) -> bool {
    p == Phase::Active
}

fn is_closed(p: Phase) -> bool {
    p == Phase::Closed
}

fn app(r: &Report<Note>) -> Option<Note> {
    match r {
        Report::Session {
            event: Delivered::App(note),
            ..
        } => Some(note.clone()),
        Report::Session { .. }
        | Report::NotSent { .. }
        | Report::StreamFailed { .. }
        | Report::Refused { .. }
        | Report::AcceptFailed { .. }
        | Report::ConnectFailed { .. }
        | Report::Reconnecting { .. }
        | Report::Forced { .. }
        | Report::TaskFailed { .. } => None,
    }
}

#[tokio::test(start_paused = true)]
async fn both_ends_exchange_messages_log_out_and_reconnect() {
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    let transport = TransportConfig::default();

    let (_to_client, server_out) = watch::channel(Some(Note::Level(1)));
    let (stop_server, server_stop) = watch::channel(false);
    let (server_reports, mut server_rx) = reports();
    let server = tokio::spawn(accept_with_clock(
        Arc::new(TestClock::new()),
        endpoint(&path, acceptor_config(), transport),
        server_out.clone(),
        server_reports.clone(),
        server_stop,
    ));
    tokio::task::yield_now().await; // Let the acceptor bind before the first connect.

    let (_to_server, client_out) = watch::channel(Some(Note::Text("hello".into())));
    let (stop_client, client_stop) = watch::channel(false);
    let (client_reports, mut client_rx) = reports();
    let client = tokio::spawn(initiate_with_clock(
        Arc::new(TestClock::new()),
        endpoint(&path, initiator_config(), transport),
        client_out,
        client_reports,
        client_stop,
    ));

    let first = phase(&mut client_rx, is_active).await;
    let got = until(&mut client_rx, |r| app(r).is_some()).await;
    assert_eq!(app(&got), Some(Note::Level(1)));
    let got = until(&mut server_rx, |r| app(r).is_some()).await;
    assert_eq!(app(&got), Some(Note::Text("hello".into())));

    // The acceptor stops: it logs out, the initiator answers and starts reconnecting.
    stop_server.send(true).unwrap();
    server.await.unwrap().unwrap();
    assert!(!path.exists(), "the acceptor removed its socket");
    until(&mut client_rx, |r| {
        matches!(
            r,
            Report::Session {
                event: Delivered::PeerLoggedOut {
                    reason: LogoutReason::Shutdown
                },
                ..
            }
        )
    })
    .await;
    let reconnecting = until(&mut client_rx, |r| matches!(r, Report::Reconnecting { .. })).await;
    assert_eq!(
        reconnecting,
        Report::Reconnecting {
            retry_in: Duration::from_secs(1)
        }
    );
    let failed = until(&mut client_rx, |r| matches!(r, Report::ConnectFailed { .. })).await;
    assert!(
        matches!(
            failed,
            Report::ConnectFailed {
                error: ConnectFailure::Io(IoFailure {
                    kind: io::ErrorKind::NotFound,
                    ..
                }),
                retry_in
            } if retry_in == Duration::from_secs(2)
        ),
        "{failed:?}"
    );

    // A new acceptor on the same path: the initiator comes back with a new connection id.
    let (stop_server, server_stop) = watch::channel(false);
    let server = tokio::spawn(accept_with_clock(
        Arc::new(TestClock::new()),
        endpoint(&path, acceptor_config(), transport),
        server_out,
        server_reports,
        server_stop,
    ));
    let second = phase(&mut client_rx, is_active).await;
    let id_of = |r: &Report<Note>| match r {
        Report::Session { connection, .. } => Some(*connection),
        Report::NotSent { .. }
        | Report::StreamFailed { .. }
        | Report::Refused { .. }
        | Report::AcceptFailed { .. }
        | Report::ConnectFailed { .. }
        | Report::Reconnecting { .. }
        | Report::Forced { .. }
        | Report::TaskFailed { .. } => None,
    };
    assert!(id_of(&second) > id_of(&first));

    // The initiator stops: Logout, acknowledged, closed; it does not reconnect.
    stop_client.send(true).unwrap();
    phase(&mut client_rx, |p| matches!(p, Phase::LogoutSent { .. })).await;
    phase(&mut client_rx, is_closed).await;
    client.await.unwrap().unwrap();
    assert!(client_rx.try_recv().is_err(), "nothing after the end");
    stop_server.send(true).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_acceptor_turns_away_connections_over_its_limit_and_drains_on_stop() {
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    let transport = TransportConfig::default().with_max_connections(2).unwrap();
    let (_out, outgoing) = watch::channel(None);
    let (stop, stop_rx) = watch::channel(false);
    let (reports, mut rx) = reports();
    let server = tokio::spawn(accept_with_clock(
        Arc::new(TestClock::new()),
        endpoint(&path, acceptor_config(), transport),
        outgoing,
        reports,
        stop_rx,
    ));
    tokio::task::yield_now().await;
    let mut peers = Vec::new();
    for _ in 0..2 {
        peers.push(logged_on(UnixStream::connect(&path).await.unwrap()).await);
        phase(&mut rx, is_active).await;
    }
    let mut excess = UnixStream::connect(&path).await.unwrap();
    assert_eq!(excess.read(&mut [0]).await.unwrap(), 0, "closed at once");
    assert_eq!(
        until(&mut rx, |r| matches!(r, Report::Refused { .. })).await,
        Report::Refused {
            reason: RefuseReason::TooManyConnections { limit: 2 }
        }
    );
    stop.send(true).unwrap();
    for peer in &mut peers {
        answer_logout(peer).await;
    }
    server.await.unwrap().unwrap();
    assert!(!path.exists());
    let mut closed = 0_u32;
    while let Ok(r) = rx.try_recv() {
        if matches!(
            r,
            Report::Session {
                event: Delivered::StateChanged {
                    to: Phase::Closed,
                    ..
                },
                ..
            }
        ) {
            closed = closed.saturating_add(1);
        }
    }
    assert_eq!(closed, 2, "every connection's end is reported");
}

#[tokio::test(start_paused = true)]
async fn a_panicking_connection_drains_the_others_and_is_returned() {
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    let (_out, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (tx, mut rx) = mpsc::channel(256);
    let second = ConnectionId::following(ConnectionId::following(None));
    let reports: Reports<Note> = Arc::new(move |r| {
        assert!(
            !matches!(&r, Report::Session { connection, .. } if Some(*connection) == second),
            "deliberate callback panic"
        );
        tx.try_send(r).unwrap();
    });
    let server = tokio::spawn(accept_with_clock(
        Arc::new(TestClock::new()),
        endpoint(&path, acceptor_config(), TransportConfig::default()),
        outgoing,
        reports,
        stop,
    ));
    tokio::task::yield_now().await;
    let mut first = logged_on(UnixStream::connect(&path).await.unwrap()).await;
    phase(&mut rx, is_active).await;
    let mut doomed = UnixStream::connect(&path).await.unwrap();
    doomed.write_all(b"garbled\n").await.unwrap();
    answer_logout(&mut first).await;
    assert!(matches!(server.await.unwrap(), Err(TransportError::Task(_))));
    phase(&mut rx, is_closed).await;
    assert!(!path.exists());
}

#[tokio::test(start_paused = true)]
async fn temporary_accept_errors_back_off_and_a_fatal_one_drains_every_connection() {
    let (feed, incoming) = mpsc::channel(8);
    let (_out, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (reports, mut rx) = reports();
    let shared = Arc::new(shared(acceptor_config(), reports));
    let server = tokio::spawn(serve(incoming, shared, outgoing, stop));
    let emfile = || io::Error::from_raw_os_error(Errno::MFILE.raw_os_error());

    let start = Instant::now();
    feed.send(Err(emfile())).await.unwrap();
    feed.send(Err(emfile())).await.unwrap();
    for ms in [100, 200] {
        let r = until(&mut rx, |r| matches!(r, Report::AcceptFailed { .. })).await;
        assert_eq!(
            r,
            Report::AcceptFailed {
                error: IoFailure::from(&emfile()),
                retry_in: Some(Duration::from_millis(ms))
            }
        );
    }
    let (stream, peer) = UnixStream::pair().unwrap();
    feed.send(Ok(stream)).await.unwrap();
    let mut peer = logged_on(peer).await;
    phase(&mut rx, is_active).await;
    assert!(
        start.elapsed() >= Duration::from_millis(300),
        "both retries waited"
    );

    feed.send(Err(io::Error::from_raw_os_error(Errno::BADF.raw_os_error())))
        .await
        .unwrap();
    let fatal = until(&mut rx, |r| matches!(r, Report::AcceptFailed { .. })).await;
    assert!(matches!(fatal, Report::AcceptFailed { retry_in: None, .. }));
    answer_logout(&mut peer).await;
    phase(&mut rx, is_closed).await;
    assert!(matches!(server.await.unwrap(), Err(TransportError::Accept(_))));
}

#[tokio::test(start_paused = true)]
async fn failed_connects_are_reported_with_a_bounded_backoff_until_stopped() {
    let dir = directory();
    let path = socket_path(dir.path(), "absent.sock");
    let (_out, outgoing) = watch::channel(None);
    let (stop, stop_rx) = watch::channel(false);
    let (reports, mut rx) = reports();
    let client = tokio::spawn(initiate_with_clock(
        Arc::new(TestClock::new()),
        endpoint(&path, initiator_config(), TransportConfig::default()),
        outgoing,
        reports,
        stop_rx,
    ));
    let mut delays = Vec::new();
    for _ in 0..7 {
        let report = until(&mut rx, |r| matches!(r, Report::ConnectFailed { .. })).await;
        let Report::ConnectFailed { retry_in, .. } = report else {
            panic!("{report:?}");
        };
        delays.push(retry_in.as_secs());
    }
    assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);
    stop.send(true).unwrap();
    client.await.unwrap().unwrap();
}

#[tokio::test]
async fn each_end_refuses_the_other_ends_configuration() {
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    let (_out, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (reports, _rx) = reports();
    let wrong = accept(
        endpoint(&path, initiator_config(), TransportConfig::default()),
        outgoing.clone(),
        reports.clone(),
        stop.clone(),
    );
    assert!(matches!(wrong.await, Err(TransportError::WrongRole)));
    let wrong = initiate(
        endpoint(&path, acceptor_config(), TransportConfig::default()),
        outgoing,
        reports,
        stop,
    );
    assert!(matches!(wrong.await, Err(TransportError::WrongRole)));
    assert!(!path.exists());
}

fn connection(n: u64) -> ConnectionId {
    (1..n)
        .fold(ConnectionId::following(None), |id, _| ConnectionId::following(id))
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_never_reads_cannot_hold_shutdown_past_its_deadline() {
    let (feed, incoming) = mpsc::channel(4);
    let (_out, outgoing) = watch::channel(None);
    let (stop, stop_rx) = watch::channel(false);
    let (reports, mut rx) = reports();
    let role = acceptor_config().role().clone();
    let timeouts = session::Timeouts::default()
        .with_logout(Duration::from_millis(100))
        .unwrap();
    let mut shared = shared(Config::new(id(SERVER), role, timeouts).unwrap(), reports);
    shared.transport = TransportConfig::default()
        .with_io_timeout(Duration::from_secs(60))
        .unwrap();
    let budget = drain_budget(&shared);
    assert_eq!(budget, Duration::from_millis(350));
    let server = tokio::spawn(serve(incoming, Arc::new(shared), outgoing, stop_rx));

    let (stream, peer) = UnixStream::pair().unwrap();
    feed.send(Ok(stream)).await.unwrap();
    let peer = logged_on(peer).await;
    phase(&mut rx, is_active).await;
    // From now on the peer writes TestRequests and never reads, so the acceptor's answers fill
    // the socket buffer and one of its writes blocks.
    let (_, mut writer) = peer.into_inner().into_split();
    let flood = tokio::spawn(async move {
        for n in 2..20_000_u64 {
            let probe = from_client(
                n,
                Body::TestRequest {
                    id: session::TestReqId::new(1),
                },
            );
            if writer.write_all(probe.as_bytes()).await.is_err() {
                return;
            }
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await; // Virtual: passes once everything blocks.

    let stopped_at = Instant::now();
    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
    let took = stopped_at.elapsed();
    assert!(took <= budget, "shutdown took {took:?}, the budget is {budget:?}");
    let forced = until(&mut rx, |r| {
        matches!(r, Report::Forced { .. } | Report::StreamFailed { .. })
    })
    .await;
    assert_eq!(
        forced,
        Report::Forced {
            connection: connection(1)
        }
    );
    assert!(matches!(
        until(&mut rx, |r| matches!(
            r,
            Report::Session {
                event: Delivered::Lost { .. },
                ..
            }
        ))
        .await,
        Report::Session {
            event: Delivered::Lost {
                reason: LogoutReason::Disconnected
            },
            ..
        }
    ));
    flood.abort();
}

#[tokio::test(start_paused = true)]
async fn a_panic_during_accept_backoff_is_seen_at_once_and_reported() {
    let (feed, incoming) = mpsc::channel(4);
    let (_out, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (tx, mut rx) = mpsc::channel(256);
    let reports: Reports<Note> = Arc::new(move |r| {
        assert!(!matches!(&r, Report::Session { .. }), "deliberate callback panic");
        tx.try_send(r).unwrap();
    });
    let mut shared = shared(acceptor_config(), reports);
    shared.transport = TransportConfig::default()
        .with_accept_retry(Duration::from_secs(3600), Duration::from_secs(3600))
        .unwrap();
    let server = tokio::spawn(serve(incoming, Arc::new(shared), outgoing, stop));
    let (stream, mut peer) = UnixStream::pair().unwrap();
    feed.send(Ok(stream)).await.unwrap();
    feed.send(Err(io::Error::from_raw_os_error(Errno::MFILE.raw_os_error())))
        .await
        .unwrap();
    let backing_off = rx.recv().await.unwrap();
    assert!(matches!(
        backing_off,
        Report::AcceptFailed {
            retry_in: Some(_),
            ..
        }
    ));

    let start = Instant::now();
    peer.write_all(b"garbled\n").await.unwrap();
    assert!(matches!(server.await.unwrap(), Err(TransportError::Task(_))));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "seen during the hour of backoff"
    );
    assert_eq!(
        rx.recv().await,
        Some(Report::TaskFailed {
            connection: connection(1)
        })
    );
}

#[tokio::test(start_paused = true)]
async fn every_failed_task_is_reported_and_the_first_failure_is_returned() {
    let (feed, incoming) = mpsc::channel(4);
    let (_out, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (tx, mut rx) = mpsc::channel(256);
    // Connection 1 fails on its first report; connection 2 only when the drain that failure
    // starts closes it. So the order of the failures is fixed, and each panic names its own.
    let reports: Reports<Note> = Arc::new(move |r| {
        if let Report::Session { connection, event } = &r {
            let draining = matches!(
                event,
                Delivered::StateChanged {
                    to: Phase::Closed,
                    ..
                }
            );
            assert!(
                connection.get() != 1 && !draining,
                "callback panic on connection {connection}"
            );
        }
        tx.try_send(r).unwrap();
    });
    let shared = Arc::new(shared(acceptor_config(), reports));
    let server = tokio::spawn(serve(incoming, shared, outgoing, stop));
    let mut peers = Vec::new();
    for _ in 0..2 {
        let (stream, peer) = UnixStream::pair().unwrap();
        feed.send(Ok(stream)).await.unwrap();
        peers.push(peer);
    }
    tokio::task::yield_now().await;
    peers[0].write_all(b"garbled\n").await.unwrap();
    let Err(TransportError::Task(first)) = server.await.unwrap() else {
        panic!("a task failure is returned");
    };
    let message = *first.into_panic().downcast::<String>().unwrap();
    assert!(message.contains("callback panic on connection 1"), "{message}");
    let mut failed = Vec::new();
    while let Ok(r) = rx.try_recv() {
        if let Report::TaskFailed { connection } = r {
            failed.push(connection.get());
        }
    }
    assert_eq!(failed, [1, 2], "both reported, in the order they failed");
}

#[tokio::test(start_paused = true)]
async fn a_task_stuck_past_the_drain_deadline_is_aborted_and_reported() {
    let (feed, incoming) = mpsc::channel(4);
    let (_out, outgoing) = watch::channel(None);
    let (stop, stop_rx) = watch::channel(false);
    let (reports, mut rx) = reports();
    let mut shared = shared(acceptor_config(), reports);
    shared.faults.hang_on_exit = true;
    let backstop = drain_budget(&shared).saturating_add(shared.transport.tick());
    let server = tokio::spawn(serve(incoming, Arc::new(shared), outgoing, stop_rx));
    let (stream, peer) = UnixStream::pair().unwrap();
    feed.send(Ok(stream)).await.unwrap();
    let mut peer = logged_on(peer).await;
    phase(&mut rx, is_active).await;

    let stopped_at = Instant::now();
    stop.send(true).unwrap();
    answer_logout(&mut peer).await;
    phase(&mut rx, is_closed).await; // The connection ended; its task then hangs.
    server.await.unwrap().unwrap();
    assert_eq!(
        stopped_at.elapsed(),
        backstop,
        "aborted at the backstop, not later"
    );
    assert_eq!(
        rx.recv().await,
        Some(Report::Forced {
            connection: connection(1)
        })
    );
    assert!(rx.try_recv().is_err(), "nothing after the abort");
}

#[tokio::test(start_paused = true)]
async fn an_acceptor_with_a_non_default_interval_declares_a_silent_peer_dead_after_2_4_intervals() {
    let interval = Duration::from_secs(2);
    let range = HeartbeatRange::new(
        Heartbeat::new(interval).unwrap(),
        Heartbeat::new(interval).unwrap(),
    )
    .unwrap();
    let role = Role::Acceptor {
        peers: PeerSet::new([id(CLIENT)]).unwrap(),
        heartbeats: range,
    };
    let session = Config::new(id(SERVER), role, session::Timeouts::default()).unwrap();
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    let (_out, outgoing) = watch::channel(None);
    let (stop, stop_rx) = watch::channel(false);
    let (reports, mut rx) = reports();
    let server = tokio::spawn(accept_with_clock(
        Arc::new(TestClock::new()),
        endpoint(&path, session, TransportConfig::default()),
        outgoing,
        reports,
        stop_rx,
    ));
    tokio::task::yield_now().await; // Let the acceptor bind before the first connect.

    let mut peer = BufReader::new(UnixStream::connect(&path).await.unwrap());
    let logon = from_client(
        1,
        Body::Logon {
            heartbeat: Heartbeat::new(interval).unwrap(),
        },
    );
    peer.get_mut().write_all(logon.as_bytes()).await.unwrap();
    assert!(matches!(read_msg(&mut peer).await.body, Body::Logon { .. }));
    phase(&mut rx, is_active).await;

    // The peer now says nothing. Dead means silence for 2.4 intervals, here 4.8 s.
    let silent_since = Instant::now();
    let lost = until(&mut rx, |r| {
        matches!(
            r,
            Report::Session {
                event: Delivered::Lost { .. },
                ..
            }
        )
    })
    .await;
    let waited = silent_since.elapsed();
    assert!(
        matches!(
            lost,
            Report::Session {
                event: Delivered::Lost {
                    reason: LogoutReason::HeartbeatTimeout
                },
                ..
            }
        ),
        "{lost:?}"
    );
    let tick = TransportConfig::default().tick();
    let dead_at = interval.mul_f64(2.4);
    assert!(waited >= dead_at && waited <= dead_at + tick, "{waited:?}");

    stop.send(true).unwrap();
    server.await.unwrap().unwrap();
}

fn own_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn own_gid() -> u32 {
    rustix::process::getegid().as_raw()
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

/// The acceptor's transport for a peer of another user than this one, sharing through this
/// process's group.
fn for_another_user() -> TransportConfig {
    TransportConfig::default()
        .with_peer_uid(own_uid() ^ 1)
        .unwrap()
        .with_socket_group(own_gid())
        .unwrap()
}

/// Far longer than a refusal takes.
const REFUSAL: Duration = Duration::from_secs(5);

/// Runs `accept` to the error it must refuse to start with.
async fn start_refusal(path: &Path, transport: TransportConfig) -> TransportError {
    let (_keep, outgoing) = watch::channel(None);
    let (_stop, stopped) = watch::channel(false);
    let (reports, _events) = reports();
    let endpoint = endpoint(path, acceptor_config(), transport);
    timeout(REFUSAL, accept(endpoint, outgoing, reports, stopped))
        .await
        .expect("accept serves instead of refusing")
        .unwrap_err()
}

#[test]
fn acceptor_path_check_requires_a_real_directory_matching_the_transport() {
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    let links = directory();
    let link = links.path().join("run");
    std::os::unix::fs::symlink(dir.path(), &link).unwrap();
    let linked = socket_path(&link, "session.sock");
    let private = TransportConfig::default();
    let shared = for_another_user();

    for (mode, matching, other) in [(0o700, private, shared), (0o2710, shared, private)] {
        set_mode(dir.path(), mode);
        check_acceptor_socket_path(&path, &matching).unwrap();
        assert!(matches!(
            check_acceptor_socket_path(&path, &other),
            Err(TransportError::UnsafeDirectory(p)) if p == dir.path()
        ));
        assert!(matches!(
            check_acceptor_socket_path(&linked, &matching),
            Err(TransportError::UnsafeDirectory(p)) if p == link
        ));
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }
}

#[tokio::test]
async fn a_socket_group_is_required_exactly_when_accepting_another_user() {
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    let other = TransportConfig::default().with_peer_uid(own_uid() ^ 1).unwrap();
    assert!(matches!(
        check_acceptor_socket_path(&path, &other),
        Err(TransportError::SocketGroupRequired)
    ));
    assert!(matches!(
        start_refusal(&path, other).await,
        TransportError::SocketGroupRequired
    ));
    let group = TransportConfig::default().with_socket_group(own_gid()).unwrap();
    for own in [group, group.with_peer_uid(own_uid()).unwrap()] {
        assert!(matches!(
            check_acceptor_socket_path(&path, &own),
            Err(TransportError::SocketGroupNotUsed)
        ));
        assert!(matches!(
            start_refusal(&path, own).await,
            TransportError::SocketGroupNotUsed
        ));
    }
    let (_keep, outgoing) = watch::channel(None);
    let (_stop, stopped) = watch::channel(false);
    let (reports, _events) = reports();
    let initiator = endpoint(&path, initiator_config(), for_another_user());
    assert!(matches!(
        timeout(REFUSAL, initiate(initiator, outgoing, reports, stopped)).await,
        Ok(Err(TransportError::SocketGroupNotUsed))
    ));
    assert!(!path.exists());
}

#[tokio::test]
async fn a_shared_socket_needs_its_group_and_a_directory_only_its_owner_can_change() {
    let dir = directory();
    let path = socket_path(dir.path(), "session.sock");
    // Private, group-readable, group-writable, without setgid, and open to others.
    for mode in [0o700, 0o2750, 0o2730, 0o2770, 0o710, 0o2711] {
        set_mode(dir.path(), mode);
        assert!(
            matches!(
                start_refusal(&path, for_another_user()).await,
                TransportError::UnsafeDirectory(_)
            ),
            "{mode:o}"
        );
    }
    set_mode(dir.path(), 0o2710);
    let wrong_group = for_another_user().with_socket_group(own_gid() ^ 1).unwrap();
    assert!(matches!(
        check_acceptor_socket_path(&path, &wrong_group),
        Err(TransportError::UnsafeDirectory(_))
    ));
    assert!(matches!(
        start_refusal(&path, wrong_group).await,
        TransportError::UnsafeDirectory(_)
    ));
    // The same-user default still wants a private directory.
    set_mode(dir.path(), 0o2730);
    assert!(matches!(
        start_refusal(&path, TransportConfig::default()).await,
        TransportError::UnsafeDirectory(_)
    ));
    // A lock of any mode but 0600 is refused, not repaired.
    set_mode(dir.path(), 0o2710);
    let lock = dir.path().join("session.sock.lock");
    std::fs::write(&lock, "").unwrap();
    for mode in [0o640, 0o700, 0o400] {
        set_mode(&lock, mode);
        assert!(
            matches!(
                start_refusal(&path, for_another_user()).await,
                TransportError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied
            ),
            "{mode:o}"
        );
        assert_eq!(mode_of(&lock), mode);
    }
    assert!(!path.exists());
}

#[tokio::test]
async fn both_ends_refuse_their_own_user_when_another_is_expected() {
    let dir = directory();
    set_mode(dir.path(), 0o2710);
    let path = socket_path(dir.path(), "session.sock");
    let refused = PeerProblem::WrongUid { uid: own_uid() };

    let (_keep, outgoing) = watch::channel(None);
    let (stop, stopped) = watch::channel(false);
    let (server_reports, mut server_events) = reports();
    let server = tokio::spawn(accept(
        endpoint(&path, acceptor_config(), for_another_user()),
        outgoing.clone(),
        server_reports,
        stopped.clone(),
    ));
    tokio::task::yield_now().await; // Let the acceptor bind before the first connect.
    assert_eq!(mode_of(&path), 0o660);
    assert_eq!(std::fs::metadata(&path).unwrap().gid(), own_gid());
    assert_eq!(mode_of(&dir.path().join("session.sock.lock")), 0o600);

    let mut peer = UnixStream::connect(&path).await.unwrap();
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    assert!(received.is_empty());
    assert_eq!(
        server_events.recv().await,
        Some(Report::Refused {
            reason: RefuseReason::Peer(refused)
        })
    );

    let transport = TransportConfig::default().with_peer_uid(own_uid() ^ 1).unwrap();
    let (client_reports, mut client_events) = reports();
    let client = tokio::spawn(initiate(
        endpoint(&path, initiator_config(), transport),
        outgoing,
        client_reports,
        stopped,
    ));
    // The first report is the refusal: no session started.
    let first = client_events.recv().await;
    assert!(
        matches!(
            first,
            Some(Report::ConnectFailed {
                error: ConnectFailure::Peer(problem),
                ..
            }) if problem == refused
        ),
        "{first:?}"
    );
    stop.send(true).unwrap();
    client.await.unwrap().unwrap();
    server.await.unwrap().unwrap();
}

/// The group mode between real users. Root is needed only to start processes as other users:
/// the test re-runs this test binary once for each, with `ROLE` telling it what to be.
mod two_users {
    use std::io::{BufRead, BufReader as Lines, Lines as LineIter};
    use std::os::unix::fs::chown;
    use std::os::unix::net::UnixListener as StdListener;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdout, Command, Stdio};

    use super::*;

    // Made-up ids; none needs an account.
    const GROUP: u32 = 64000;
    const CONNECTOR: u32 = 64001;
    const NODE: u32 = 64002;
    const THIRD: u32 = 64003;

    const ROLE: &str = "SESSION_UDS_TEST_ROLE";
    const SOCKET: &str = "SESSION_UDS_TEST_SOCKET";
    /// Marks a child's lines among the test harness's own.
    const MARK: &str = "two-users: ";
    /// No child outlives this, so the parent's reads end even when something never happens.
    const LIFETIME: Duration = Duration::from_secs(30);

    fn say(line: &str) {
        println!("{MARK}{line}");
    }

    struct Process {
        child: Child,
        lines: LineIter<Lines<ChildStdout>>,
    }

    impl Process {
        fn start(program: &Path, user: u32, role: &str, socket: &Path) -> Self {
            // Setting the uid as root also drops root's supplementary groups.
            let mut child = Command::new(program)
                .args([
                    "--exact",
                    "transport::tests::two_users::process",
                    "--ignored",
                    "--nocapture",
                ])
                .env(ROLE, role)
                .env(SOCKET, socket)
                .uid(user)
                .gid(GROUP)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let lines = Lines::new(child.stdout.take().unwrap()).lines();
            Self { child, lines }
        }

        /// Reads up to the child's line `want`.
        fn expect(&mut self, want: &str) {
            let mut seen = Vec::new();
            for line in &mut self.lines {
                let line = line.unwrap();
                if let Some((_, said)) = line.split_once(MARK) {
                    if said == want {
                        return;
                    }
                    seen.push(said.to_owned());
                }
            }
            panic!("the process ended without saying {want:?}; it said {seen:?}");
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // It may have ended already, which is not a failure.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "needs root, to run processes as other users"]
    fn two_users_in_a_shared_group_connect_and_a_third_is_refused() {
        assert_eq!(own_uid(), 0, "run this test as root");
        let base = directory();
        set_mode(base.path(), 0o755);
        // The other users may not be able to reach the build directory.
        let program = base.path().join("test-binary");
        std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        set_mode(&program, 0o755);

        let shared = base.path().join("run");
        std::fs::create_dir(&shared).unwrap();
        chown(&shared, Some(CONNECTOR), Some(GROUP)).unwrap();
        set_mode(&shared, 0o2710);
        let socket = socket_path(&shared, "session.sock");

        let mut connector = Process::start(&program, CONNECTOR, "acceptor", &socket);
        connector.expect("listening");
        let mut node = Process::start(&program, NODE, "initiator", &socket);
        node.expect("active");
        connector.expect("active");

        // The third user is in the group, so it can connect, and gets nothing.
        let mut third = Process::start(&program, THIRD, "intruding-client", &socket);
        third.expect("closed without a word");
        connector.expect(&format!("refused {THIRD}"));

        // The connector dies and returns: a stale socket is replaced, the node comes back.
        drop(connector);
        let mut connector = Process::start(&program, CONNECTOR, "acceptor", &socket);
        node.expect("active");
        connector.expect("active");

        // The third user serving a socket of its own is refused by the node.
        let theirs = base.path().join("third");
        std::fs::create_dir(&theirs).unwrap();
        chown(&theirs, Some(THIRD), Some(GROUP)).unwrap();
        set_mode(&theirs, 0o750);
        let socket = socket_path(&theirs, "session.sock");
        let mut server = Process::start(&program, THIRD, "intruding-server", &socket);
        server.expect("listening");
        let mut node = Process::start(&program, NODE, "initiator", &socket);
        node.expect(&format!("refused {THIRD}"));
    }

    #[tokio::test]
    #[ignore = "one process of the two-user test, which starts it"]
    async fn process() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        let socket = std::path::PathBuf::from(std::env::var_os(SOCKET).unwrap());
        timeout(LIFETIME, run(&role, &socket)).await.unwrap();
    }

    async fn run(role: &str, socket: &Path) {
        let (_keep, outgoing) = watch::channel(None);
        let (_stop, stopped) = watch::channel(false);
        let reports: Reports<Note> = Arc::new(|report| {
            if let Report::Session {
                event: Delivered::StateChanged { to, .. },
                ..
            } = report
            {
                if is_active(to) {
                    say("active");
                }
            } else if let Report::Refused {
                reason: RefuseReason::Peer(PeerProblem::WrongUid { uid }),
            }
            | Report::ConnectFailed {
                error: ConnectFailure::Peer(PeerProblem::WrongUid { uid }),
                ..
            } = report
            {
                say(&format!("refused {uid}"));
            }
        });
        match role {
            "acceptor" => {
                let transport = TransportConfig::default()
                    .with_peer_uid(NODE)
                    .unwrap()
                    .with_socket_group(GROUP)
                    .unwrap();
                let server = accept(
                    endpoint(socket, acceptor_config(), transport),
                    outgoing,
                    reports,
                    stopped,
                );
                let announce = async {
                    // A stale socket may be there already; only a live one takes a connection,
                    // and one from this user is refused without a session.
                    while UnixStream::connect(socket).await.is_err() {
                        sleep(Duration::from_millis(10)).await;
                    }
                    say("listening");
                    std::future::pending::<()>().await;
                };
                tokio::select! {
                    result = server => result.unwrap(),
                    () = announce => {}
                }
            }
            "initiator" => {
                let transport = TransportConfig::default()
                    .with_peer_uid(CONNECTOR)
                    .unwrap()
                    .with_reconnect(Duration::from_millis(10), Duration::from_millis(100))
                    .unwrap();
                let initiator = endpoint(socket, initiator_config(), transport);
                initiate(initiator, outgoing, reports, stopped).await.unwrap();
            }
            "intruding-client" => {
                let mut stream = UnixStream::connect(socket).await.unwrap();
                let mut received = Vec::new();
                stream.read_to_end(&mut received).await.unwrap();
                assert!(received.is_empty());
                say("closed without a word");
            }
            "intruding-server" => {
                let listener = StdListener::bind(socket).unwrap();
                set_mode(socket, 0o660);
                say("listening");
                // Hold the connection open: the node refuses it on its credentials alone.
                let _held = listener.accept().unwrap();
                std::future::pending::<()>().await;
            }
            other => panic!("unknown role {other}"),
        }
    }
}
