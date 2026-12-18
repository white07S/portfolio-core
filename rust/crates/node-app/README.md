# node-app

Validate a node configuration, prepare the PostgreSQL schema, run a node on Tokio and read a
stopped node's journal offline.
A node is [data-only](#run-a-data-only-node) or runs the
[full profile in shadow](#run-the-full-profile-in-shadow), where its strategies run and no order
command is sent. It can also [publish its data facts](#data-publication) to NATS JetStream.
There is no order transport.

## Configuration

Start with [minimal.json](examples/minimal.json) for a data-only run.
Use [full.json](examples/full.json) to validate a full configuration.
The [node settings](config-schema.json) cover `node` and optional `publication`. The
[configuration reference](../../../README.md#configuration) links the engine and adapter
schemas. Use the individual connector sections. The standalone connector schema groups
them with a required orders client.

- **Data only** uses an empty registration list and shadow delivery. Keep all six engines,
  at least one book, the mandatory controls, the session, current projections and the full
  audit log enabled. Each instrument has a daily bar stream with positive history and a
  pricing reference. The last calendar version supplies the active schedules. An optional
  `closes` stream has its own source and cannot supply prices for orders.
- **Full** adds registrations, `node.query_source`, `orders_client`, `facts`, `approval`
  and `operator` together. Bind one venue, up to 16 books and three publishers, one per
  signed endpoint and one for the connector. Authorize the connector for fees on each
  book. Add movements, adoptions and classifications independently with matching book
  authorizations. Shadow requires read-only access. Only the combination of `send` and
  `read_write` describes a sending configuration, which no start method takes. Validation
  grants no trading permission.
- Either profile can omit `publication` to keep data local. Use `notify` for the HTTP
  destination. Omission reserves the destination for a caller-supplied poster at startup.

```rust,no_run
let config = node_app::Config::load("node.json")?;
for registration in config.registrations() {
    println!("{} {}", registration.tag, registration.implementation);
}
# Ok::<(), node_app::ConfigError>(())
```

For a document assembled in memory, call `Config::from_document(&bytes)`. Both entry points
decode the original JSON bytes, reject unknown and duplicate keys and return registrations in
ascending tag order. Resolve relative paths from the process working directory, including
when the document lives elsewhere. Errors identify the setting without printing its value.

### Preparing the examples

Set `JOURNAL_URL` to the writer connection string. Put the current projector and audit
connection strings and the connector token in `secrets/current`, `secrets/audit` and
`secrets/connector`. Database and publication credentials accept either an environment
reference such as `{"env":"JOURNAL_URL"}` or a file reference such as
`{"file":"secrets/current"}`. Adapter fields ending in `_file` always take paths.
Use nonempty files with owner-only permissions, for example mode 0600.

The full example also needs `RELAY_URL`, the broker secrets in `secrets/facts`,
`secrets/approval`, `secrets/operator` and `secrets/relay`, and distinct base64 Ed25519
public keys in `secrets/approval.pub` and `secrets/operator.pub`. Only the owner may
write the public keys. Copy [adoptions.csv](examples/adoptions.csv) to the working directory.
Validation reads the secret references without retaining resolved secrets. Of the accounting
files it reads only the [adoptions](#how-the-books-open). It does not check remote credentials
or contact a service.

### How the books open

Each book starts with no position and with the balances of its
`portfolio.books[].opening_cash`. They are starting balances, taken once when the stream is
created. They are not deposits. State a zero balance for a currency the book will need later.
Loading refuses a repeated book, an amount that is not an exact decimal, more currencies than
the book's limits hold, and a currency code stated with two scales anywhere among the opening
cash, the instrument definitions and the risk policies' value caps.

With `adoptions`, a full configuration also says which positions the account already holds.
Loading it reads the [adoptions file](../accounting-file/README.md#adoptions) whole, once,
against a book as it opens and the instruments the data streams select. A file it cannot take
is `ConfigError::Adoptions`, with the fault and, where one line is at fault, its number.
Nothing of a row is shown. An owner must be a registered strategy that trades the row's
instrument on the book's account.

Use the optional `opened_at` column to give each lot an RFC 3339 opening time with an
offset, exact to nanoseconds. An empty cell or absent column means unknown.

The manifest's `adoptions_sha256` hashes the compact JSON array of journal adoption inputs
in file order. Each lot includes its opening instant as Unix nanoseconds or `null`.
Adding an empty column leaves the digest unchanged. Adding or changing an instant requires
a new stream. Even an unchanged file with lots gives a different digest from v0.7.0, which omitted
this field. Keep that binary for its stream and start a new one here.

**Keep the file with the configuration** to reopen the stream or
[read it offline](#read-a-stopped-nodes-journal). Changing any lot, the order of the rows
or an opening balance requires a new stream.

The node opens the books in this order:

1. It commits `Start`, which places the start-up hold.
2. It admits the adoptions under `adoptions.source_tag`, in the file's order. The rows of one
   holding are one adoption of up to seven lots, and a larger holding is several. An adoption
   takes one turn.
3. Once the books hold every adoption, it goes on to its other inputs.

During the opening, and after it has stopped, the node takes no delivery and no other arrival
from outside, so nothing from outside can release the hold. A timer that falls due and an
engine's own continuation can still take a turn.

An adoption must be applied, or be an identical duplicate of an earlier turn. A conflict, any
other refusal and a failed turn stop the opening: the rest of the file is not admitted, and the
node stays held. `Status::opening_stopped` then has the code of the reason, without a lot or an
account. The journal has the refused adoption and those applied before it. A restart sends the
same adoptions and stops the same way while the cause remains. A wrong adoption is not
corrected in its stream: open a new one.

A process that ends during the opening leaves the stream still opening. The next start sends the
adoptions again from the first: those already applied are duplicates and the rest are applied
once. So does any later start, until the **first release of the start-up hold**, which closes
the opening for good. No start after it admits anything of the file, although every restart
places a new start-up hold. An adoption that arrives after that release is refused as
`adoption_outside_opening` and changes nothing.

Reconcile the adopted quantities against the venue's reports before you release the hold.
**Verifying the costs of the adopted lots is yours**: no report of the venue checks them.

### Following movements and classifications

With `movements` or `classifications`, a node of the full profile reads that
[file](../accounting-file/README.md) every `poll_interval` on the clock the node runs on.

The rows join the node's local arrivals once the books hold every adoption, never before; a
stream without `adoptions` takes them after `Start`. Each row is one accounting input under its
file's `source_tag`, for the book in the file's settings and only for the kinds that book binds
the tag to. The journal records each admitted input and what the books made of it: the movement,
the conversion, a refusal or a hold. A conversion changes both currencies in one turn or neither.
What a later report differs from the books in is journalled with the report.

- **A movement that is not yet effective** stays with the reader and is admitted when the node's
  clock reaches its `effective_at`.
- **A classification** is evidence that an execution the node does not know is excluded, or was
  adopted before. It books nothing and excuses no difference in cash or in a position: a report
  with either does not agree with the books. It speaks to the books' comparison only. Execution
  compares the same report with its orders, so a listed execution of an order it does not know
  still makes that comparison differ, classified or not, and the start-up hold is not released on
  that report.
- **What only the reader refuses**, a file or a row, is not journalled.
  `Status::last_movements_fault` and `Status::last_classifications_fault` hold each reader's
  latest fault: its source tag, its code and, where one line is at fault, that line's number.
  Nothing of a row's content is in it, and a later good read does not clear it.
- **A reader that has ended** shows the fault `TaskEnded`, sets `Status::source_ended`, which
  withdraws readiness, and delivers no later row. It stays down until the node is started again.
  The node goes on with its other inputs.
- **After a restart** the readers start again from their files and send every row again. The
  restored book decides: the same row is refused as `duplicate` and changes nothing, and other
  content under a used id is refused as `conflict`, with its evidence id, and halts the account.
  While the node runs, the reader itself refuses a row that it has sent and that is still in the
  file when it comes back with other content, as `Conflict` in the status. It does not refuse a
  changed row that it has not sent yet, such as a movement that is not yet effective: that one is
  taken in its new form. Nor does it refuse an id that left the file and returns: it is sent
  again, and the book decides.

A wrong row that the books have taken is not undone by editing or removing it. **These two files
are no general correction input**, and the node imports no statement.

### Manifest and production chain

Loading checks the encoded manifest against `node.manifest_bytes`. The manifest records the
profile, build, engine settings, instrument revisions, calendars, opening balances, the
[digest of the adoptions](#how-the-books-open), stream counters and adapter bindings. It keeps secret references from adapter settings without
resolving them into the manifest. Changing a registration, calendar or publication destination
changes the manifest and requires a new stream.

The builder matches each implementation to its registration by tag, name, version
and state schema version, in ascending tag order. It builds all six engines with the production
subscriptions and the reserved audit source. The node admits bars and reports missed
deadlines even while the startup and audit holds are in force.

### Data publication

Add `publication` to send data facts to a JetStream stream. Without it they stay in the
journal and the outbox stays empty.

```json
"publication": {
  "relay": {"env": "RELAY_URL"},
  "urls": ["nats://127.0.0.1:4222"],
  "publisher": "example-node",
  "subject": "data.example"
}
```

`relay` refers to the PostgreSQL URL of the relay role, on the schema the writer uses.
`credential` refers to a broker token, required when a URL is not loopback, where TLS is
required too. Create the stream before starting the node, for example with the NATS CLI
`nats stream add NODE_DATA --subjects data.example --dupe-window 1h --defaults`, and
[migrate](#migrations) with a relay role.

Every start method checks this before it opens the journal:

- the writer can insert into the outbox, and the relay can read and update the same table;
- the relay reaches the writer's database on the same running server, which it shows by seeing
  an advisory lock of the writer's session, so another server or a copy is refused;
- the broker accepts the connection and a stream captures `publication.subject`.

A failed check fails startup. The node never runs local-only instead.

With inbound publishers (`facts`), the destination stream must also take no inbound message, and
startup is refused when more streams take one inbound publisher's subjects than the server names
in one answer. Both apply only with inbound publishers, which the full profile has.

The writer stores one [`node.data` version 1](../contracts/README.md) event per admitted
observation, refusal, quality change or recovery. For example, a recovery that admits a
baseline and clears a missed bar already on record writes two events in record order. The
envelope names `publication.publisher`, uses `publication.subject` and records processing time in Unix
milliseconds. The turn, committed end, any inbox receipt, delivery obligations and outbox
rows share one PostgreSQL transaction. A mapping error rolls it all back. Enabling,
disabling or rerouting publication requires a new stream, and nothing is backfilled.

After `Start`, an [`outbox::Relay`](../outbox/README.md) sends the rows, also those an
earlier run left unsent.

**What a reader may rely on:**

- For one stream the events arrive in journal order. Positions can skip, because only
  selected outputs are sent. There is no order across streams.
- A quality change or a refusal carries no price. Read the admission to get the bar.
- Delivery is **at least once**. The envelope id and `Nats-Msg-Id` are both
  `journal_postgres::event_id(stream, seq)`: 32 hex digits, a hyphen and the journal
  position. A lost reply or a crash before a row is marked sent can repeat events.
  **Deduplicate by id in the transaction that applies each effect**, also beyond the
  broker's duplicate window.

**When the broker is away** the writer keeps committing. The relay retries the oldest
unsent row with capped backoff. After 20 failures the row is parked: it and every row
behind it wait. `Status::publication_stall` is `Overdue` once the oldest unsent row is
300 seconds old and `Parked` once its attempts are used up. It carries no broker error
text, does not affect readiness and places no hold. To resume a parked row, repair the
destination and reset it as the relay role or an operator with the same rights:

```sql
BEGIN;
SET LOCAL outbox.relay = 'on';
UPDATE outbox SET attempts = 0, next_attempt_at = now() WHERE sent_at IS NULL AND attempts >= 20;
COMMIT;
```

A restart alone keeps the attempts. The broker's error for a row is in
`outbox.last_error`. A relay that ends, for example because it cannot read the outbox,
ends the run with `Error::Publication`.

### Replay revision

A stream holds inputs and the results one library gave for them. `node-app` writes its
**replay revision** into the manifest when a stream is first opened. It is compiled into
the library. No setting or caller can supply or change it. The revision rises whenever
the same manifest and input can change state, output bytes, order, disposition or
delivery selection, or an old snapshot would no longer mean the same. The
[replay fixture](tests/fixtures/replay/README.md) checks this.

The current revision is **4**. Start a new stream even when no strategy records decisions.
For rollback, use the earlier binary with its matching stream and configuration. It cannot
read a revision 4 stream.

Startup and [`Config::open_reader`](#read-a-stopped-nodes-journal) refuse a stream with
no revision, an older one or a newer one, before loading a snapshot or replaying a turn.
Every stream written by v0.4 and v0.5 has none. Startup returns
`RunnerError::ManifestMismatch` and the reader `ReaderError::ManifestMismatch`. A changed
setting that is part of the manifest gives the same errors.

Both compare the stored manifest byte for byte immediately before they take the stream's
writer lock. A mismatch is refused without taking the lock, so a process holding the stream
goes on undisturbed. A manifest is written once, when the stream is created, and nothing
rewrites it, so the comparison needs no lock. The refused stream keeps its committed end, snapshot and
pending deliveries. Nothing adds a revision to it.

To read or finish such a stream, keep the program that wrote it and its configuration.
To upgrade, start a new stream as the
[new stream procedure](../../../docs/design/node-library.md#release-plan) describes.

## Migrations

Stop the node, both projectors and any relay. For a new installation use an empty, dedicated
schema. For an upgrade use the existing schema and take a backup before migrating.
Set the owner's PostgreSQL URL in an environment variable such as `OWNER_URL` and put
the schema first on the connection's search path, for example with the URL query
`?options[search_path]=node_data`. Use the same schema for the runtime connections.

The migration checks that the current role owns the schema and that no other role
or `PUBLIC` has a direct `CREATE` grant on it. It does not check membership in the
migration role. Members who inherit its privileges or can use `SET ROLE` can also
create objects in the schema. Grant membership only to trusted users.

From the Rust workspace, pass the **name** of the variable followed by the writer,
current projector and audit role names. Append the relay role only for publication.

```sh
cargo run --locked -p node-app --bin node-migrate -- OWNER_URL node_writer node_current node_audit
```

An application with an idle owner connection can call the same operation directly.
Neither path loads a node configuration or connects to a broker.

```rust,no_run
use node_app::{MigrationError, Roles, migrate};

async fn prepare(owner: &mut sqlx::PgConnection) -> Result<(), MigrationError> {
    let roles = Roles {
        writer: "node_writer",
        current: "node_current",
        audit: "node_audit",
        relay: None,
    };
    migrate(owner, &roles).await
}
```

Create distinct, dedicated runtime roles first. Use ordinary roles without other role
memberships, `CREATEROLE`, `SUPERUSER` or `BYPASSRLS`. Each run replaces schema `USAGE`
and table, column and sequence grants in this dedicated schema. An omitted relay
loses schema access and its outbox grants. Even a role with only a column grant
loses that grant if omitted.

The writer uses the inbox and journal. Both projectors read the journal.
Only the current projector updates current rows and cursors. It gets `SELECT` and `INSERT`
on `projection_strategy_record` to read and append strategy decisions. The audit role
appends entries and can update heads. Rebuilds require maintenance access. Supplying a
relay enables writer inserts and relay reads and updates on the outbox.

The migration takes a transaction-scoped schema lock and commits the shipped SQL, step
checksums, forced row security and grants together. Rerun after a lost connection to
check the outcome. It refuses unknown history, unexplained tables or mismatched journal
and projection versions. It cannot adopt an existing installation without its history.
If installation and rollback both fail, the migration returns the installation error.

Startup requires projection schema version 4. To upgrade from version 3, run the new
`node-migrate` as above with the same roles, then restart with the new binaries. The
migration clears current cursors so the projector fills in decisions from the journal.
Check `Status::projection_lag` before relying on the history. The audit chain and its
cursor are unchanged. To roll back before accepting new writes, restore the pre-upgrade
backup with its migration history and use the prior binaries. After new commits, preserve
the journal and fix forward.

## Run a data-only node

The [data-only guide](../../../docs/guides/data-only.md) runs
`cargo run -p node-app --example data_only` with PostgreSQL and local fakes. It shows
how a missing bar and an unacknowledged notice survive a restart on the same stream.

Run [migrations](#migrations) first. Use an empty list of `Implementation<NoStrategy>`.
Supply exactly one notice destination. Use `start` with the document's `notify` section,
or omit that section and call `start_with_poster(config, vec![], poster)` with a
[`NoticePoster`](#notice-delivery). A missing or double binding fails before the journal opens.

```rust,no_run
async fn run(stop: impl Future<Output = ()>) -> Result<(), node_app::Error> {
    let config = node_app::Config::load("node.json")?;
    let running = node_app::start(config, vec![]).await?;
    let status = running.status();
    assert!(!status.borrow().ready());
    running.run_until(stop).await
}
```

## Run the full profile in shadow

`start_full` starts a node of the full profile with your strategies, and
`start_full_with_poster` does the same with your own [`NoticePoster`](#notice-delivery). The
notice destination binds as for a data-only node. Supply one `Implementation` for each
registration, in ascending tag order, with the registration's tag, name, version and state
schema version. An enum can hold strategies of several kinds. Run [migrations](#migrations)
first.

```rust,no_run
use node_app::{Config, Implementation};
use strategy_engine::Strategy;

async fn run<S: Strategy>(strategy: S, stop: impl Future<Output = ()>) -> Result<(), node_app::Error> {
    let config = Config::load("node.json")?;
    let implementation = Implementation {
        tag: 1,
        implementation: "mean-reversion".into(),
        version: 1,
        state_schema_version: 1,
        strategy,
    };
    let running = node_app::start_full(config, vec![implementation]).await?;
    running.run_until(stop).await
}
```

Set `node.orders` to `shadow` and `orders_client.access` to `read_only`. A node also needs
PostgreSQL, JetStream, the connector's data, read and liveness links and the two
[signed endpoints](#signed-endpoints).

**An order clears only in a listed phase.** Give each schedule of the last entry of
`node.calendars` its execution `phases`: the `occurrence` and `phase` (`continuous` or
`closing_auction`) that a strategy's order names, with the schedule's `id` as its session, the
`execution` and `entry` times and the `cut_off`. See the
[all-options manifest](../../../docs/guides/example-manifest.json) and the
[calendar's rules](../timers/README.md). Without a phase every order is refused.

**What shadow does.** The production chain runs as it would for a sending node: bars reach the
strategies, the operator releases holds, approvals are asked for and given, risk reserves, the
venue is asked over the read path, and the journal records facts, refusals, evidence, notices
and committed commands. A place that clears is committed as a command. A later turn returns it
as `DeliveryCheck` with `shadow_withheld`: execution closes the order as never sent and risk
frees its reservation.

**What shadow does not do.** It sends no order command: the node has no command transport, and
no setting or call turns sending on. A place is withheld, and a cancel returns `NotSent`, which
the journal records as an unknown outcome of the cancel. So the venue knows none of the node's
orders, and they fill nothing and move no position. Sending is a later slice.

A process that ends between a place's commit and its withholding restarts with the command
still owed. It returns as unknown, because the node cannot tell from the record that nothing
was sent: the node [asks the venue](#after-a-restart) about it, and the order stays open with its
reservation until an answer settles it.

**Each registration has one account.** A strategy's position is attributed to the strategy and
the instrument, not to an account, so a strategy of two accounts could reduce on one against
lots held on the other. Startup refuses it. Registrations of one account each may share a node.

**A risk rule binds the scope it is written for.** A long-only rule of the node counts the
node's whole position in an instrument, so with several accounts on a node it does not keep one
account from selling what only another account holds. Give each account, or each strategy, its
own rule.

**Startup refuses**, naming the setting, before it opens the journal: a configuration without
registrations (`strategy.registrations`), an implementation that is missing or does not match
its registration (`strategy.registrations`), a registration of several accounts
(`strategy.registrations.accounts`) and `send` (`strategy.registrations/node.orders`).
Loading the configuration already refuses write access in shadow, more than one venue, more
than 16 books, contracts that do not match and missing baseline risk policies.

A stream of the full profile is a new stream: a data-only stream cannot be continued with
strategies.

## Restore and run turns

The runner opens the ordinary PostgreSQL journal on one dedicated writer
connection. It checks the manifest, restores the latest valid snapshot and replays the
remaining turns without delivering them. A changed manifest, including another
[replay revision](#replay-revision), requires a new stream. A lost
writer session or a stopped runner requires a fresh restore.

The runner commits `Start` before taking external inputs. It polls local sources in rotation
and checks gaps and permanent source loss even when the ingress queue is full. When idle,
it waits for input, a dispatch result or the next committed timer deadline. The production
guard checks commands and `ShadowOrders` has no transport. A watch channel carries the
latest committed position so a slow reader cannot block the writer.

## Readiness and shutdown

Every start method returns after restore, the initial audit check and adapter assembly.
Drive `run_until` while watching the Tokio watch receiver. It carries the latest status,
so copy the fields you need and drop the borrow before awaiting. Readiness requires an
applied start, connected session and healthy audit readings from this run. Losing either
reading, a broken chain, a permanent source failure or shutdown withdraws readiness.
A node that has just become ready still holds the startup halt.

`Status::retry` and `Status::inbox_retry` withdraw readiness on the first failed attempt. For `NotCommitted`,
inspect the store error and check writer grants, availability or capacity. For
`ClockBehind`, compare the reported clock and journal times. The runner keeps retrying
the retained turn and clears the indication on progress. Projection lag, the first
broken audit position, the latest input fault, the latest fault of
[each accounting file](#following-movements-and-classifications) and the latest post error are
separate fields. A failed projector, verifier, relay or posting task ends the run with an error.

Resolve the shutdown future to stop admission and dispatch. The runner finishes any
pending turn, records a waiting gap, commits `Stop`, drains notices and saves a snapshot
within one `node.shutdown_secs` budget. A deadline or snapshot failure returns an error.
The relay finishes its current cycle within the same budget. Otherwise its marks stay
uncommitted and the next run sends those rows again.
After cancellation, timeout or writer loss, start again with the same manifest to recover.
Unacknowledged notices remain pending.

## Read a stopped node's journal

Stop the node before inspecting its committed inputs and outputs. Pass a dedicated
`sqlx::PgConnection` to `Config::open_reader` with the node's schema first on the
search path. The role needs schema `USAGE` and `SELECT` on `journal_schema`,
`journal_stream` and `journal_turn`. Use a session that stays on the same PostgreSQL
connection across transactions.

The reader uses the validated configuration's exact manifest and journal limits.
It works for every profile, including a sending one, which no start method takes. Loading a configuration
still checks its secret references and reads the [adoptions file](#how-the-books-open), so a
missing or refused file is the same `ConfigError` as for the node, and a changed one is
`ReaderError::ManifestMismatch`. Opening the reader resolves no secrets, creates no stream
and writes nothing.

```rust,no_run
async fn inspect(config: &node_app::Config, connection: sqlx::PgConnection)
    -> Result<(), node_app::ReaderError>
{
    let mut reader = config.open_reader(connection).await?;
    while let Some(page) = reader.next_page().await? {
        for turn in page {
            println!("{:?} at {:?}", turn.input().payload(), turn.footer().end);
            for output in turn.outputs() {
                if let node::OutputData::StrategyRecord(record) = output.payload() {
                    println!("{:?} at {:?} decided {:?}", record.strategy, output.now(), record.decision);
                }
            }
        }
    }
    reader.close().await
}
```

Each page contains whole `node::DurableTurn<node::CommandData>` values decoded
as for replay, in order from the first turn through the committed end. The
[PostgreSQL reader](../journal-postgres/README.md#inspect-an-existing-stream-offline)
keeps the writer lock even after `next_page` returns `None`. Close or drop it before
restarting the node.

Match `ReaderError::NoSuchStream` for an absent stream and `WriterBusy` when another
reader or writer holds the lock. `ManifestMismatch` means the stream's stored manifest
differs from the configuration's manifest, including its
[replay revision](#replay-revision). `Decode` reports a turn that fails decoding
and `ReaderError::Store` covers any other journal or connection failure.
A failed page leaves the cursor unchanged.

## Venue facts and signed messages

A node of the full profile admits deliveries from the three publishers in `facts`, one at a
time, through [`node_runtime::Bridge`](../node-runtime/README.md#inbox-admission).

The broker is the [JetStream consumer](../facts-nats/README.md) of the `facts` settings.
`facts.secret_file` is held to the same rules as the other secret files. A broker that cannot
be connected is an error that names `facts.urls`, `facts.stream` or `facts.consumer`, never a
run without the inbound.

If the broker limits subscriptions to each user's own replies, set `facts.inbox_prefix`,
`approval.broker.inbox_prefix` and `operator.broker.inbox_prefix` independently. For a grant of
`_INBOX.reader.>`, use `_INBOX.reader`. Use nonempty dot-separated tokens without whitespace,
control characters, `*` or `>`. Omission leaves that connection on the client's `_INBOX`
prefix. See [Broker setup](../facts-nats/README.md#broker-setup) for the grants.

Like `urls` and `secret_file`, each supplied prefix is part of the stream manifest, even
an explicit `_INBOX`. Keep the original settings to resume or read an existing stream.
Adding, removing or changing a prefix requires a new stream. With the old stream ID,
startup returns `RunnerError::ManifestMismatch` and the offline reader returns
`ReaderError::ManifestMismatch`.

The publisher is the one whose subject tree the delivery arrived on, and the envelope's
`source` must be its name. Its `source_tag` then chooses what is admitted:

| Publisher | Admitted |
|---|---|
| The connector (the one neither signed endpoint names) | Version 2 order events and `order.fee` for a configured book's venue and account. A fill's instrument must be one a data stream names, and its currency the one that instrument's selected revision settles in. A fee's currency is one an instrument settles in or one of a book's opening cash. |
| The approval endpoint | Approval decisions |
| The operator endpoint | Operator commands |

Fees are taken from the connector alone, the source every book authorizes for them. Everything
else is parked, with one of these reasons in `inbox_poison.reason`:

| Reason | What was delivered |
|---|---|
| `undecodable` | Bytes that are no envelope, a subject no publisher has, or a `source` that is not the name of the subject's publisher. A fill of an instrument no data stream names, or in another currency than it settles in. A fee in a currency that no instrument settles in and no opening cash holds. Any other value the node cannot read. |
| `unknown_type` | An event type the node does not know, or one its publisher may not send, session and login events among them. An order event or fee for a venue and account that no book configures. |
| `unknown_version` | A version of the envelope's event that the node does not support. |
| `max_deliveries` | A delivery the node still has not recorded after `facts.max_deliveries` deliveries. |
| `conflicting_duplicate` | A recorded delivery id with other bytes. |

The node commits an input fault with its halt and notice before it resolves the parked
delivery and acknowledges it. A `conflicting_duplicate` instead ends the run with
`RunnerError` naming `ReceiptConflict`. It is parked unacknowledged and the next start commits
its fault. Parking that a process left unresolved is recovered at the next start.

A lost broker link is a journalled gap for each publisher. A reader that has ended for good
sets `Status::source_ended`, and no order is placed until the node is started again. A failed
inbox store backs off and retries, and shows as `Status::inbox_retry`.

A failed acknowledgement leaves the committed turn in place: the broker delivers again and the
node acknowledges without applying it twice. The node itself does not wait after the failure.
The attempts are spaced by the consumer's redelivery delay, `facts.ack_wait`, and with one
delivery outstanding nothing else arrives before it.

### Broker permissions

The node takes the publisher of a delivery from its subject alone, so the broker decides who
can speak as the connector, the approval endpoint or the operator endpoint. As its operator,
make the broker enforce that:

- each publisher's account can publish on its own `subject` and the subjects below it, and
  **no other account can**, the node's and the other publishers' included;
- nothing else writes to those subjects, such as a subject mapping or a republish;
- only the node's account can pull from and acknowledge on `facts.consumer`, or change that
  consumer and `facts.stream`. Another client could acknowledge deliveries the node never saw.

**The node checks no broker permission**: it cannot see what other accounts may do, and a
successful connection says nothing about it. What it does check:

- the configuration is refused when publisher names repeat or one publisher's subject
  contains another's;
- it has four broker accounts: `facts`, `approval.broker`, `operator.broker` and
  `publication.credential`. It is refused when two of them have the same secret, compared by
  content, so a copy of a file or a variable that holds the same value counts, or the same user
  name. It cannot tell that two different secrets or user names open one account at the broker,
  nor see a secret that is changed after the configuration was loaded;
- a delivery's `source` must be the name of its subject's publisher. This catches a
  misdirected message, not an account that may publish on another's subject;
- with `publication`, startup refuses a destination stream that takes a publisher's subject.

## Signed endpoints

A node of the full profile serves [`approval-http`](../approval-http/README.md) at
`POST /approvals` on `approval.listen` and [`operator-http`](../operator-http/README.md) at
`POST /commands` on `operator.listen`, both on loopback and in plain HTTP.

- Each endpoint publishes with a connection and broker account of its own, from its `broker`
  settings. Its `secret_file` is held to the same rules as the other secret files. A broker
  that cannot be connected fails startup with `cannot connect to approval.broker.urls` (or
  `operator.`), and a listener that cannot be bound with `cannot listen on approval.listen`
  (or `operator.listen`). The node never runs without one of them.
- The node's clock judges the age of a request.
- HTTP success means **only that the broker confirmed storage**. The node admits the envelope
  [from the broker](#venue-facts-and-signed-messages), and only its controls judge roles,
  expiry and current state. No success does not prove that nothing was stored. Nothing of an
  HTTP exchange is journalled.
- An endpoint that ends while the node runs is a supervision failure: the run returns
  `Error::TaskEnded`, readiness is withdrawn and the node shuts down. At shutdown both stop
  taking connections as the node stops accepting arrivals, and their open requests are
  finished within `node.shutdown_secs`.

### What waits for approval

The [audit projection](../projections-postgres/README.md#audit-log) holds each request for
approval and what became of it, as rows of `kind` `approval_disposition`. A request is pending
while the latest row with its `request_id` says `pending`. Run this as the audit role, on the
node's schema, with `$1` as the sixteen bytes of `node.stream`:

```sql
SELECT request_id,
    CASE
        WHEN scope ? 'account' THEN '{"scope": "account"}'::jsonb || (scope -> 'account')
        WHEN scope ? 'strategy' THEN '{"scope": "strategy"}'::jsonb || scope
        WHEN scope ? 'instrument' THEN '{"scope": "instrument"}'::jsonb || scope
        ELSE jsonb_build_object('scope', scope)
    END AS scope,
    terms,
    expires_at_ns
FROM (
    SELECT DISTINCT ON (approval ->> 'request_id')
        position,
        approval ->> 'request_id' AS request_id,
        approval -> 'scope' AS scope,
        approval -> 'order' AS terms,
        approval ->> 'status' AS status,
        (approval ->> 'expires_at')::bigint AS expires_at_ns
    FROM (
        SELECT position, detail::jsonb -> 'fact' -> 'approval' AS approval
        FROM projection_audit
        WHERE stream_id = $1 AND kind = 'approval_disposition'
    ) AS dispositions
    -- A failed recheck is a disposition that names no request.
    WHERE approval IS NOT NULL
    ORDER BY approval ->> 'request_id', position DESC
) AS latest
WHERE status = 'pending'
ORDER BY position;
```

A decision names `request_id` and `scope`, both as the query gives them, with `approved` and
the fields of the [signed request](../approval-http/README.md). `terms` are the order's
client id, account, instrument, side, quantity, limit and phase, and are `null` for an
activation. The node takes no decision from `expires_at_ns` on (Unix nanoseconds). The log
follows the journal, so a request just made or decided can be a moment behind.

## Venue queries

A node of the full profile asks the venue what its committed turns want to know, for example when
a command's outcome is unknown or an operator asks for a reconciliation. Tests drive the queries
over PostgreSQL, against the simulated venue and a fake connector. Their journal comparison takes each turn's source tag, input payload and output payloads from the
turns after the order is set up, without the turn's metadata or disposition and with the venue's own
id of the order normalised.

The client is [`connector_client::QueryClient`](../connector-client/README.md), which only reads.
It takes the `orders_client` settings, the configured contracts, the instruments the data streams
select, the currencies of the books' opening cash and the node's clock. A client that cannot
start is `Error::Queries`, which names the setting.

- **While the node runs, every question is asked**, taken from the turn that committed it, also
  while the node is halted. At most `orders_client.query_limit` are at the venue and the others
  wait, however many, and none is asked twice. A question committed as the node shuts down, before
  the driver has taken it, is not asked: the node takes no more arrivals and could not admit the
  answer.
- **An answer is a venue input** under `node.query_source`, with the ids it carries and, where
  the fact has one, the time the venue looked. Its parts take their turn beside the broker's
  deliveries and the other local sources. The engines record what it means.
- **A fault is never an answer.** A timeout, a part of a report that had to be left out and a
  failed lookup establish nothing about the venue, and the node journals no fact for them.
  "Not found" is a fact only if `orders_client.behaviour.absence_is_final` is set, and one
  observed before the command's outcome became unknown settles nothing.
- `Status::query_load` has the questions waiting, how often the limit was reached and the faults
  lost. Watchers are told of every new fault and when one of the last two rises.
  `Status::last_query_fault` is the code of the latest fault, without the question, an address, a
  credential or anything from the venue's answer. Both are drained while the node waits, and neither
  affects readiness.

### Holdings outside the book

Read `Running::status()` and display each entry of `status.borrow().left_out` with
`Display`. There is one line per `orders_client.left_out` entry, grouped by book.
For example, the same holding can show these lines at successive readings.

```text
XNAS/main contract 2002 configured -12.5 USD, nothing reported yet
XNAS/main contract 2002 configured -12.5 USD, reported -12.5 USD, agrees
XNAS/main contract 2002 configured -12.5 USD, reported -11 USD, differs
XNAS/main contract 2002 configured -12.5 USD, row missing
```

Every start, including a restart from a snapshot or journal, begins at
`LeftOutReport::NotReportedYet`. The previous reading stays visible until the end marker of
a report requested by this process commits for that book. A report without the contract
gives `Missing`. For repeated rows the line shows the last one and flags the repetition.
`LeftOutStatus::agrees()` requires exactly one row with the configured currency code and
signed quantity. It describes only that holding. Other differences, an incomplete report
or a trade can still block reconciliation. Notices and findings omit the contract id and amounts.

An operator can release a `position_mismatch` hold while the report still differs.
For `left_out_mismatch`, release requires a later agreeing book report because there is
no way to acknowledge a changed quantity for a left-out holding within the stream.

The node refuses to release a `left_out_traded` hold with `release_account_not_reconciled`.
No later report can reconcile that account in the same stream, even after the execution
leaves the report window. Every book must agree before the node can release its start-up
hold or a fault hold. After a restart in the same stream, the whole node therefore stays
halted until you reconcile the trade outside the node and open a new stream.

### After a restart

A shutdown or a crash can leave a question unasked or unanswered. The restored execution state
still knows which commands those are, so the next run asks about them.

- After `Start`, the dispatcher first returns the commands still owed as unknown, each through an
  ordinary turn. The node then asks about every place that still waits for the venue's
  acknowledgement, one of unknown outcome included, and each order's latest cancel of unknown
  outcome, with the original scope, command id and client order id. A lookup that a returned turn
  asks for and a rebuilt one are one question, joined by command id and asked once. Replay calls
  nothing, and no command is sent again.
- **A replaced cancel** is asked about only while the order holds it unresolved. One that the
  venue has answered for good, by a refusal or a final absence, is not asked about again. Neither
  is one whose unknown outcome found no room among the order's four unresolved commands, which
  raises a hold.
- **Reports are not asked again**, and a partial one is never continued with rows of another
  cutoff. After a restart, request a fresh report for each book (the operator's reconcile command),
  waiting for both comparisons of one report to finish before the next request: execution compares
  one report at a time. Neither a partial report nor one from before the restart releases the
  startup hold.

## Market data and session inputs

The data client resumes from each restored stream's generation, sequence and last
accepted close. It uses the active calendar, loaded revisions and runner clock.
It requests up to `history` missing expected bars, at most 500, in bounded ranges under one
`data_client.deadline`, delivers them oldest first and the newest bar
as a recovery. A restart during that batch resumes after the last committed close.

For each instrument in `closes`, configure a separate bar stream and a
`cross_source_price` detector comparing its close with the connector's close on the
same interval, schedule and price grid. The file reader resumes from the data partition.
It reports a changed close as a conflict and leaves the committed price untouched.

The session checks `node.session_peer_uid` on every connection, defaulting to the
effective user. A disconnect reaches the runner even when the link reconnects between
polls. Separate tasks drain coded bar and file faults outside the journal while the
runner waits. A reader that exits reports `TaskEnded`, including at the end of the bar
schedule. It stays down while the node continues checking expected bars and freshness.

## Projections and audit checks

The projection tasks use three PostgreSQL sessions. The current projector resumes
from its stored cursor and applies batches. The audit monitor owns the audit projector and
reports health on the reserved `node.audit_source` input. Only a healthy reading clears the
audit hold. A failure followed by recovery between polls still reaches controls.

A separate session with the audit role checks the whole chain before projection begins,
then waits `node.audit_interval_secs` after each check before starting the next one.
A recorded break reports the first bad position, stops audit writes and puts the node on
hold through the monitor. A check error or a break that cannot be recorded fails startup
or signals the supervisor to shut down. There is no automatic rebuild.

## Notice delivery

The notice loop checks the journal at startup, between turns and on an idle
poll. It hands the oldest pending notice to a separate task so the writer can keep
committing turns. Only the writer acknowledges delivered notices and those filtered
by the severity threshold. A failed post stays pending, with retry delays doubling
from one second up to 30 seconds.

The default `NoticePoster` delegates to [notify-http](../notify-http/README.md).
Custom posters must bound each attempt, report failures as `PostError` and preserve
`notice_id(at.stream, at.seq)`. A restart after delivery but before acknowledgement
can repeat a post. Receivers must deduplicate by that key.

## Tests

From the repository root, run `just config-reference` to check the all-options manifest and
the reference. From the Rust workspace, run `cargo test -p node-app --locked` to check both
configuration examples with temporary files and environment variables.

For the database tests, set `JOURNAL_TEST_DATABASE_URL` to a superuser connection to a
disposable PostgreSQL database. Run these commands from the Rust workspace.

| What to check | Command |
|---|---|
| Migrations and runtime grants | `cargo test --locked -p node-app --test migrate -- --include-ignored` |
| Replay fixture (no database) | `cargo test --locked -p node-app --lib replay_tests::` |
| Restore, replay revision, writer ownership, gaps and timers | `cargo test --locked -p node-app --lib runner:: -- --include-ignored` |
| Data outbox, rollback, retry and route changes | `cargo test --locked -p node-app --lib runner::tests::publication -- --ignored` |
| Relay outage, restart, parking and startup checks (also set `OUTBOX_TEST_NATS_URL` to a JetStream `host:port`) | `cargo test --locked -p node-app --test relay -- --ignored --test-threads=1` |
| A copy of the database is refused (needs `CREATE DATABASE`); the destination stream takes no inbound subject (JetStream) | `cargo test --locked -p node-app --lib relay:: -- --ignored` |
| Restart and price comparison | `cargo test --locked -p node-app --lib data:: -- --include-ignored` |
| Signed endpoints (also set `FACTS_TEST_NATS_URL`) | `cargo test --locked -p node-app --lib endpoints:: -- --include-ignored --test-threads=1` |
| Venue facts and signed messages (also set `FACTS_TEST_NATS_URL` to a JetStream `nats://` URL) | `cargo test --locked -p node-app --lib facts:: -- --include-ignored --test-threads=1` |
| Movements and classifications files | `cargo test --locked -p node-app --lib files:: -- --include-ignored` |
| Audit failure and shutdown | `cargo test --locked -p node-app --lib audit:: -- --include-ignored` |
| HTTP and custom posters | `cargo test --locked -p node-app --lib notices:: -- --include-ignored` |
| Full shadow: refusals, withholding and a run through `start_full_with_poster` (also set `FACTS_TEST_NATS_URL`) | `cargo test --locked -p node-app --lib shadow:: -- --include-ignored --test-threads=1` |
| Startup, readiness, shutdown and offline reading | `cargo test --locked -p node-app --test lifecycle -- --include-ignored` |
| Read the example's committed turns with SELECT only | `cargo test --locked -p adapter-acceptance --test data_only -- --ignored` |
