#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::panic, reason = "a test fails by panicking")]
//! The liveness client against a connector's end of the session. Everything here is made up.

use std::convert::Infallible;
use std::future::poll_fn;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::task::{Context, Waker};
use std::thread::JoinHandle;
use std::time::Duration;

use connector_client::{LivenessClient, LivenessStartError, SessionSettings};
use ids::VenueId;
use node::{Input, VenueFact};
use node_runtime::Arrivals as _;
use session::{CompId, Config, HeartbeatRange, PeerSet, Role, Timeouts};
use session_uds::{AppCodec, AppDecodeError, AppMsgType, Endpoint, TransportConfig, TransportError, accept};
use tempfile::TempDir;
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixListener;
use tokio::runtime::Builder;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;

struct NoMessages;

impl AppCodec for NoMessages {
    type Msg = Infallible;

    fn msg_type(&self, message: &Infallible) -> AppMsgType {
        match *message {}
    }

    fn encode(&self, message: &Infallible) -> String {
        match *message {}
    }

    fn decode(&self, _: &AppMsgType, _: &str) -> Result<Infallible, AppDecodeError> {
        Err(AppDecodeError::InvalidPayload)
    }
}

struct Connector {
    stop: watch::Sender<bool>,
    task: JoinSet<Result<(), TransportError>>,
}

/// A real `session-uds` acceptor: the connector's end, until `stopped` says so.
fn acceptor(
    socket: &Path,
    stopped: watch::Receiver<bool>,
) -> impl Future<Output = Result<(), TransportError>> + Send + 'static {
    let role = Role::Acceptor {
        peers: PeerSet::new([CompId::new("node").unwrap()]).unwrap(),
        heartbeats: HeartbeatRange::default(),
    };
    let endpoint = Endpoint {
        socket: socket.to_owned(),
        session: Config::new(CompId::new("connector").unwrap(), role, Timeouts::default()).unwrap(),
        transport: TransportConfig::default(),
        codec: NoMessages,
    };
    let (_, outgoing) = watch::channel(None);
    accept(endpoint, outgoing, Arc::new(|_| {}), stopped)
}

impl Connector {
    fn start(socket: &Path) -> Self {
        let (stop, stopped) = watch::channel(false);
        let mut task = JoinSet::new();
        task.spawn(acceptor(socket, stopped));
        Self { stop, task }
    }

    /// Logs the session out and removes the socket.
    async fn stop(mut self) {
        self.stop.send(true).unwrap();
        self.task.join_next().await.unwrap().unwrap().unwrap();
    }
}

/// A connector on its own runtime and thread, so that it can be lost without a Logout.
struct LosableConnector {
    silence: oneshot::Sender<()>,
    close: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl LosableConnector {
    #[expect(
        clippy::disallowed_methods,
        reason = "the thread waits so that nothing drives the runtime"
    )]
    fn start(socket: &Path) -> Self {
        let (silence, silenced) = oneshot::channel::<()>();
        let (close, closed) = mpsc::channel::<()>();
        let socket = socket.to_owned();
        let thread = std::thread::spawn(move || {
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            let (_stop, stopped) = watch::channel(false);
            let _task = runtime.spawn(acceptor(&socket, stopped));
            // The connector runs only while this blocks.
            let _ = runtime.block_on(silenced);
            // Now nothing drives it: its sockets stay open and nothing is sent. Dropping the
            // runtime, once `close` is dropped, closes them.
            let _ = closed.recv();
        });
        Self {
            silence,
            close,
            thread,
        }
    }

    /// Stops reading and writing, with the connection left open. The returned sender holds it
    /// open until dropped.
    fn fall_silent(self) -> mpsc::Sender<()> {
        self.silence.send(()).unwrap();
        self.close
    }

    /// Closes the connector's side of the socket without a Logout.
    fn close_socket(self) {
        drop((self.silence, self.close));
        self.thread.join().unwrap();
    }
}

fn directory() -> (TempDir, PathBuf) {
    // TMPDIR may be longer than a Unix socket address can hold.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("session.sock");
    (dir, socket)
}

fn settings(socket: &Path) -> SessionSettings {
    SessionSettings {
        endpoint: socket.to_str().unwrap().to_owned(),
        heartbeat: 1000,
        timeout: 1000,
        venue: "V1".to_owned(),
        source: 4,
        node_id: "node".to_owned(),
        connector_id: "connector".to_owned(),
    }
}

/// The `connected` of the next fact.
async fn next(client: &mut LivenessClient) -> bool {
    let external = tokio::time::timeout(
        Duration::from_secs(20),
        poll_fn(|context| client.poll_input(context)),
    )
    .await
    .unwrap();
    let Input::Venue(VenueFact::SessionStatus { venue, connected }) = external.input() else {
        panic!("not a session status: {external:?}");
    };
    assert_eq!(*venue, VenueId::new("V1").unwrap());
    connected.to_owned()
}

#[tokio::test]
async fn a_lost_and_restored_session_gives_one_fact_each() {
    let (_dir, socket) = directory();
    let mut client = LivenessClient::start(&settings(&socket)).unwrap();
    // Nothing listens yet.
    assert!(!next(&mut client).await);

    let connector = Connector::start(&socket);
    assert!(next(&mut client).await);
    connector.stop().await;
    assert!(!next(&mut client).await);

    let connector = Connector::start(&socket);
    assert!(next(&mut client).await);
    connector.stop().await;
    assert!(!next(&mut client).await);
}

#[tokio::test]
async fn the_selected_connector_user_logs_on() {
    let (dir, socket) = directory();
    let uid = dir.path().metadata().unwrap().uid();
    let connector = Connector::start(&socket);
    let mut client = LivenessClient::start_with_peer_uid(&settings(&socket), uid).unwrap();
    // The first attempt may come before the connector listens.
    while !next(&mut client).await {}
    connector.stop().await;
    assert!(!next(&mut client).await);
}

#[tokio::test]
async fn a_wrong_user_gets_no_logon_even_on_reconnect() {
    let (dir, socket) = directory();
    let uid = dir.path().metadata().unwrap().uid();
    let listener = UnixListener::bind(&socket).unwrap();
    let other_uid = if uid == 0 { 1 } else { 0 };
    let mut client = LivenessClient::start_with_peer_uid(&settings(&socket), other_uid).unwrap();
    assert!(!next(&mut client).await);

    // Observe both connections close before the first byte of Logon.
    tokio::time::timeout(Duration::from_secs(20), async {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        }
    })
    .await
    .unwrap();
    let mut context = Context::from_waker(Waker::noop());
    assert!(client.poll_input(&mut context).is_pending());
}

#[tokio::test]
async fn a_broken_stream_is_told_as_down() {
    let (_dir, socket) = directory();
    let connector = LosableConnector::start(&socket);
    let mut client = LivenessClient::start(&settings(&socket)).unwrap();
    // The first attempt may come before the connector listens.
    while !next(&mut client).await {}

    connector.close_socket();
    assert!(!next(&mut client).await);
}

#[tokio::test]
async fn a_peer_that_falls_silent_is_told_as_down() {
    let (_dir, socket) = directory();
    let connector = LosableConnector::start(&socket);
    let mut client = LivenessClient::start(&settings(&socket)).unwrap();
    while !next(&mut client).await {}

    let _open = connector.fall_silent();
    // Only the heartbeat can tell: the socket stays open.
    assert!(!next(&mut client).await);
}

#[tokio::test]
async fn a_peer_that_never_logs_on_is_told_as_down() {
    let (_dir, socket) = directory();
    // Connections wait in the backlog and are never answered.
    let _silent = UnixListener::bind(&socket).unwrap();
    let mut client = LivenessClient::start(&settings(&socket)).unwrap();
    assert!(!next(&mut client).await);
}

type Spoil = fn(&mut SessionSettings);

#[tokio::test]
async fn settings_that_cannot_work_are_refused() {
    use LivenessStartError::{BadEndpoint, BadHeartbeat, BadId, BadTimeout, BadVenue};
    let base = settings(Path::new("/srv/example/session.sock"));
    assert_eq!(
        LivenessClient::start_with_peer_uid(&base, u32::MAX).err(),
        Some(LivenessStartError::BadPeerUid)
    );
    let cases: [(Spoil, LivenessStartError); 6] = [
        (|s| s.endpoint.clear(), BadEndpoint),
        (|s| s.venue.clear(), BadVenue),
        (|s| s.heartbeat = 1500, BadHeartbeat),
        (|s| s.timeout = 0, BadTimeout),
        (|s| s.node_id.clear(), BadId),
        (|s| s.connector_id = "node".to_owned(), BadId),
    ];
    for (spoil, expected) in cases {
        let mut settings = base.clone();
        spoil(&mut settings);
        assert_eq!(LivenessClient::start(&settings).err(), Some(expected));
    }
}
