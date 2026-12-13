# node-runtime

The commit runner of a [`node`](../node/README.md). It takes one input, steps the node, appends
the turn to the [journal](../journal/README.md), and only then installs the new state and releases
the outputs. It also restores a node, starts it halted and shuts it down. It holds no trading
decisions. It needs no particular async runtime.

`Replay` reproduces recorded turns from genesis or a restored snapshot and checks outputs and
logical state. Committed order commands are sent through a [guarded dispatch boundary](#dispatch).
It ships one orders port, [`ShadowOrders`](#shadow-running), which sends nothing; you supply the
port of a real venue. The guard of the production chain is
[`node::Production::dispatch_guard`](../node/README.md#dispatch-guard).

## What you supply

| Port | What it does |
|---|---|
| `node::Node` and `node::Engines` | your state and engines, with `node::Durable` implemented |
| `journal::Journal` and `journal::Snapshots` | the store, whose only writer is this runner |
| `clock::Clock` | read once for each turn |
| `Arrivals` | your adapters, as external inputs and reported gaps |
| `Release` | which destination each output is owed to, and what to do with a committed turn |
| `OrdersPort`, `node::DispatchGuard` and `journal::Deliveries` | only with [`Dispatcher`](#dispatch): your venue transport, the last check before a send, and delivery progress |
| `VenueQueries` | your read-only questions to the venue; see [Queries](#queries). The runner does not call it |
| `Inbound` and `inbox::InboxStore` | only with [`Bridge`](#inbox-admission): your transport, and a store that keeps receipts |

## Driving it

```rust
use clock::Clock;
use journal::Journal;
use node::{Durable, Engines};
use node_runtime::{Arrivals, Release, RunError, Runner, Turned};

async fn drive<N, E, J, C, R>(
    mut runner: Runner<N, E, J, C, R>,
    mut arrivals: impl Arrivals,
) -> Result<(), RunError>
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
            // Nothing is admitted until the clock catches up: back off here too.
            Err(RunError::ClockBehind { .. }) => {}
            // Only after `Runner::shutdown`, which your program calls instead of this loop.
            Ok(Turned::ShutDown) => return Ok(()),
            Err(error @ RunError::Stopped { .. }) => return Err(error),
        }
    }
}
```

`node` must hold the state at the journal's committed end. A new node and an empty stream do;
otherwise use `restore`.

## Inbox admission

`Bridge` admits one transport delivery at a time through the
[inbox](../inbox/README.md) receipt. The runner's journal must also implement
`inbox::InboxStore`, as `journal-postgres` does. While the bridge is attached, drive
all turns through it. In the loop above, choose one pair of calls.

- For broker deliveries alone, call `bridge.turn(&mut runner).await` and, on
  `Turned::Idle`, `bridge.wait(&mut runner).await`.
- To include local inputs, call `bridge.turn_with(&mut runner, &mut local).await`
  and, on `Turned::Idle`, `bridge.wait_with(&mut runner, &mut local).await`. Pass
  the same `Arrivals` each time so it keeps its rotation among local sources.

Ready local inputs and the held delivery take turns filling available ingress slots.
The bridge checks gaps independently even when ingress is full. A permanent end
on either side blocks sending for the life of the runner. The wait wakes for either
source, a gap or a send result. You can cancel it without losing an input. Wait
separately for the next timer deadline.

The bridge keeps the message, receipt and source key across retries and unrelated
local, timer and dispatch turns. The store commits the original bytes and receipt
with the translated input, disposition and outputs. Only the matching commit or
its recorded original earns a `Recorded` acknowledgement, including for
`NotApplied`. With `journal-postgres`, the held receipt covers only the input with
the delivery's source tag and key. Give a local input no source key: pass `None` to
`External::new`. The runner appends with `Journal::append`, which has no receipt for
any other keyed input, even one that shares the held key under a different tag, so
the journal refuses the turn and the runner stops with `Stop::Refused`. An input
that needs a receipt of its own has to arrive as a delivery. If shutdown leaves a delivery
unacknowledged, the transport must redeliver it.

For each delivery the bridge first looks up the receipt under its identity. The first row that
matches decides:

| A delivery that | The bridge |
|---|---|
| has a receipt with the same bytes | runs no turn for it and acknowledges `Recorded` with the original turn |
| was parked with these bytes and its fault is committed | acknowledges `Parked` |
| has a receipt with other bytes, decodable or not | stops the runner with `Stop::ReceiptConflict`, parks it and does not acknowledge it |
| has no receipt and reached `max_deliveries` failures, cannot be decoded, or is a timer or lifecycle input | parks it, commits `LifecycleInput::InputFault`, resolves the obligation, acknowledges `Parked` |
| is new | holds it for the append, and after the commit acknowledges `Recorded` with the turn, applied or not |

An `InputFault` turn asks controls for a node-wide halt with `Reason::Fault`
(`Code::DuplicateConflict` for a conflict, else `Code::InvalidInput`) and gives a critical
notice. A parked input is resolved only after that turn is committed. One left unresolved, by a
conflict or a crash, is committed by the next bridge on its first calls; a crash between the
commit and the resolution commits the fault again.

`Bridge::new(inbound, max_deliveries)` has no default limit. `Inbound::decode` maps the bytes to
an `Input`; for envelopes, start with `inbox::decode`, which also checks that the envelope names
the delivery's source. Give each delivery a `ReceiptRef` that no other delivery has used, also
after a restart.

`BridgeError::Store` and `BridgeError::Acknowledge` change no committed state. After the first,
back off and call again. After the second, the transport delivers again and the bridge
acknowledges then.

The bridge's own steps, from an admitted delivery to the input of the node's turn and from the
turn's result to the receipt and acknowledgement, allocate nothing, while store calls are outside
the turn and may allocate, as the `journal-postgres` store does for each delivery.

## Dispatch

Wrap your `Release` in `Dispatcher::try_new(inner, port, guard, orders, capacity)` to send order
commands. Every command output is then owed to the `orders` destination; `inner` must give that
destination to nothing else. After each turn, call `Runner::dispatch` until it answers `Idle` or
`Blocked`. `Runner::turn` and `Runner::wait` collect the port's results.

`dispatch` asks the `DispatchGuard` about the committed command record, the committed state, the
send time and the stop latch (`sending_blocked`), and calls `OrdersPort::send` with no turn in
between. The port takes a `Dispatch`, which only the runtime can make. The guard decides what
the latch holds back, so that a cancel can still go during a gap. Nothing is sent before `Start`
is committed, while a turn is unresolved, while the clock is behind, or once the runner is
stopping or stopped: `shutdown` leaves what is owed in the journal.

| What happens | The node's next input | The obligation, once that turn is applied |
|---|---|---|
| the guard answers `NeedsDisposition` | `LifecycleInput::DeliveryCheck` | suppressed |
| the port reports `Transport::NotSent` | `LifecycleInput::DeliveryFailed` with the command's ids and its code | suppressed |
| the port reports `Transport::Withheld` | `LifecycleInput::DeliveryCheck` with `Code::ShadowWithheld` | suppressed |
| the port reports `Transport::Called`, an unknown outcome included | `VenueFact::CommandDelivery` | acknowledged |
| a command is owed but not held: left by an earlier process, or beyond `capacity` | `LifecycleInput::DeliveryFailed` with the command's ids and `Code::DeliveryUnknown` | suppressed |

`Runner::request` refuses a `DeliveryCheck`, which states that nothing was sent. A `Release` of
your own must not hand one to the runner for a command that may have left.

A record is never sent twice. A retry is a new command that your engines commit, under the same
command and client order ids. If a result's turn is not applied, or the process ends before it is
settled, the command stays owed and a restored runner returns it as unknown.

`capacity` bounds the commands waiting to be sent and, separately, those waiting for a result.
Allow for a turn's commands at least. The port must not block in `send` and must report every
send, with `CommandOutcome::Unknown` after a time limit of its own.

### Shadow running

`ShadowOrders::try_new(capacity)` is an orders port that sends nothing, for running the whole node
on live data and a real account's reports while no order can leave it. It holds no transport. It
answers every placement with `Transport::Withheld`, a proof made only by this crate and only for
the one command it answers: the dispatcher takes it as withheld for the record it was made for and
as a command of unknown outcome (`delivery_unknown`) for any other. The runner returns a withheld
placement as a `DeliveryCheck` with the code `shadow_withheld`, so the production chain closes the
order as never sent, releases its reservation and raises no hold. Everything before the port runs
as with a real port, and a refusal or a hold by risk, controls or the guard is unchanged. Give
`ShadowOrders` the dispatcher's `capacity`.

The port keeps no record. The journal holds each command the node committed and, as the input of
a later turn, that it was withheld: that is what would have been sent. A cancel can reach the
port: a strategy, an operator or a kill's sweep can commit one while its placement still waits to
be sent. The placement is sent first and its withholding is applied, which closes the order; the
cancel is then answered `Transport::NotSent`, which changes nothing for an order that is already
resolved. A modify is answered the same way. The program chooses the port when it builds the
runner; nothing switches a running node between shadow and live.

A withheld placement raises no hold and halts no account; that is true of nothing else in a
shadow run. An account is halted in three cases:

- **A command owed at a restart.** A process that stops between a placement's commit and the turn
  of its withholding leaves the command owed. The next process returns it as `delivery_unknown`
  whatever its port, because a journal does not say which port wrote it: the outcome is unknown,
  the reservation is kept, the account is halted and the venue is asked.
- **More commands than `capacity`.** A command committed while the send queue is full is owed but
  not held, and returns the same way.
- **A journal with orders working at a venue.** One written with a real port can be continued with
  `ShadowOrders`, but then the cancels of those orders cannot leave: a cancel or a kill ends as an
  unknown outcome, the account is halted and the sweep is incomplete. Start a shadow run on a
  journal with no open orders.

The ids of a command the dispatcher does not hold are read back from the journal, by reading
turns forward to its record: after a restart that search starts at the first turn.

The dispatcher's own steps allocate nothing, if your port, guard, `inner` and the command
record's `Clone` do not. Reading a command back from the journal is the exception: it decodes
turns.

## Queries

When a command's outcome is unknown, or an order report is due, the engines record a
`node::Fact::VenueQuery`. `VenueQueries` is the port that asks it:

```rust,ignore
queries.ask(query);                              // a `node_runtime::Query` from a committed turn
// later, from your `Arrivals`:
if let Poll::Ready(part) = queries.poll_answer(context) { /* part.fact is an external input */ }
```

An implementation has a bounded number of questions outstanding at the venue,
`DEFAULT_QUERY_LIMIT` (8) unless configured. Further ones wait, with their ids, and `waiting()`
says how many. Every question ends in its answer or in a fault that names it; a fault never means
that the venue does not have the order. `QueryAdmission` keeps the bound and the queue for an
implementation of your own.

A query is read-only, so it may be asked while trading is halted and asked again after a
restart. Each part of an answer is a `QueryAnswer`:

| Field | Meaning |
|---|---|
| `query` | the question, with its command id or request id |
| `observed_at` | the observation cutoff: when the venue looked, not when the answer arrived |
| `fact` | a `node::VenueFact` for the node: `Order`, `Execution`, `CommandNotFound`, `ReconciliationRow` or `ReconciliationEnd` |

"Not found" alone does not make a resend safe; that needs a guarantee of the venue's.

## Lifecycle

**Restore.** Own the stream exclusively (your store's job), build the node and engines from the
manifest, and call `restore` with the same `Config` you give the runner. It refuses another
manifest, loads the latest snapshot (`RestoreFrom::LatestSnapshot`) or none
(`RestoreFrom::Genesis`), and replays the rest as `Replay` does, writing and delivering nothing.
Historical holds stay.

**Start.** A runner's first turn is always `Start`: the node asks controls for a node-wide halt
with `Reason::Startup`, whatever its history. No external input is taken before it is committed; a gap is
already heard. A `Start` or `Stop` committed as `NotApplied` has rolled back its hold, leaving the
kernel's fault halt: the runner stops with `Stop::LifecycleNotApplied`. Reconcile the fault before
restoring.
Your controls engine must make that hold one that does not expire, and release it only after
reconciliation and approval.

**Sending.** Check `Runner::sending_blocked` before you send anything that adds exposure. It is
true before `Start` is committed, from a reported gap until its `IngressGap` turn is committed,
while a turn is unresolved, once shutdown began or the runner stopped, and for the rest of the
runner's life once `Arrivals::source_ended` (or `Inbound::source_ended`) has said that a source
ended for good. `false` authorises nothing.

**Clock.** While the clock reads earlier than the last committed turn, `turn` returns
`RunError::ClockBehind` and admits nothing. Recorded times are never rewritten.

**Shutdown.** `Runner::shutdown(deadline, drain)` takes nothing more from your adapters (nor does `turn` or `wait` afterwards), finishes the pending
turn, records a waiting gap, commits `Stop` (the node asks controls for a halt with
`Reason::Shutdown`; the production chain places its start-up hold again), calls your `drain`
and stores a snapshot, all before `deadline`, a timer future of your runtime. Undelivered
obligations stay in the journal. If the deadline passes before `Stop` is committed, restoring
recovers it like a crash.

```rust
use std::future::Future;

use clock::Clock;
use journal::{Journal, Snapshots};
use node::{Durable, Engines, NodeData};
use node_runtime::{Release, Runner, ShutdownError, ShutdownReport};

async fn stop<N, E, J, C, R>(
    runner: &mut Runner<N, E, J, C, R>,
    deadline: impl Future<Output = ()>,
) -> Result<ShutdownReport, ShutdownError>
where
    N: Durable<CommandData: Sync>,
    NodeData<N>: Sync,
    E: Engines<N>,
    J: Journal + Snapshots,
    C: Clock,
    R: Release<N::CommandData>,
{
    // Deliver what is owed in the closure.
    runner.shutdown(deadline, async |_journal| {}).await
}
```

**Snapshots** are optional. `Runner::store_snapshot` stores the committed state between turns.

## Order of work

1. `Start`, once. Then a reported gap, then an input fault, delivery check or failure given to
   `Runner::request`. Each has a reserved slot, so a full queue cannot keep them out. Gaps that
   wait together become one. Then what a `Release` reports, such as the result of a send.
2. Otherwise a due timer or the oldest external input, as `Node::select` picks.

Work the engines have waiting in the committed state (`Engines::continuation`), such as the next
cancels of a kill's sweep or the next part of a report's comparison, is admitted by itself, with
no operator's action: after each turn and after a restore. It takes turns with timers and
external inputs. When the turn of such work is not applied, it is admitted again only after
another turn has been applied: until then the runner does not report itself ready for it.

While a live runner's append is in flight it keeps taking arrivals, until its queue is full. What it
does not ask for waits in your adapter: do not acknowledge it. A source that cannot pause reports
a gap through `Arrivals::poll_gap`. One that can deliver nothing any more also says so through
`Arrivals::source_ended`: no release lifts that, only a new runner over a new source.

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
    )?;
    for turn in turns {
        replay.turn(turn)?;
    }
    replay.compare_state(expected)?;
    Ok(replay.into_parts().0)
}
```

For snapshot replay, first decode a snapshot with `node::decode_snapshot`, verify that its
position is a committed boundary in the journal, and use `Node::restore`, then feed only its
suffix. Historical holds are preserved. Returning a node through `into_parts` does not
authorise live delivery; a `Runner` starts it halted.

`Replay::try_new` reserves output and snapshot storage. Turn replay and state comparison
allocate nothing if the supplied engines, `Durable::command_data`, partition persistence and
equality do not. JSON decoding and storage reads remain outside this allocation claim.
The tests use bounded fake engines and the in-memory journal to cover a market/order/fill,
duplicate/conflict, timer and hold/approval trace, snapshot suffixes, mismatches and interrupted
commit/delivery boundaries. They do not prove physical durability or production engine policy.
