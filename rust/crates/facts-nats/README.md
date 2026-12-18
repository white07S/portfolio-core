# facts-nats

A connector is a separate process that holds the broker's session. What the broker says comes
back to the node as [`contracts`](../contracts) envelopes on a message broker. This crate is the
node's end: [`node_runtime::Inbound`](../node-runtime/README.md#inbox-admission) over NATS
JetStream, so that the bridge admits each fact once, through the inbox.

It decides nothing about a fact. The bridge acknowledges after the journal has committed, parks
what cannot be applied, and stops on a reused identity.

## Use

```rust,no_run
use facts_nats::{FactsInbound, ReaderSettings};
use node_runtime::Bridge;

async fn bridge(reader: &ReaderSettings) -> Result<(), Box<dyn std::error::Error>> {
    let broker = reader.connect().await?;
    let settings = &reader.settings;
    // Your translation of a publisher's envelope into a node input: for a connector's order
    // events, `connector_client::order_event_input`; for approvals,
    // `approval_http::approval_input`. This one refuses everything.
    let inbound = FactsInbound::new(settings, broker, |_source, _envelope| {
        Err(inbox::PoisonReason::UnknownType)
    })?;
    let bridge = Bridge::new(inbound, settings.max_deliveries()?);
    // Drive your runner with `bridge.turn` and `bridge.wait`.
    # let _ = bridge;
    Ok(())
}
```

The translation is a function you give, because which publisher is which and what else the
program reads are yours. For a connector's order events this repository ships it:
[`connector_client::order_event_input`](../connector-client/README.md#order-events-as-facts)
(version 2 of those events names its venue, account and, for a fill, instrument, side and
currency, so it needs no table of orders; its `order.fee` becomes an accounting input, which the
book accepts only from a source bound to it for fees). Return a `PoisonReason` for what you cannot translate:
it is parked, never dropped.

## Publishers

The source of a delivery is the publisher whose `subject` its subject is, or lies below. Nothing
in the payload says who sent it, so **the broker must enforce the subjects**: give each publisher
its own account, permitted to publish on its own subject (`facts.connector` and
`facts.connector.>`) and nowhere else in the stream. An envelope's `source` must equal the
publisher's `name`.

A delivery on any other subject of the stream is parked under the source `unknown-publisher` and
the tag `facts.unknown_source_tag`. As any parked input, it commits a fault, which halts the
node.

## Delivery

| | |
|---|---|
| delivery id | the envelope's id, so an event published twice is admitted once; bytes that are not an envelope of that publisher get `stream:<sequence>:<stored time>` |
| receipt reference | the stream sequence and the time the broker stored the message |
| failed attempts | the broker's delivery count, less this one |
| order | the stream's: the consumer has one delivery outstanding, and an unacknowledged one returns before the next |

The delivery count also rises when a process ends before it acknowledges. A new delivery that
has returned `facts.max_deliveries` times for that reason is parked; one already in the journal
is acknowledged, whatever its count. Choose `facts.ack_wait` well above the time one turn takes
to commit.

When the connection drops or reading the consumer fails, the bridge is told of a gap for every
publisher, so that your engines reconcile.

A reading task that has ended (a panic, or its runtime shutting down) is told as such a gap too,
and is not started again. `Broker::has_ended` sets it apart from an interruption: until the node
has been started again with a new broker it receives no venue facts, and no place command leaves
it, whatever holds are released. Cancels are still sent. The block is state of the running
program, not a hold in the journal, so a restart with a working broker is not held by it. Leave
the gap's hold in place until then: nothing is heard from the venue.

## Broker setup

The stream must exist and hold the publishers' subjects. The durable consumer is created, or
updated, on connect: explicit acknowledgement, all messages from the start of the stream, no
subject filter, `max_ack_pending` 1 and unlimited `max_deliver`, so that the broker never gives a
delivery up before the bridge has parked it. A consumer of the same name with a deliver policy
that cannot change is refused. One node reads one consumer.

Addresses other than loopback need `tls://`, with a certificate the system's roots verify.
Servers that the broker advertises are not followed. The password or token is read once, from a
file only its owner can read. The crate logs nothing.

For users sharing a NATS account, give each user its own reply prefix. For instance,
set `facts.inbox_prefix` to `_INBOX.reader` for the reader below. The client adds the dot
and the rest of the reply subject. Set `approval.broker.inbox_prefix` and
`operator.broker.inbox_prefix` separately for the publishers. The client uses `_INBOX`
when a prefix is omitted. Like `urls` and `secret_file`, a supplied prefix belongs to the
stream manifest. Adding, changing or removing one requires a new stream.

[The test broker](tests/users.conf) grants the following subjects for stream `FACTS`,
durable consumer `node` and a publisher of approvals. Substitute your own names and
give each additional publisher its own subject and reply prefix.

| User | Publish on | Purpose |
|---|---|---|
| reader | `$JS.API.STREAM.INFO.FACTS` | Look up the stream |
| reader | `$JS.API.CONSUMER.CREATE.FACTS.node` | Create or update the durable consumer |
| reader | `$JS.API.CONSUMER.INFO.FACTS.node` | Check consumer state on reconnect |
| reader | `$JS.API.CONSUMER.MSG.NEXT.FACTS.node` | Pull a delivery |
| reader | `$JS.ACK.FACTS.node.>` | Acknowledge a delivery |
| publisher | `facts.approvals` | Publish an approval |

The reader subscribes only to `_INBOX.reader.>` and the publisher only to
`_INBOX.publisher.>`. These carry API responses, deliveries and confirmations.
The example's unrestricted `setup` user is only for provisioning and test messages.

## Tests

`cargo test -p facts-nats` runs the bridge against an in-process broker. Run
`just database-tests` at the repository root to exercise both servers. The restricted tests
skip when `FACTS_TEST_RESTRICTED_NATS_URL` is absent. To run only the unrestricted tests:

```sh
docker run -d --rm -p 127.0.0.1:54222:4222 nats:2 -js
FACTS_TEST_NATS_URL=nats://127.0.0.1:54222 cargo test -p facts-nats -- --ignored
```
