# node-app

Validate a node configuration, prepare the PostgreSQL schema and run a data-only node on Tokio.
Startup refuses publication and the full profile. There is no order transport.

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

## Manifest and production chain

Loading checks the encoded manifest against `node.manifest_bytes`. The manifest records the
profile, build, engine settings, instrument revisions, calendars, opening balances, stream
counters and adapter bindings. It keeps secret references from adapter settings without
resolving them into the manifest. Changing a registration, calendar or publication destination
changes the manifest and requires a new stream.

The internal builder matches each implementation to its registration by tag, name, version
and state schema version, in ascending tag order. It builds all six engines with the production
subscriptions and the reserved audit source. With the minimal example, the node admits bars
and reports missed deadlines while the startup and audit holds remain in force.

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

Both entry points return after restore, the initial audit check and adapter assembly.
Drive `run_until` while watching the Tokio watch receiver. It carries the latest status,
so copy the fields you need and drop the borrow before awaiting. Readiness requires an
applied start, connected session and healthy audit readings from this run. Losing either
reading, a broken chain, a permanent source failure or shutdown withdraws readiness.
A ready node still holds the startup halt.

`Status::retry` withdraws readiness on the first failed attempt. For `NotCommitted`,
inspect the store error and check writer grants, availability or capacity. For
`ClockBehind`, compare the reported clock and journal times. The runner keeps retrying
the retained turn and clears the indication on progress. Projection lag, the first
broken audit position, the latest input fault and the latest post error are separate
fields. A failed projector, verifier or posting task ends the run with an error.

Resolve the shutdown future to stop admission and dispatch. The runner finishes any
pending turn, records a waiting gap, commits `Stop`, drains notices and saves a snapshot
within one `node.shutdown_secs` budget. A deadline or snapshot failure returns an error.
After cancellation, timeout or writer loss, start again with the same manifest to recover.
Unacknowledged notices remain pending.

With `JOURNAL_TEST_DATABASE_URL` set to a disposable PostgreSQL database with a superuser
connection, run `cargo test --locked -p node-app --test lifecycle -- --include-ignored`
from the Rust workspace.

## Restore and run turns

The data-only runner opens the ordinary PostgreSQL journal on one dedicated writer
connection. It checks the manifest, restores the latest valid snapshot and replays the
remaining turns without delivering them. A changed manifest requires a new stream. A lost
writer session or a stopped runner requires a fresh restore.

The runner commits `Start` before taking external inputs. It polls local sources in rotation
and checks gaps and permanent source loss even when the ingress queue is full. When idle,
it waits for input, a dispatch result or the next committed timer deadline. The production
guard checks commands and `ShadowOrders` has no transport. A watch channel carries the
latest committed position so a slow reader cannot block the writer.

### Market data and session inputs

The internal input builder starts the connector from each restored stream's generation,
sequence and last accepted close. It uses the active calendar, loaded revisions and runner
clock. The connector requests missing history oldest first and delivers the newest bar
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

To include the PostgreSQL restart and comparison test, run
`cargo test --locked -p node-app --lib data:: -- --include-ignored` with
`JOURNAL_TEST_DATABASE_URL` set to a disposable PostgreSQL database as described below.

To test restore, writer ownership, gap handling and timer wake-ups, set
`JOURNAL_TEST_DATABASE_URL` to a disposable PostgreSQL database with a superuser connection
and run `cargo test --locked -p node-app --lib runner:: -- --include-ignored` from the Rust
workspace.

## Notice delivery

The internal notice loop checks the journal at startup, between turns and on an idle
poll. It hands the oldest pending notice to a separate task so the writer can keep
committing turns. Only the writer acknowledges delivered notices and those filtered
by the severity threshold. A failed post stays pending, with retry delays doubling
from one second up to 30 seconds.

The default `NoticePoster` delegates to [notify-http](../notify-http/README.md).
Custom posters must bound each attempt, report failures as `PostError` and preserve
`notice_id(at.stream, at.seq)`. A restart after delivery but before acknowledgement
can repeat a post. Receivers must deduplicate by that key.

With `JOURNAL_TEST_DATABASE_URL` set as above, run
`cargo test --locked -p node-app --lib notices:: -- --include-ignored` to exercise
both posters against PostgreSQL.

## Projections and audit checks

The internal projection tasks use three PostgreSQL sessions. The current projector resumes
from its stored cursor and applies batches. The audit monitor owns the audit projector and
reports health on the reserved `node.audit_source` input. Only a healthy reading clears the
audit hold. A failure followed by recovery between polls still reaches controls.

A separate session with the audit role checks the whole chain before projection begins,
then waits `node.audit_interval_secs` after each check before starting the next one.
A recorded break reports the first bad position, stops audit writes and puts the node on
hold through the monitor. A check error or a break that cannot be recorded fails startup
or signals the supervisor to shut down. There is no automatic rebuild.

With `JOURNAL_TEST_DATABASE_URL` set as above, run
`cargo test --locked -p node-app --lib audit:: -- --ignored` to exercise both failure paths.

## Configuration

Start with [minimal.json](examples/minimal.json) or [full.json](examples/full.json).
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
  `read_write` describes a sending configuration. Validation grants no trading permission.
- Either profile can omit `publication` to keep data local. Use `notify` for the HTTP
  destination. Omission reserves the destination for a caller-supplied poster at startup.

## Migrations

Stop the node, both projectors and any relay. Start with an empty, dedicated schema.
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
Only the current projector updates current rows and cursors. The audit role
appends entries and can update heads. Rebuilds require maintenance access. Supplying a
relay enables writer inserts and relay reads and updates on the outbox.

The migration takes a transaction-scoped schema lock and commits the shipped SQL, step
checksums, forced row security and grants together. Rerun after a lost connection to
check the outcome. It refuses unknown history, unexplained tables or mismatched journal
and projection versions. It cannot adopt an existing installation without its history.
If installation and rollback both fail, the migration returns the installation error.

To run the migration tests, set `JOURNAL_TEST_DATABASE_URL` to a disposable PostgreSQL
database with a superuser connection and run
`cargo test --locked -p node-app --test migrate -- --include-ignored`.

## Preparing the examples

Set `JOURNAL_URL` to the writer connection string. Put the current projector and audit
connection strings and the connector token in `secrets/current`, `secrets/audit` and
`secrets/connector`. Database and publication credentials accept either an environment
reference such as `{"env":"JOURNAL_URL"}` or a file reference such as
`{"file":"secrets/current"}`. Adapter fields ending in `_file` always take paths.
Use nonempty files with owner-only permissions, for example mode 0600.

The full example also needs `RELAY_URL`, the broker secrets in `secrets/facts`,
`secrets/approval`, `secrets/operator` and `secrets/relay`, and distinct base64 Ed25519
public keys in `secrets/approval.pub` and `secrets/operator.pub`. Only the owner may
write the public keys. Validation reads the references without retaining resolved secrets.
It does not check remote credentials, read accounting rows or contact a service.

Run `cargo test -p node-app --locked` from the Rust workspace to check both examples with
temporary files and environment variables. Run `just config-reference` at the repository root
to check the all-options manifest and the reference.
