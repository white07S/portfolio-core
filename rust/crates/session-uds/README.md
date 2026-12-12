# session-uds

A Unix-domain-socket transport for the `session` state machine, with a strict
newline-delimited JSON codec. Two processes, of one user or of two users you name, exchange
your application's messages over a FIX-style session: Logon, heartbeats, sequence and identity checks, Logout.

- `accept` owns a socket path and serves several connections, each a session as the acceptor.
- `initiate` keeps one connection to that path up, as the initiator, reconnecting with a
  bounded backoff until you stop it.
- Your application supplies its message type and how it is encoded, through `AppCodec`.
- Every session event and every transport failure reaches you as a `Report`.

## Stability

Before 1.0, a minor release (0.x to 0.x+1) may break the API or the wire format; a patch release
(0.x.y to 0.x.y+1) does not. From 1.0, breaking changes need a major release.
Upgrade both ends together across a minor release.

## Quick start

```rust,no_run
use std::sync::Arc;
use session::{CompId, Config, HeartbeatRange, PeerSet, Role, Timeouts};
use session_uds::{AppCodec, AppDecodeError, AppMsgType, Endpoint, TransportConfig, accept};

/// The application's one message: a free-text note, sent as `{"note": "..."}`.
struct Notes;

impl AppCodec for Notes {
    type Msg = String;

    fn msg_type(&self, _: &String) -> AppMsgType {
        AppMsgType::new("UN").expect("a valid literal")
    }

    fn encode(&self, note: &String) -> String {
        serde_json::json!({ "note": note }).to_string()
    }

    fn decode(&self, _: &AppMsgType, payload: &str) -> Result<String, AppDecodeError> {
        let value: serde_json::Value =
            serde_json::from_str(payload).map_err(|_| AppDecodeError::InvalidPayload)?;
        match value.get("note").and_then(|n| n.as_str()) {
            Some(note) => Ok(note.to_owned()),
            None => Err(AppDecodeError::InvalidPayload),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let role = Role::Acceptor {
        peers: PeerSet::new([CompId::new("client")?])?,
        heartbeats: HeartbeatRange::default(),
    };
    let endpoint = Endpoint {
        // The directory must exist, belong to this user and have mode 0700.
        socket: "/srv/example/run/session.sock".into(),
        session: Config::new(CompId::new("server")?, role, Timeouts::default())?,
        transport: TransportConfig::default().with_max_connections(2)?,
        codec: Notes,
    };
    let (latest, outgoing) = tokio::sync::watch::channel(Some("hello".to_owned()));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let reports = Arc::new(|report| println!("{report:?}"));
    let server = tokio::spawn(accept(endpoint, outgoing, reports, stopped));

    latest.send(Some("a newer note".to_owned()))?; // sent to every active connection
    stop.send(true)?; // stop intake, log every connection out, remove the socket
    server.await??;
    Ok(())
}
```

The initiator is the same with `Role::Initiator { target, heartbeat }` and `initiate`.

To run the two ends as two users, name at each end the one user it may talk to, and give the
acceptor a group that both belong to:

```rust,no_run
use session_uds::TransportConfig;

// The acceptor runs as uid 1001 and accepts uid 1002, which reaches it through gid 2000.
let acceptor = TransportConfig::default()
    .with_peer_uid(1002)?
    .with_socket_group(2000)?;
// The initiator runs as uid 1002 and trusts only uid 1001.
let initiator = TransportConfig::default().with_peer_uid(1001)?;
# Ok::<(), session::ConfigError>(())
```

Make the socket's directory before starting the acceptor:

```sh
install -d -o 1001 -g 2000 -m 2710 /srv/example/run
```

## How it works

Each connection runs one task: it reads frames, turns each into an event for `session::step`,
reports the decision, then writes the messages the decision produced. Ticks drive deadlines.
Each task reads its supplied `clock::Clock` and passes timestamps into the session machine.
`accept` and `initiate` use `clock::RealClock`, anchored once for the transport run. Use
`accept_with_clock(clock, endpoint, outgoing, reports, stop)` or `initiate_with_clock` to supply
an `Arc<dyn clock::Clock + Send + Sync>`. The clock must never step backwards; paused-time tests
supply an implementation driven by Tokio time. Sleeps and I/O deadlines always use Tokio time.

- **Application messages are latest-value.** You hand the transport a `watch` channel. The
  current value is sent after each Logon and again on every change; intermediate values may be
  skipped. Nothing is queued or replayed across connections. Send commands that must not be lost
  some other way.
- **Reports** are synchronous callbacks, in order for each connection, and every report of a
  decision arrives before any of its writes. Calls for different connections may run
  concurrently. The callback must return promptly and must not panic; the transport neither
  queues nor drops reports, so persisting them is your job.
- **Failures are reported, never dropped.** A peer of another user or over the connection limit
  (`Refused`), a failed or temporarily failing `accept` (`AcceptFailed`, with the retry delay or
  none when fatal), a failed connection attempt (`ConnectFailed`, with the retry delay), a
  broken stream (`StreamFailed`), an application message that cannot be encoded (`NotSent`), a
  connection cut off at the shutdown deadline (`Forced`), a connection task that panicked
  (`TaskFailed`, each one, with its connection id), and every session refusal and loss with its
  reason. During an `accept` backoff the acceptor keeps watching its connections, so a panic is
  seen at once, not when the backoff ends.
- **Reads are cancel-safe.** A partial frame survives a tick or an outgoing update. Each write is
  bounded by `io_timeout`; a write that fails or times out closes that stream, and a partly
  written message is never resumed.

### Shutdown

Set `stop` to true (or drop its sender), then await the future. The acceptor stops accepting
first; every connection then exchanges Logout or reaches the logout timeout, and its end is
reported; finally the socket is removed. A fatal `accept` error or a panicking connection task
takes the same path; the first such failure is returned. Dropping the future instead aborts
the connections without Logout or final reports.

Shutdown has a deadline. From the moment a connection sees the stop, even in the middle of a
write, it has the session's logout timeout plus one `tick` to close. A write still blocked
then (a peer that stopped reading, say) is abandoned, and the connection is reported as
`Forced`. If its session was still open, the change to `Closed` and `Lost` follow; if the
session had already closed (the write was the answer to the peer's Logout), the change to
`Closed` and `PeerLoggedOut` came first and `Forced` is the last report. Either way each connection reports its change to `Closed`
exactly once. The acceptor waits one more `tick` for its tasks, then aborts any that are left
and reports each as `Forced`. So `accept` returns within logout timeout plus
two ticks of the stop, unless a report callback blocks.

### Security boundary

Callers choose the socket path; its full length, including a trailing NUL, must fit the
platform's Unix socket address (108 bytes on Linux, 104 on macOS).

Each end trusts exactly one uid: `peer_uid`, or without it the process's own effective uid. On
every accept and every reconnect the kernel's peer credentials must give that uid before any
Logon is read or sent. A peer whose credentials cannot be read, or who runs as any other user,
is refused, including this process's own user when another one was selected. The session's
identity and heartbeat checks apply on top, and no setting turns a check off.

The acceptor also checks the socket's immediate directory and sets the socket's mode, in one of
two ways. The initiator checks no file: it trusts whatever answers at the path, as long as its
uid matches.

| | Same user (default) | Two users |
|---|---|---|
| `peer_uid` | unset, or this process's uid | the other user's uid |
| `socket_group` | must be unset | required on the acceptor; refused by `initiate` |
| directory | real, owned by the acceptor, mode 0700 | real, owned by the acceptor, that group, mode exactly 02710 |
| socket | mode 0600 | that group, mode 0660, both verified before serving |
| lock file | created 0600 | created 0600; refused at any other mode |

`accept` and `initiate` refuse to start on a group that is missing or unused
(`SocketGroupRequired`, `SocketGroupNotUsed`), and `accept` on an unsafe directory
(`UnsafeDirectory`). In the two-user mode the group may only traverse the directory, so only
the acceptor's user can create, replace or remove entries there; setgid gives them the
directory's group. The acceptor's user must be a member of that group. Membership lets a user
attempt a connection and nothing more: a third member is refused by uid at either end. Use a
group dedicated to the two users, and keep each user's credentials and other files outside the
directory.

You must trust the directory's ancestors and every process of each selected uid, in that user's
role. A lock file beside the socket (`<socket>.lock`) serialises acceptors and is kept across
restarts; do not delete it while a process may own the socket. Startup refuses regular files,
symlinks, live listeners and lock competitors, and replaces a stale socket (one that refuses
connections) only while holding the lock. Cleanup removes only the socket inode it created.

If your acceptor binds later, call `check_acceptor_socket_path(&endpoint.socket, &endpoint.transport)`
at startup to catch a missing or unused group or an unsafe directory in either mode. This check
creates no files. `accept` repeats it at bind time. Use `check_socket_path` for the same-user
directory check alone.

### Wire format

One JSON object per line, at most 4096 bytes (`MAX_LINE`) before the newline. Session fields use
FIX tag numbers as keys: `35` MsgType, `34` MsgSeqNum, `52` SendingTime (Unix milliseconds),
`49` SenderCompID, `56` TargetCompID, `108` HeartBtInt (seconds), `141` ResetSeqNumFlag (`"Y"`),
`112` TestReqID, `45` RefSeqNum, `373` reject reason, `58` logout reason. An application message
has MsgType `U` plus 1 to 7 letters or digits, and its fields as one object under `"app"`.

Limits. A line nests objects and arrays at most 32 deep (`MAX_DEPTH`, the message object
counting as one); this is checked in one pass before any parsing. The encoder sends an
application payload only if its compact JSON is at most 3840 bytes (`MAX_APP_PAYLOAD`) and it
nests at most 31 deep (`MAX_APP_DEPTH`), so whatever it sends fits a line and decodes
unchanged; anything larger is reported as `NotSent` and not sent. The decoder is more liberal:
it accepts any payload that fits within `MAX_LINE` and `MAX_DEPTH`. A message decoded with a
larger payload is delivered normally, but re-encoding it would be refused.

Decoding is strict: every required key present, no unknown key, no key twice in any object at
any depth, values of the right type and in range. Anything else is refused with a typed reason
(`session::Garbled`) and ends the session. This is not the FIX tag=value wire format and has no
checksum; it relies on the local stream being reliable.

## Configuration

`TransportConfig::default()` and the `with_*` methods; each refuses a value outside its bounds
with a `session::ConfigError` naming the option. Session options are in the `session` README.

| Option | Default | Bounds | Meaning |
|---|---|---|---|
| `max_connections` | 8 | 1 to 1024 | connections the acceptor serves at once |
| `io_timeout` | 2 s | 10 ms to 60 s | bound on one connect, one write, the stale-socket probe |
| `tick` | 250 ms | 10 ms to 1 s | how often deadlines are checked |
| `reconnect` | 1 s to 30 s | each 10 ms to 1 h, min <= max | initiator's backoff between attempts |
| `accept_retry` | 100 ms to 5 s | each 10 ms to 1 h, min <= max | acceptor's backoff after a temporary `accept` error |
| `peer_uid` | the process's effective uid | 0 to 2^32 - 2 | the one user the peer may run as, at either end |
| `socket_group` | none | 0 to 2^32 - 2 | group of the socket, on an acceptor of another user; see the security boundary |

No transport setting is fixed inside the crate. The heartbeat interval is a session option: the
initiator sets it in `Role::Initiator { heartbeat }`, and the acceptor accepts the interval in
the peer's Logon if it lies in `Role::Acceptor { heartbeats }` (default 1 s to 60 s), refusing
any other. A peer silent for 2.4 intervals is declared dead.

## Limits

- Linux and other Unix systems with `SO_PEERCRED`-style credentials; tested on Linux only.
- One peer user per end. An acceptor cannot serve two different users.
- Application messages are latest-value, at most once per connection; see above.
- A SendingTime is the wall clock read once per transport run plus monotonic time since, rounded down
  to milliseconds on the wire. A large wall-clock correction can make a peer refuse messages
  as stale until the transport is restarted with a new anchor.

## Panic policy

No `unwrap`, `expect`, `panic!`, indexing or unchecked arithmetic outside tests; the workspace
lints `unwrap_used`, `expect_used`, `panic`, `indexing_slicing` and `arithmetic_side_effects`
deny them (`clippy.toml` relaxes the first four in tests only). Two `disallowed-methods` bans go
with them: timestamps come only from the `clock` crate, with runtime reads for deadlines, and
tasks are spawned only into the acceptor's owned `JoinSet`, never detached with `tokio::spawn`.
The codec does not
panic on any input. A panic in your report callback or `AppCodec` while serving a connection
ends that connection's task; the acceptor reports it as `TaskFailed`, drains the others and
returns `TransportError::Task`. A panic in a report the acceptor or initiator makes itself
(`Refused`, `AcceptFailed`, `ConnectFailed`, `Reconnecting`, `TaskFailed`, or `Forced` after an
abort) unwinds out of `accept` or `initiate`.
`unsafe` is forbidden.

## Tests and fuzzing

`cargo test -p session-uds` covers:
- codec round trips and strictness, with property tests whose generator produces duplicate
  keys, unknown keys, wrong types and missing fields, and a check that it reaches each;
- the exact line limit and the depth limit, at the limit and one past, including 2047 nested
  arrays and deep nesting inside the application payload;
- the encoder's boundary law (whatever `encode` accepts, `decode` returns unchanged), with a
  generator shown to reach the size and depth limits from both sides;
- a never-panics property on the decoder;
- cancelled partial reads, bounded writes, peer reset and outgoing fairness;
- socket ownership and staleness, and admission limits;
- every refusal of the security boundary: the wrong user at either end, unreadable
  credentials, a missing or unused group, a wrong group, a group-writable or otherwise unsafe
  directory and a lock of another mode than 0600;
- the shutdown deadline against a peer that never reads;
- panics during an accept backoff, every failed task reported, temporary and fatal `accept`
  errors;
- reconnect backoff and Logout on both ends.

Timing tests run on Tokio's paused clock.

One test connects and reconnects two real users and turns away a third member of their group at
either end. It is ignored by default because it needs root to start processes as other users
(no accounts have to exist). CI runs it; on Linux:

```sh
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=sudo \
  cargo test -p session-uds --lib -- --ignored two_users_in_a_shared_group
```

`../../fuzz` holds a `cargo fuzz` target for the decoder (`cargo +nightly fuzz run decode`). It
also builds on stable (`cargo build --locked` in `../../fuzz`), where it can only run without
coverage guidance. The decoder's never-panics properties take more cases with
`PROPTEST_CASES=20000 cargo test -p session-uds --lib -- never_panics`.
