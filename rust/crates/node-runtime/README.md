# node-runtime

The commit runner of a [`node`](../node/README.md). It takes one input, steps the node, appends
the turn to the [journal](../journal/README.md), and only then installs the new state and releases
the outputs. It holds no trading decisions. It needs no particular async runtime.

`Replay` reproduces recorded turns from genesis or a restored snapshot and checks outputs and
logical state. Automatic start-up recovery, shutdown and order dispatch are not built yet.

## What you supply

| Port | What it does |
|---|---|
| `node::Node` and `node::Engines` | your state and engines, with `node::Durable` implemented |
| `journal::Journal` | the store, whose only writer is this runner |
| `clock::Clock` | read once for each turn |
| `Arrivals` | your adapters, as external inputs and reported gaps |
| `Release` | which destination each output is owed to, and what to do with a committed turn |

## Driving it

```rust
use clock::Clock;
use journal::Journal;
use node::{Durable, Engines};
use node_runtime::{Arrivals, Release, RunError, Runner, Turned};

async fn drive<N, E, J, C, R>(
    mut runner: Runner<N, E, J, C, R>,
    mut arrivals: impl Arrivals,
) -> RunError
where
    N: Durable<CommandData: Sync>,
    E: Engines<N>,
    J: Journal,
    C: Clock,
    R: Release<N::CommandData>,
{
    loop {
        match runner.turn(&mut arrivals).await {
            // Wait for an arrival. With timers armed, also wake at your next deadline.
            Ok(Turned::Idle) => runner.wait(&mut arrivals).await,
            // Acknowledge the delivery to its source, if it has a `source_key`.
            Ok(Turned::Committed { .. } | Turned::AlreadyRecorded { .. }) => {}
            // The next call retries the same turn: back off here first.
            Err(RunError::NotCommitted(_)) => {}
            Err(error @ RunError::Stopped { .. }) => return error,
        }
    }
}
```

`node` must hold the state at the journal's committed end. A new node and an empty stream do.

## Order of work

1. A reported gap, then a lifecycle input given to `Runner::request`. Each has a reserved slot,
   so a full queue cannot keep them out. Gaps that wait together become one.
2. Otherwise a due timer or the oldest external input, as `Node::select` picks.

While an append is in flight the runner keeps taking arrivals, until its queue is full. What it
does not ask for waits in your adapter: do not acknowledge it. A source that cannot pause reports
a gap through `Arrivals::poll_gap`.

## Append outcomes

| The store says | The runner |
|---|---|
| committed, or retried | installs the state, then releases the turn |
| already recorded | installs and releases nothing, and reports the original turn |
| unavailable or full | keeps the input and retries the same turn on the next call |
| unknown | reads the turn's position: the same turn is installed once, and if none is there the next call retries it |
| anything else, other contents there, or a failed read | stops |

Retrying steps the same input, with the same identity and time, on the same committed state, so
your engines must give the same outputs for the same state and input.

## Configuration

`Config` has no defaults:

| Field | Meaning |
|---|---|
| `stream`, `manifest` | the journal stream and its manifest |
| `source` | the source tag of output records and of timer and lifecycle inputs |
| `limits` | the journal's `Limits`, with room for `Node::output_room` outputs |
| `ingress` | the most external inputs waiting for a turn |

All buffers, two of `limits.turn_bytes()` among them, are reserved by `Runner::try_new`.

## Replay

Build the same node and engines from the original immutable manifest. `Replay::try_new`
compares the recorded manifest with the manifest of that implementation, including its
configuration, strategy and build identity. A difference requires an explicit migration or
the original implementation; matching outputs alone cannot waive a version difference.
The caller is responsible for constructing the node and engines described by that manifest.

Decode committed turns with `node::decode_turn`, then pass them in order to `Replay::turn`.
Only each recorded input and its recorded time enter `Node::step`. The driver uses
`SimulatedClock`, never selects extra timer firings and has no journal writer or delivery port.
Every output record is compared field-for-field, including identity, order and source, followed
by the footer's disposition. Matching candidates are installed; a mismatch discards the
candidate and permanently stops that driver with the first differing position and category.

Call `compare_state` with the expected final snapshot to check the ending position and every
logical partition, including timers, holds, reservations, counters and retained executions.
The `Persist::Data` types must implement logical `PartialEq`; memory layout is not compared.

```rust
use clock::Timestamp;
use journal::{Manifest, Snapshot};
use node::{Durable, DurableTurn, Engines, Node, NodeData, SourceTag};
use node_runtime::Replay;

// This example uses unit manifest sections; applications use their own strict data types.
fn verify<N: Durable, E: Engines<N>>(
    node: Node<N>,
    engines: E,
    recorded: &Manifest<(), (), (), (), ()>,
    implementation: &Manifest<(), (), (), (), ()>,
    turns: &[DurableTurn<N::CommandData>],
    expected: &Snapshot<NodeData<N>>,
) -> Result<Node<N>, Box<dyn std::error::Error>>
where
    NodeData<N>: PartialEq,
{
    let mut replay = Replay::try_new(
        node, engines, recorded, implementation,
        SourceTag::new(0), // The original output source tag.
        Timestamp::from_unix_nanos(i64::MIN), // Genesis has no preceding turn.
    )?;
    for turn in turns {
        replay.turn(turn)?;
    }
    replay.compare_state(expected)?;
    Ok(replay.into_parts().0)
}
```

For snapshot replay, first decode a snapshot with `node::decode_snapshot`, verify that its
position is a committed boundary in the journal, and use `Node::restore`. Pass that boundary's
recorded input time as `last_now` to `Replay::try_new` and feed only its suffix. Historical
holds are preserved. Returning a node through `into_parts` does not authorise live delivery;
start-up holds and reconciliation still belong to lifecycle recovery.

`Replay::try_new` reserves output and snapshot storage. Turn replay and state comparison
allocate nothing if the supplied engines, `Durable::command_data`, partition persistence and
equality do not. JSON decoding and storage reads remain outside this allocation claim.
The tests use bounded fake engines and the in-memory journal to cover a market/order/fill,
duplicate/conflict, timer and hold/approval trace, snapshot suffixes, mismatches and interrupted
commit/delivery boundaries. They do not prove physical durability or production engine policy.
