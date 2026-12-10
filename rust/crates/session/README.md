# session

A FIX-style session layer as a pure state machine. Two named parties log on, keep the link
alive with heartbeats and test requests, check sequence numbers, sending times and identities,
and log out. Your application's own messages travel inside the session as values of a type you
choose.

The crate does no I/O and reads no clock. You feed it events, each carrying the current time,
and it returns the next session and a list of actions: messages to send, events to record, and
whether to disconnect. A transport for Unix sockets is in the sibling crate `session-uds`; any
other transport can drive the machine the same way. The only dependency is the runtime-free `clock` crate, which owns `Timestamp`.

## Stability

Before 1.0, a minor release (0.x to 0.x+1) may break the API or the meaning of the protocol's fields; a patch release
(0.x.y to 0.x.y+1) does not. From 1.0, breaking changes need a major release.

## Quick start

```rust
use std::sync::Arc;
use session::{
    Action, CompId, Config, Event, Heartbeat, Role, Session, Timeouts, Timestamp, step,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let role = Role::Initiator {
        target: CompId::new("server")?,
        heartbeat: Heartbeat::from_secs(30)?,
    };
    let config = Arc::new(Config::new(CompId::new("client")?, role, Timeouts::default())?);
    let now = Timestamp::from_unix_millis(1_700_000_000_000);
    let session = Session::new(config, now);

    // `String` stands for the application's message type.
    let (_session, actions) = step::<String>(&session, Event::Start { now });
    for action in actions {
        match action {
            Action::Send(msg) => println!("encode and write {msg:?}"),
            Action::Deliver(event) => println!("record {event:?}"),
            Action::Disconnect => println!("close the connection"),
        }
    }
    Ok(())
}
```

Keep calling `step` with `Event::Received` for each decoded message, `Event::Garbled` for each
frame you could not decode, `Event::Tick` a few times per second, `Event::Send` for your
application's messages, `Event::Close` to stop, and `Event::Disconnected` when the stream ends.

## How it works

```mermaid
flowchart TB
  subgraph initiator
    i1["Connected"] -- Start --> i2["LogonSent"] -- Logon --> i3["Active"]
    i3 -- Close --> i4["LogoutSent"] -- Logout --> i5["Closed"]
  end
  subgraph acceptor
    a1["Connected"] -- Logon --> a3["Active"]
    a3 -- Close --> a4["LogoutSent"] -- Logout --> a5["Closed"]
  end
  initiator ~~~ acceptor ~~~ any
  any["(any phase)"] -- "timeout, refusal, peer Logout, disconnect" --> closed["Closed"]
```

- **Logon.** The initiator sends Logon with its heartbeat interval; the acceptor answers with the
  same interval if the initiator is one of its configured peers and the interval lies in its
  configured range. Every Logon resets sequence numbers to 1. No completed Logon within the
  logon timeout ends the connection.
- **Liveness.** A Heartbeat goes out after one interval without sending. After 1.2 intervals of
  silence a TestRequest goes out; its answering Heartbeat must echo its id. After 2.4 intervals
  of silence the peer is considered dead.
- **Checks on every message.** The sequence number must be exactly the next one; SendingTime must
  be within the configured latency of our clock; SenderCompID must be the peer and TargetCompID
  must be us. Anything else ends the session: a Reject (when the message could be read) and a
  Logout go out, then the connection closes.
- **Logout.** Our Logout is answered by the peer's, then both sides close; the logout timeout
  bounds the wait. A peer's Logout is answered and the session closes.

Every phase change is reported first among a step's actions as `Delivered::StateChanged`, so
the phase can be rebuilt from the records. Every failure is reported with its reason:
`Refused` (what the peer sent and why we refused it), `Lost` (why the session ended without the
peer's Logout), `PeerRejected`, `PeerLoggedOut`, and `Ignored` for a local request that does not
apply in the current phase (an application message before Logon, for example).

## Configuration

| Option | Type | Default | Bounds |
|---|---|---|---|
| `Config::me` | `CompId` | required | 1 to 32 ASCII letters, digits, `-`, `_`, `.` |
| `Role::Initiator { target }` | `CompId` | required | as above; not `me` |
| `Role::Initiator { heartbeat }` | `Heartbeat` | required | whole seconds, 1 s to 3600 s |
| `Role::Acceptor { peers }` | `PeerSet` | required | at least one, no repeats, not `me` |
| `Role::Acceptor { heartbeats }` | `HeartbeatRange` | 1 s to 60 s | each end 1 s to 3600 s, min <= max |
| `Timeouts::with_logon` | `Duration` | 10 s | 1 s to 300 s |
| `Timeouts::with_logout` | `Duration` | 2 s | 100 ms to 60 s |
| `Timeouts::with_max_latency` | `Duration` | 120 s | 1 s to 3600 s |

Every constructor refuses a value outside its bounds with a `ConfigError` that names the option;
nothing is rounded or clamped.

## Limits

- Not a full FIX engine: no ResendRequest, SequenceReset, PossDupFlag or message store. A
  sequence gap or duplicate ends the session, and the next Logon starts again at 1. Use it over
  a reliable, ordered stream.
- Delivery is at most once per connection. Do not infer exactly-once delivery from it; your
  application owns durable facts and their recovery.
- One connection can number 2^64 - 1 messages each way. The message carrying the last number is
  handled, then the session ends with `Lost { reason: SequenceExhausted }`; a new Logon starts
  again at 1.
- The CompId is a protocol name, not an authenticated identity. Authenticate the peer in the
  transport.

## Panic policy

No `unwrap`, `expect`, `panic!`, indexing or unchecked arithmetic outside tests; the workspace
lints `unwrap_used`, `expect_used`, `panic`, `indexing_slicing` and `arithmetic_side_effects`
deny them (`clippy.toml` relaxes the first four in tests only). Decision code reads no clock: a
`disallowed-methods` ban on `SystemTime::now` and `Instant::now` holds everywhere except the
`clock` crate (and runtime deadlines in the transport). `step` does not panic on any input. `unsafe` is forbidden.

## Tests

`cargo test -p session` runs a matrix over every reachable (role, phase, event) cell with its
expected next phase and effects, the protocol's timing boundaries, identity, sequence and
SendingTime checks, test-request matching across id wrap-around, phase reconstruction from
reports, configuration bounds, and an hour-long simulation of two healthy ends (seed printed).
