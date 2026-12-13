# outbox

A transactional outbox for Postgres and NATS JetStream. A service writes an event in the same
transaction as its state; a relay publishes committed events to the broker afterwards, so a crash
delays an event but never loses it or announces state that was rolled back. Events are the
envelopes of the `contracts` crate.

## Quick start

1. Copy `migrations/0001_outbox.sql` (also exported as `outbox::MIGRATION`) into your migrations.
2. Create a JetStream stream that captures the subjects your events use.
3. Write events in the transaction that changes your state:

```rust,ignore
let mut tx = pool.begin().await?;
// ... change your state on `tx` ...
outbox::insert(&mut tx, &envelope).await?;
tx.commit().await?;
```

4. Run the relay in a process of your own (any number may run; one publishes at a time):

```rust,ignore
let relay = outbox::Relay::new(pool, jetstream, outbox::RelayConfig::default(), |stuck| {
    eprintln!("event {} is stuck: {:?}", stuck.id, stuck.last_error);
})?;
relay.run(shutdown_signal).await?;
```

## How it works

```mermaid
flowchart LR
  service["service tx: state + outbox row"] -- commit --> relay["relay: read unsent (in order)<br/>publish, Nats-Msg-Id = event id<br/>wait for JetStream ack<br/>mark sent, commit"]
```

If the process dies after a publish but before the mark commits, the row is published again and
JetStream drops it as a duplicate, but only inside the stream's duplicate window (two minutes by
default). A republish after the window is stored again. Make the window longer than the longest
outage you accept, and have consumers deduplicate by event id: delivery is at least once.

A failed publish records the error and a retry time (exponential backoff, capped) and stops the
cycle, so later rows do not overtake it. After `max_attempts` failures the row is parked: it and
the rows behind it wait. Every unsent row older than `RelayConfig::budget`, parked or waiting
behind a parked one, calls your alert hook (at least once). `Relay::stall` asks the table at any
time whether the oldest unsent row is overdue or parked, for a health reading that survives a
restart. To resume a parked row after fixing
the cause, run as the relay's role:

```sql
SET LOCAL outbox.relay = 'on';
UPDATE outbox SET attempts = 0, next_attempt_at = now() WHERE id = '...';
```

`Relay::new` returns an error for an unusable config (zero batch size, attempts, timeout, poll
interval or budget, or `backoff_max` below `backoff_base`).

## Configuration

`RelayConfig` (all fields have defaults):

| field           | meaning                                                   | default |
|-----------------|-----------------------------------------------------------|---------|
| `batch_size`    | most rows published per cycle                             | 100     |
| `ack_timeout`   | wait for one acknowledgement                              | 5 s     |
| `backoff_base`  | wait before the first retry, doubled after each failure   | 500 ms  |
| `backoff_max`   | longest wait between retries                              | 30 s    |
| `max_attempts`  | failures before a row is parked                           | 20      |
| `budget`        | time unsent before the alert hook is called               | 300 s   |
| `poll_interval` | sleep when nothing was sent                               | 500 ms  |

## Ordering

Rows are published in insertion order. Transactions that overlap may commit in the opposite order
of their insertion, and the relay can then publish them swapped. Events of one transaction, or of
transactions that do not overlap, keep their order.

## PgBouncer

The crate uses transaction-scoped settings and locks only, no `LISTEN`, and unnamed statements,
so it works in transaction pooling mode. Also set `statement_cache_capacity(0)` on your pool's
connect options.

## Operating

- A row the broker keeps refusing (for example, no stream captures its subject) holds back the
  rows behind it; the alert hook is the signal. Fix the stream, or delete the row as the relay's
  role (see the end of the migration for how).
- Sent rows are kept; prune them with the `DELETE` shown in the migration.
- Select the schema with `ALTER ROLE .. SET search_path`, not a session `SET`, behind PgBouncer.

## Row-level security

Any role may insert; rows can be read, updated or deleted only by a transaction that has set
`outbox.relay` to `on` (the relay does). This stops accidents, not a role that may run `SET`:
grant service roles `INSERT` only. Row-level security does not apply to superusers or to the table
owner unless forced; the migration forces it.

## Tests

The integration tests need a Postgres and a nats-server with JetStream, so they are ignored by
default; the header of `tests/outbox.rs` shows how to start both and run them.
