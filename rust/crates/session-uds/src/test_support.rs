//! Fixtures shared by the unit tests: made-up identities, a small application codec, report
//! capture.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use session::{CompId, Config, Delivered, Heartbeat, HeartbeatRange, PeerSet, Phase, Role, Timeouts};
use tokio::sync::mpsc;

use crate::codec::{AppCodec, AppDecodeError, AppMsgType};
use crate::config::TransportConfig;
use crate::connection::Shared;
use crate::report::{Report, Reports};

pub(crate) const CLIENT: &str = "client";
pub(crate) const SERVER: &str = "server";
pub(crate) const HB: Duration = Duration::from_secs(5);

pub(crate) fn id(raw: &str) -> CompId {
    CompId::new(raw).unwrap()
}

pub(crate) fn directory() -> tempfile::TempDir {
    // TMPDIR may be longer than a Unix socket address can hold.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

// Leave room for the trailing NUL in macOS's 104-byte sun_path, also fitting Linux's 108.
const MAX_SOCKET_PATH_BYTES: usize = 103;

pub(crate) fn socket_path(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let len = path.as_os_str().len();
    assert!(
        len <= MAX_SOCKET_PATH_BYTES,
        "test socket path exceeds the {MAX_SOCKET_PATH_BYTES}-byte limit: {} ({len} bytes)",
        path.display()
    );
    path
}

pub(crate) fn initiator_config() -> Config {
    let role = Role::Initiator {
        target: id(SERVER),
        heartbeat: Heartbeat::new(HB).unwrap(),
    };
    Config::new(id(CLIENT), role, Timeouts::default()).unwrap()
}

pub(crate) fn acceptor_config() -> Config {
    let role = Role::Acceptor {
        peers: PeerSet::new([id(CLIENT)]).unwrap(),
        heartbeats: HeartbeatRange::default(),
    };
    Config::new(id(SERVER), role, Timeouts::default()).unwrap()
}

/// A made-up application: notes of text, and numeric levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Note {
    Text(String),
    Level(u64),
}

pub(crate) struct Notes;

impl AppCodec for Notes {
    type Msg = Note;

    fn msg_type(&self, msg: &Note) -> AppMsgType {
        AppMsgType::new(match msg {
            Note::Text(_) => "UT",
            Note::Level(_) => "UL",
        })
        .unwrap()
    }

    fn encode(&self, msg: &Note) -> String {
        match msg {
            Note::Text(text) => json!({ "text": text }),
            Note::Level(level) => json!({ "level": level }),
        }
        .to_string()
    }

    fn decode(&self, msg_type: &AppMsgType, payload: &str) -> Result<Note, AppDecodeError> {
        let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(payload) else {
            return Err(AppDecodeError::InvalidPayload);
        };
        let note = match msg_type.as_str() {
            "UT" => fields
                .remove("text")
                .and_then(|v| v.as_str().map(|s| Note::Text(s.to_owned()))),
            "UL" => fields.remove("level").and_then(|v| v.as_u64()).map(Note::Level),
            _ => return Err(AppDecodeError::UnknownMsgType),
        };
        match note {
            Some(note) if fields.is_empty() => Ok(note),
            Some(_) | None => Err(AppDecodeError::InvalidPayload),
        }
    }
}

/// An application whose message is its own raw payload text: lets tests put any bytes under
/// `"app"`.
pub(crate) struct Raw;

impl AppCodec for Raw {
    type Msg = String;

    fn msg_type(&self, _: &String) -> AppMsgType {
        AppMsgType::new("UR").unwrap()
    }

    fn encode(&self, msg: &String) -> String {
        msg.clone()
    }

    fn decode(&self, _: &AppMsgType, payload: &str) -> Result<String, AppDecodeError> {
        Ok(payload.to_owned())
    }
}

pub(crate) fn reports() -> (Reports<Note>, mpsc::Receiver<Report<Note>>) {
    let (tx, rx) = mpsc::channel(1024);
    (
        Arc::new(move |r| tx.try_send(r).expect("bounded test transcript")),
        rx,
    )
}

pub(crate) fn shared(config: Config, reports: Reports<Note>) -> Shared<Notes> {
    Shared {
        codec: Notes,
        clock: Arc::new(TestClock::new()),
        session: Arc::new(config),
        transport: TransportConfig::default(),
        reports,
        faults: Faults::default(),
    }
}

/// Failures the connection code can be made to show, in tests only.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Faults {
    /// Writes from this one on (0 is the first) never complete, as if the peer stopped reading.
    pub(crate) hold_writes_from: Option<usize>,
    /// A connection's task never finishes after its connection ends, as a stuck task would not.
    pub(crate) hang_on_exit: bool,
}

/// The next report matching `want`, skipping others; fails after a minute. The tests that use
/// it run on the paused clock, where that minute is virtual and longer than any backoff.
pub(crate) async fn until(
    rx: &mut mpsc::Receiver<Report<Note>>,
    want: impl Fn(&Report<Note>) -> bool,
) -> Report<Note> {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let r = rx.recv().await.expect("report stream ended");
            if want(&r) {
                return r;
            }
        }
    })
    .await
    .expect("report deadline")
}

/// The next phase change into a phase matching `want`.
pub(crate) async fn phase(rx: &mut mpsc::Receiver<Report<Note>>, want: fn(Phase) -> bool) -> Report<Note> {
    until(
        rx,
        |r| matches!(r, Report::Session { event: Delivered::StateChanged { to, .. }, .. } if want(*to)),
    )
    .await
}

/// Timestamp source driven by Tokio's paused time, with a fixed, synthetic epoch.
pub(crate) struct TestClock {
    start: tokio::time::Instant,
}

impl TestClock {
    #[expect(clippy::disallowed_methods, reason = "test clock follows paused runtime time")]
    pub(crate) fn new() -> Self {
        Self {
            start: tokio::time::Instant::now(),
        }
    }
}

impl clock::Clock for TestClock {
    fn now(&self) -> clock::Timestamp {
        clock::Timestamp::from_unix_millis(1_000_000).plus(self.start.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn test_clock_tracks_paused_runtime_time() {
        use clock::Clock;

        let clock = TestClock::new();
        let before = clock.now();
        tokio::time::advance(Duration::from_nanos(1_234_567)).await;
        assert_eq!(clock.now().since(before), Duration::from_nanos(1_234_567));
        assert_eq!(clock.now(), clock.now());
    }

    #[test]
    fn socket_directories_are_short_unique_and_removed() {
        let first = directory();
        let second = directory();
        assert_ne!(first.path(), second.path());
        assert_eq!(first.path().parent(), Some(Path::new("/tmp")));
        assert_eq!(
            std::fs::metadata(first.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let path = socket_path(first.path(), "session.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let dir_path = first.path().to_owned();
        drop(listener);
        drop(first);
        assert!(!path.exists());
        assert!(!dir_path.exists());
        assert!(second.path().exists());
    }

    #[test]
    fn sockets_ignore_long_tmpdir() {
        let parent = directory();
        let tmpdir = parent.path().join("long".repeat(32));
        std::fs::create_dir(&tmpdir).unwrap();
        assert!(tmpdir.as_os_str().len() > 108);
        // Set the environment only for a child; other tests run concurrently in this process.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_support::tests::socket_directories_are_short_unique_and_removed",
            ])
            .env("TMPDIR", &tmpdir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "socket fixture failed with a long TMPDIR:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn socket_path_accepts_the_portable_byte_limit() {
        let path = socket_path(Path::new("/tmp"), &"a".repeat(98));
        assert_eq!(path.as_os_str().len(), MAX_SOCKET_PATH_BYTES);
    }

    #[test]
    fn socket_path_reports_overlong_paths_in_bytes() {
        // Both names cross the byte limit; the second is below it in character count.
        for name in ["a".repeat(99), "é".repeat(50)] {
            let path = Path::new("/tmp").join(&name);
            let panic = std::panic::catch_unwind(|| socket_path(Path::new("/tmp"), &name)).unwrap_err();
            let message = panic.downcast_ref::<String>().unwrap();
            assert_eq!(
                message,
                &format!(
                    "test socket path exceeds the 103-byte limit: {} ({} bytes)",
                    path.display(),
                    path.as_os_str().len()
                )
            );
        }
    }
}
