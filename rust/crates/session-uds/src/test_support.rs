//! Fixtures shared by the unit tests: made-up identities, a small application codec, report
//! capture.

use std::os::unix::fs::PermissionsExt;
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
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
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
