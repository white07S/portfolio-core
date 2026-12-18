# A library to run a node

**Released in v0.4.0.** [`node-app`](../../rust/crates/node-app/README.md) runs a data-only
node with the shipped adapters. The [data-only slices D1–D12](#first-data-only-release)
include configuration, PostgreSQL migrations, restore, inputs, projections, audit checks,
notice delivery, supervised shutdown and a [runnable example](../guides/data-only.md).

**In v0.5.1** [`Config::open_reader`](../../rust/crates/node-app/README.md#read-a-stopped-nodes-journal)
also reads a stopped node's committed turns.

**Released in v0.6.0:** the [replay guard (R)](#r-check-replay-rules-before-restore)
refuses a stream written under different or unknown replay rules before loading a snapshot.
A [longer daily history (H)](#h-fetch-a-longer-daily-window) lets a stream ask for up to 500
expected bars. [P1](#p1-define-the-data-event) defines `node.data` version 1 and
[P2a](#p2a-commit-the-publication-with-the-turn) stores each selected event with its turn.
[P2b](#p2b-run-the-relay-and-define-what-a-reader-sees) accepts `publication` on data-only
startup and runs the relay. [F1](#f1-merge-local-and-broker-inputs) lets `node-runtime` take
local arrivals beside broker deliveries. In that release the library validated both profiles,
and startup accepted only data-only configurations.

**Released in v0.8.0:** strategy decision records ([D1](book-gaps.md), with the table they are read from while the node runs, D2), a holding left out of a book (A1–A2), an opening time on every lot (C1–C2) and the rule for spending the proceeds of a sale (E1), at replay revision 4. Every stream is a new stream. Nothing is sent.

**Released in v0.7.0:** the full profile in shadow. It
[admits venue facts and signed messages](#f2-admit-venue-facts-and-signed-messages),
[serves both signed endpoints](#f3-serve-both-signed-endpoints),
[asks read-only queries](#f4a-drive-read-only-queries) and
[asks them again after a restart](#f4b-recover-queries-without-repeating-commands),
[opens the books](#f5a-open-the-books-and-adopt-existing-positions),
[follows movements and classifications](#f5b-follow-movements-and-classifications) and
[runs strategies](#f6a-run-strategies-in-shadow).

The [plan](#optional-publication-and-the-full-profile) covers one item in
[Not built yet](../architecture.md#not-built-yet).

- **Live order delivery in `node-app` (F6b).** The full profile runs in
  [shadow](../../rust/crates/node-app/README.md#run-the-full-profile-in-shadow),
  which sends no order command. Sending is not built.

## What the caller supplies

In an async `main` on Tokio, pass an empty list of `Implementation<NoStrategy>`.

```rust,ignore
let config = node_app::Config::load("node.json")?;
let running = node_app::start(config, vec![]).await?;
let status = running.status();
running.run_until(shutdown_signal()).await?;
```

`Config::load(path)` reads the file and passes its bytes to `Config::from_document(&[u8])`.
A program that assembles instruments and calendars in memory can call
`Config::from_document(&serde_json::to_vec(&document)?)?` directly. Both paths use the same
strict decoder and validator and return the same opaque configuration. Decode directly from
JSON bytes so a duplicate key cannot disappear into an intermediate map. Resolve relative
file references from the process working directory in both cases.

The full profile links one implementation per registration in ascending tag
order, matching tag, implementation name, version and state schema version, through
`start_full` and `start_full_with_poster`, which run it in shadow. As in
[`Production<S>`](../../rust/crates/node/README.md#the-production-chain), an enum can
represent several kinds. `start` and `start_with_poster` accept only `NoStrategy`.

`start` builds the default HTTP notice destination. A caller that needs a different document
or transport calls `node_app::start_with_poster(config, vec![], poster)` with its own
[`NoticePoster`](#notices). Both use the same builder and return after restore and assembly.
`run_until` drives the node until the caller requests shutdown or a fatal error occurs.
The caller can watch readiness and coded faults on the status receiver. It gets neither
a handle to the orders port nor a way to assert that a check passed.
Keep Tokio, SQL and transport dependencies in this outer crate, outside the decision turn.
Neither the engines nor `node` nor `node-runtime` depends on it.

## One document, two profiles

The document determines the profile. A data-only run uses the production chain with
no strategy instances. No setting can switch it to the full profile while it runs.

- **Data only.** Require the common settings below, empty `strategy.registrations` and the
  default `node.orders` value of `shadow`. Omit the orders client, inbound broker, signed
  endpoints and accounting files. Optional `closes` adds a second source. With `publication`
  absent, PostgreSQL is the only external service the example needs.
- **Full.** Add registrations, `node.query_source` and the `orders_client`, `facts`, `approval` and `operator`
  sections together. The inbound broker and signed endpoints require JetStream even if
  outgoing data publication is absent. Add `movements`, `adoptions` and `classifications`
  independently. Start with `shadow` and read-only queries. Require **both**
  `"orders": "send"` in `node` and `orders_client.access` set to `read_write` to send.
  Reject incomplete combinations, write access in shadow, and sending without a strategy.
  In v0.8.0 startup runs this profile in shadow only. Sending is not built.

### Configuration contract

Use strict JSON. Reuse the [settings schemas](../../README.md#configuration) for each engine and
adapter. Compose the individual section types, since the aggregate `ConnectorClientSettings`
requires an orders client even when only bars and liveness are wanted. Validate all sections,
including optional ones when present, before starting tasks. Report the key of a duplicate,
unknown, malformed, out-of-range or contradictory setting without printing its value.

The [node schema](../../rust/crates/node-app/config-schema.json) defines the following
settings. See the [minimal](../../rust/crates/node-app/examples/minimal.json) and
[full](../../rust/crates/node-app/examples/full.json) documents for complete examples.

- **Identity and inputs.** Require `node.stream` and `node.manifest` (distinct 16-byte ids,
  for example arrays of sixteen 1s and sixteen 2s), `node.build` (nonempty linked build id,
  e.g. `example-1`), `node.instruments` and `node.calendars` (nonempty arrays of versioned
  definitions, e.g. one ACME equity revision and a calendar with one daily bar schedule).
  A schedule may list execution `phases`; an order clears only in a listed one.
  Require distinct unsigned 16-bit source tags for runtime and audit, e.g. 10 and 11,
  and for query answers in the full profile, e.g. 12. Reject collisions across all inputs,
  including the broker's unknown publisher tag when configured. Reserve `audit-log` for the monitor.
- **Bounds.** Require positive integer limits for the node's messages, outputs, timers and
  timer burst, runner ingress, dispatch capacity, and journal outputs per turn, manifest bytes and
  snapshot bytes. For example, reserve 256 messages, 128 outputs, 64 timers, a burst of 8,
  32 inputs, 128 commands, 256 journal outputs, 1048576 and 16777216 bytes. Check the codec,
  runner and engine bounds together. Require a positive timer lateness limit in nanoseconds,
  e.g. 1000000000. `node.orders` is the enum `shadow` (default) or `send`.
- **Storage.** Require database connection references for writer, current projections and audit.
  Keep the owner connection outside the runtime configuration.
  A reference names one environment variable or one protected file, for example
  `{"env":"JOURNAL_URL"}` or `{"file":"secrets/journal"}`. Keep existing file-only secret
  fields file-only. Refuse inline credentials, missing or unreadable secrets and unsafe file
  permissions. Keep resolved secrets out of diagnostics, status and the manifest.
- **Publication.** In either profile, omit `publication` to keep data facts local. When present
  require a relay database reference, JetStream server URLs (a nonempty list, e.g.
  `["nats://127.0.0.1:4222"]`), publisher name and subject (strings, e.g. `example` and
  `data.example`). A broker credential reference is optional for anonymous loopback.
  Apply the broker transport checks of `facts-nats`. The relay uses its default retry and
  parking settings.
- **Notices.** Require exactly one destination even with no strategies. Use the existing
  `notify` section for `start`. Omit it for `start_with_poster`, where the caller supplies
  a configured destination. Reject a missing or double binding before opening the journal.
- **Liveness.** Require `session`. The optional `node.session_peer_uid` is the connector's
  numeric Unix user id (unsigned 32-bit, e.g. 1002). It defaults to the node's effective uid.
- **Supervision.** Require positive integer seconds for the full audit check interval and
  shutdown deadline, e.g. 3600 and 30. Require `projections-postgres` with both the current
  projector and audit enabled, the full audit kind set and a positive maximum lag. Refuse
  disabled settings even where the standalone adapter defaults to off.

The schema test compares `config-schema.json` to the settings types.
[`just config-reference`](../../scripts/check_config_reference.py) checks the
[all-options example](../guides/example-manifest.json). The crate tests separately load
the minimal and full documents and cover profile dependencies and secret handling.

### Smallest manifest

Keep all six partitions. **One book is required** even if no order can exist.
[`portfolio-engine`](../../rust/crates/portfolio-engine/src/settings.rs) returns
`SettingsError::NoBooks` for an empty list. Use one venue and one named account with
`opening_cash: []`, `accounting_sources: []` and positive book, accounting, fee and report
bounds and deadlines. Keep the remaining partitions configured even when they have no work.

- One instrument revision with tick, lot and currency, one calendar covering the run, one
  expected daily bar stream with `ingress_counter`, bounds, grace and a `bar_close` reference.
  Match it to a `data_client` stream with contract details and positive `history`, and match
  `session` to the book's venue. Give each source its own tag.
- [Zero registrations](../../rust/crates/strategy-engine/src/settings.rs) and zero strategy
  instances. One node risk policy covering the instrument,
  with a usage window retaining both its period and rate, positive reservation and position
  capacity and a risk register entry. [Policies](../../rust/crates/risk-engine/src/policy.rs)
  reject an empty rule set.
- The six mandatory controls (startup reconciliation, session, reference data, holds, approval
  and command deadline) at both barriers, with owners and required test evidence. Include
  positive controls capacities and approval lifetime and a node-wide release principal
  [as required by controls](../../rust/crates/controls-engine/src/principals.rs). No input in
  this profile can exercise that role. Set execution's id namespace and positive order,
  ledger, comparison and sweep bounds, retention and command lifetime. No venue retry
  guarantee is needed.

Persist the validated decision settings, source and destination mappings, profile, definitions,
calendar, opening balances, strategy and build identities and initial counters in
[`journal::Manifest`](../../rust/crates/journal/README.md#manifest-and-snapshot). Reopening
requires the identical manifest. Include the absence of publication or its destination,
publisher and subject. Enabling, disabling or rerouting publication requires a new stream,
as does changing profile, strategy or calendar until state migration exists.

## Why data still flows while trading is halted

The builder issues the controls emitters once. It calls `Production::try_new` with
that bundle and the reserved monitor tag, then `Node::try_new` with
`Production::subscriptions()`. The dispatcher uses `Production::dispatch_guard`.
No setting replaces the chain, skips a barrier, clears a hold or sends directly.

The first committed `Start` places the startup hold. The runner then becomes live for inputs.
[Production's subscriptions](../../rust/crates/node/src/production.rs) deliver market, timer
and lifecycle inputs to data. [Its data handler](../../rust/crates/node/src/production/trading.rs)
calls `data_engine::check` at start and on the data timer, `admit` for observations and
`recover` for a new baseline. None of those calls tests trading state. An accepted bar, a
refusal, a missed bar at its deadline and a recovery therefore still yield journal evidence.
With a second stream the price comparison detector can report disagreement too. No engine
change is needed.

In data only there is no strategy to propose an order and no operator input to release the hold.
The manifest excludes a trading journal. A halt alone would still allow cancels, so the runner uses
[`ShadowOrders`](../../rust/crates/node-runtime/README.md#shadow-running) with the
dispatcher's capacity. It holds no transport. A placement is withheld, a cancel or modify
returns `NotSent`. **No order command can leave the node.** Data reads, the liveness session
and notices still use their respective links.

## Liveness across Unix users

Keep the [same-user defaults](../../rust/crates/session-uds/README.md#security-boundary)
of `session-uds` (0700 directory, 0600 socket). For separate users, let the connector set
`TransportConfig::with_peer_uid(node_uid)` and `with_socket_group(gid)` on the acceptor.
Require the group exactly when accepting a different uid. On the node,
`LivenessClient::start_with_peer_uid` passes `node.session_peer_uid` to the initiator's
`with_peer_uid`. Keep `LivenessClient::start` for the default. On every accept and reconnect,
both ends require the kernel peer credentials to match the one expected uid before Logon.
Refuse missing credentials and mismatches, including the local uid when a different one
was selected. Keep session identity and heartbeat checks.

For this mode use a dedicated group shared by the two users. The acceptor checks a real,
acceptor-owned directory with that gid and mode 02710 (setgid for group inheritance,
traversal only for the group). Set and verify the socket's group and mode 0660 before
serving. Keep the lock private at 0600, the stale-socket check under lock and removal by
inode. Refuse unsafe paths or permissions. Only the acceptor uid can replace entries.
Trust the path's ancestors and all processes of each selected uid for that user's role.
Group membership permits connection attempts but cannot authenticate a session. Keep each
user's credentials and other files private outside this directory.

## From an arrival to a committed turn

One task owns the runner, writer and dispatcher. It merges local `Arrivals` round-robin
with bounded queues and forwards gaps and permanent source loss even when ingress is
full. `DataClient` resumes from each stream's restored generation, sequence and last
close. It fetches missing history oldest first and ends with a recovery.
`ClosesSource` resumes from restored data under its own tag. It needs a matching second
stream and `cross_source_price` detector and cannot supply a pricing reference.
`LivenessClient` session changes and the audit monitor enter through the same merge.

The runner drives turns and dispatch until idle or blocked. It waits for input, a send
result, a timer deadline, supervisor work or shutdown. It backs off on a retryable append
or a clock behind the journal. Unknown commits go through the runner's read-back
procedure. A stopped runner or lost writer session requires a fresh restore.

[F1](#f1-merge-local-and-broker-inputs) extends this loop to accept broker deliveries
alongside local arrivals. The data-only loop continues to work without a broker.

## What leaves the journal

The release handler assigns notices to a stable destination before append. The dispatcher
alone assigns commands. On commit a watch channel reports the latest position. Notice
delivery also polls when idle.

### Optional publication of data facts

Without `publication` the writer uses `PostgresJournal::open` and keeps data facts local.
With it the internal writer stores [`node.data` events](#p1-define-the-data-event)
in the [same transaction as the turn](#p2a-commit-the-publication-with-the-turn).
The [journal](../../rust/crates/journal-postgres/README.md#delivery) and manifest fix the
choice and route on first open. [P2b](#p2b-run-the-relay-and-define-what-a-reader-sees)
covers startup and delivery across retries.

### Notices

At startup, between turns and while idle, `node-app` reads the oldest pending notice
position from `Deliveries::pending`. `PostgresJournal::turn_for_output` checks the framing
of the committed turn at that position. The loop calls `node::decode_turn` and checks
that the selected output is a notice. A missing or mismatched record is a store error.

`NoticePoster` has one operation, `post(&self, at: NoticeAt, notice: &Notice)`,
which returns a sendable future yielding `Result<Posted, PostError>`. The default
implementation delegates to [`Notifier::post`](../../rust/crates/notify-http/README.md).
A custom poster may encode another document. It must bound each attempt, preserve
`notice_id(at.stream, at.seq)` as the idempotency key and return only a coded error on
failure. The default sends the key in the body and the `Idempotency-Key` header.

A separate task posts one notice at a time while the writer continues to commit.
Only the writer records `Progress::Acknowledged` on `Delivered` or `BelowMinimum`
(filtered without sending). A failed post stays pending for retry with capped backoff.
A crash after success but before settlement can repeat the post. The receiver
deduplicates by the same key.

### Projections and the audit hold

Run `Projector::step` in batches on its own connection, resuming from the stored cursor.
Run `AuditProjector` only through `AuditMonitor`. Its private source reports the health of
`audit-log` to production controls. Start records unhealthy until the first healthy reading.
A failed step, excessive lag, broken chain, ended monitor task or step stalled for 30 seconds
gives an unhealthy reading. Keep polling through a failure and its recovery. Only a healthy
reading releases `Reason::AuditLog`.

Check the **whole** chain at startup and then after each configured interval, one check at
a time, on a separate connection with permission to record a break in the head. Use
[`verify_audit_log`](../../rust/crates/projections-postgres/README.md#audit-log), since a
projector step checks only the tail. Report the first bad position. A recorded break reaches
the monitor through the head and stops audit writes. On a check error or
`Broken { recorded: false, .. }`, withdraw readiness and stop the run, since the monitor
cannot be relied on to see the failure. Never rebuild automatically.

## Migrations and row security

Stop the node, projectors and any relay. Run `node-migrate` with the name of the environment variable
holding the owner's connection URL and the names of the runtime roles. It resolves the reference and calls
`node_app::migrate(&mut owner_connection, &roles).await?`. A program can expose the same
operation as its own subcommand and open the owner's `PgConnection` itself. Neither path
requires the node's runtime secrets or contacts a broker.

Serialize migrations with a transaction-scoped advisory lock for the target schema. Apply the missing
steps in order using the shipped SQL unchanged. Start with `inbox::MIGRATION`, the
[journal, snapshot and delivery migrations](../../rust/crates/journal-postgres/README.md#open-and-append),
`outbox::MIGRATION` and the [base, fee and audit projections](../../rust/crates/projections-postgres/README.md#tables).
The outbox table stays empty without publication. Commit the steps, their history, policies
and grants together. Check both schema versions against the recorded steps. Refuse gaps,
unknown versions and unexplained existing tables.

Take existing, distinct writer, current projector and audit roles, plus a relay role only
for publication. Reject owners, superusers and roles with `BYPASSRLS` as runtime roles.
Quote role names as SQL identifiers. Use a trusted schema, grant runtime roles usage only
on the schema and apply these rules before commit.

- Preserve the forced row-level security (RLS) and policies shipped with inbox, journal
  and outbox. Pair their transaction markers with the [writer grants](../../rust/crates/journal-postgres/README.md#database-roles).
  Only publication needs writer insert and relay select/update on the outbox. The journal
  forces RLS on `journal_schema` with only a read policy. Add an owner-only update policy
  before the snapshot and delivery steps advance that version, and verify the resulting value.
- Enable and force RLS on **every** projection table and the migration history. Give the
  owner policies for migration work, including cursor resets and version updates. Grant
  runtime roles read-only access to the version records they check. Give both projector
  roles read access to journal streams and turns. Match each grant with a role-specific
  policy. The current projector can read, insert and update current rows and cursors. The
  audit role can read and insert entries and heads, and update heads. No runtime role may
  rewrite or delete audit entries. Reserve rebuilds for maintenance.

## Lifecycle

The following sequence applies to data-only runs in v0.8.0.

1. **Check the schema.** Run migrations separately before startup. The running process
   verifies the expected versions and needs no owner credentials or DDL rights.
2. **Restore.** Validate settings, bindings and strategy identities. With publication, first
   [check the roles, database and destination](#p2b-run-the-relay-and-define-what-a-reader-sees).
   Open the journal on a dedicated Postgres session, acquiring its single writer lock.
   The open compares the stored manifest, including the
   [replay revision](#r-check-replay-rules-before-restore), byte for byte
   immediately before it takes that lock. A mismatch is refused without taking it.
   Construct the node and engines from the manifest with fresh emitters. Use
   [`node_runtime::restore`](../../rust/crates/node-runtime/README.md#lifecycle) with the
   runner's config. Load the latest valid snapshot or start at genesis, replay the suffix
   without delivery and fail on divergence. Preserve existing holds.
3. **Start.** Open the other connections, run the initial full audit check and construct the
   configured adapters from restored state. Drive `Start` to an applied
   commit before admitting external inputs or dispatching. Start the delivery loops,
   including old obligations, and process monitor and session readings. A lifecycle turn
   recorded as not applied stops the runner.
4. **Report readiness.** The status receiver starts unready. Report ready once startup has
   committed, the initial chain check passed and healthy audit and connected session
   readings have been applied since startup.
   Withdraw readiness on loss of either, a permanent source failure, a broken chain,
   a runner retry or shutdown. Report lag and delivery faults separately. A data-only
   node can be ready and halted for its entire life. Readiness grants no trading permission.
5. **Stop.** Withdraw readiness and stop accepting new arrivals. Do not start
   another dispatch. Call `Runner::shutdown` with the deadline. It finishes a pending
   turn, records a waiting gap and commits `Stop`. Drain committed notices
   within the budget, then let the runner snapshot. Stop and join owned tasks, drop adapter
   handles and release the writer last. Report deadline, drain and snapshot failures.
   On timeout or writer loss recover as after a crash. Unacknowledged deliveries can return,
   and unsettled obligations remain.

### When a source ends

Keep draining fault channels while the runner waits. Report codes without credentials or
payloads. Distinguish an adapter's own reconnect or read retry from replacing a dead task.
Never restart a dead source inside the same runner. The broker reader, query calls,
accounting files and signed endpoints apply to the full profile only, as send calls will
when sending is built.
A relay task that ends is a supervision failure.

| Source | What the program observes and does |
|---|---|
| Data or closes | Drain coded faults outside the journal. Report `TaskEnded` even after the last scheduled bar. Expected-bar and freshness checks continue. |
| Liveness | Deliver one final disconnected status. A live client can reconnect after link loss. An ended task stays down. |
| Broker reader | Forward the gap and permanent `source_ended` latch. No place can leave until restart with a new broker, even after release. Guarded cancels remain possible. A transient gap alone requires reconciliation and release. |
| Query or send call | A failed query task produces a fault. A failed send task yields an unknown outcome. Keep polling the respective results. |
| Movements or classifications | Drain file faults, including `TaskEnded`. No later rows arrive from a dead reader. Exhausting the synchronous adoption source is normal. |
| Audit monitor | Keep polling the unhealthy report so controls places the audit hold. No other source may assert recovery. |
| Current projector, relay, notice task, verifier or endpoint | An unexpected exit is a supervision failure. Report it, withdraw readiness and shut down. Ordinary delivery retries stay local to their destination. |

## Example and acceptance test

The [data-only example](../../rust/crates/node-app/examples/data_only.rs) uses a fake
connector, a local Unix session peer, a temporary closes file and a recording notice
receiver. The [guide](../guides/data-only.md) covers PostgreSQL roles, migrations,
startup, recovery, inspection and cleanup. No broker account or market session is needed.

The [acceptance test](../../rust/tests/data_only.rs) runs with PostgreSQL alone.
It checks history, the missed bar and recovery, the startup hold, both projections,
the audit chain, an empty outbox and zero command requests. After restart the connector
resumes after the last stored close and the receiver deduplicates a retried notice.
The [relay tests](../../rust/crates/node-app/tests/relay.rs) cover publication and event
ids across retries with PostgreSQL and JetStream.

## Maintainer decisions

| Decision | v0.8.0 | Reason |
|---|---|---|
| Crate | `node-app` | One place above the adapters keeps their dependencies out of the engines and reusable runtime. |
| Migrations | Explicit `migrate` library call, also offered as `node-migrate` | Callers can supply the owner connection. The writer never needs the owner's privileges. |
| Publication | Optional. Omit `publication` to keep data local | Bar collection and quality checks need no broker. |
| Notice destination | `notify-http` via `NoticePoster` | A caller can change the document or transport without owning delivery progress. |
| Health route | None. Expose a status receiver. | The embedding application can choose how to serve it without opening another listener. |

## Implementation slices

The first table records what shipped. The second tracks work since then. PG means
PostgreSQL and JS means NATS with JetStream. Connector tests use fakes. A dash means
no dependency or no external service. File paths in the first table are relative to
`rust/crates/<crate>/` unless they start with `/` (repository root).

### First data-only release

**D1–D12 shipped together in v0.4.0.** The [crate guide](../../rust/crates/node-app/README.md)
covers the resulting API and test commands.

| Slice | Size | Crate and change | Files | Acceptance test | Needs | Services |
|---|---|---|---|---|---|---|
| D1 | M | `node-app` — validate both profiles, bindings and secret references. Check the schema and examples. | `Cargo.toml`, `src/{lib,config,inbound,queries,accounting}.rs`, `config-schema.json`, `examples/{minimal,full}.json`, `README.md`, `/rust/{Cargo.lock,dependency-policy.json}`, `/scripts/check_config_reference.py`, `/docs/guides/example-manifest.json` | Load both examples from disk and memory. Compare settings and errors for duplicate and unknown keys, missing sections, inline credentials and unsafe send combinations. | — | — |
| D2 | M | `node-app` — build the manifest, validated engines and production chain from registrations. | `src/config.rs`, `src/config/chain.rs` | Empty strategies and one book admit a bar and detect a miss while held. Reject zero books, aliasing tags and mismatched implementations. | D1 | — |
| D3 | M | `node-app` — implement `migrate`, the command, role policies and version checks. | `Cargo.toml`, `/rust/Cargo.lock`, `src/{lib,migrate}.rs`, `src/bin/node-migrate.rs`, `tests/migrate.rs` | Run both entry points on one schema. Check versions and forced RLS on every table, exercise allowed writes and deny cross-role writes. Refuse unknown history and roll back a failed upgrade. | D1 | PG |
| D4 | M | `session-uds` — configure one peer uid at each end and shared socket permissions on the acceptor. | `src/{config,socket,transport,report}.rs`, `src/transport/tests.rs`, `README.md` | Connect and reconnect as two distinct users. Refuse a third uid in the group at either end, a wrong group and a group-writable directory. Retain the same-user tests. | — | — |
| D5 | S | `connector-client` — expose the expected connector uid on the liveness initiator. | `src/liveness.rs`, `tests/liveness.rs`, `README.md` | A matching acceptor logs on. A wrong uid never produces a connected reading. | D4 | — |
| D6 | M | `node-app` — open the ordinary journal, restore, drive shadow dispatch, merge arrivals and wait on timers. | `Cargo.toml`, `/rust/Cargo.lock`, `src/{lib,runner,store,data,audit,notices}.rs`, `tests/runner.rs` | Replay a snapshot suffix, reject a changed manifest and preserve gaps under load. A due timer wakes an idle runner. | D2, D3 | PG |
| D7 | M | `node-app` — attach bars, history, optional closes, liveness with the configured uid and fault drains. | `src/data.rs`, `src/data/tests.rs` | Resume interrupted history, compare closes, disconnect the session and observe terminal stream faults. | D5, D6 | PG |
| D8 | M | `node-app` — run both projectors, reserve the monitor input and schedule whole-chain checks. | `src/audit.rs`, `src/audit/tests.rs` | Tamper with an older row and observe the audit hold. Deny head updates and verify shutdown. | D6 | PG |
| D9 | S | `journal-postgres` — look up the turn for a pending output position. | `src/read.rs`, `tests/postgres/delivery.rs` | Find the middle output of a turn and reject a missing or corrupt record. | — | PG |
| D10 | M | `node-app` — add `NoticePoster`, the default HTTP implementation and the pending notice loop. | `src/notices.rs`, `src/notices/tests.rs` | Run the same contract against HTTP and a custom poster. Delay a post without blocking commits, filter a notice, retry a failure and restart before settlement with the same key. | D6, D9 | PG |
| D11 | M | `node-app` — expose both start methods, status and shutdown. Supervise tasks and drain deliveries. | `src/{lib,start,deliveries}.rs`, `tests/lifecycle.rs` | Reject missing or double poster bindings. Observe ready while held, loss of readiness on failure, orderly stop and restore after deadline expiry. | D7, D8, D10 | PG |
| **D12** | M | `node-app`, `adapter-acceptance` — ship the fake example, guide and PostgreSQL-only CI test. **First usable data-only node.** | `examples/data_only.rs`, `Cargo.toml`, `/rust/Cargo.lock`, `/rust/tests/{Cargo.toml,data_only.rs}`, `/docs/guides/data-only.md`, `/README.md`, `/.github/workflows/ci.yml` | Run the guide through recovery and restart without NATS. Check all local outputs and zero command requests. | D11 | PG |

### Optional publication and the full profile

**R, H, P1, P2a, P2b and F1 shipped in v0.6.0, F2 to F6a in v0.7.0, and D1, D2, C1–C2, E1 and A1–A2 in v0.8.0.** F6b is proposed.
Each row is a separately testable change. Rows with the same prerequisites can proceed
together. Publication and trading are independent.
A full node always needs JetStream for incoming facts, even if it publishes nothing.
See the [release plan](#release-plan) for which changes can ship together.

| Slice | Needs | Public change | Test services |
|---|---|---|---|
| [R](#r-check-replay-rules-before-restore) | D12 | Released: reject incompatible manifests at open | PG |
| [H](#h-fetch-a-longer-daily-window) | D12 | Released: raise `data_client.streams[].history` maximum | PG |
| [P1](#p1-define-the-data-event) | D12 | Released: `contracts::Event::NodeData` version 1 | — |
| [P2a](#p2a-commit-the-publication-with-the-turn) | P1 | Released: the transactional outbox write inside the writer | PG |
| [P2b](#p2b-run-the-relay-and-define-what-a-reader-sees) | P2a | Released: accept `publication` at startup and report stalled delivery | PG, JS |
| [F1](#f1-merge-local-and-broker-inputs) | D12 | Released: local arrivals in `Bridge` polling and waiting | — |
| [F2](#f2-admit-venue-facts-and-signed-messages) | F1 | Released: report inbound failure through `Status` | PG, JS |
| [F3](#f3-serve-both-signed-endpoints) | F2 | Released: serve the configured approval and operator routes | PG, JS |
| [F4a](#f4a-drive-read-only-queries) | D12 | Released: report query load and faults | PG |
| [F4b](#f4b-recover-queries-without-repeating-commands) | F4a | Released: recover outstanding lookups internally | PG |
| [F5a](#f5a-open-the-books-and-adopt-existing-positions) | D12 | Released: check the opening before allowing full startup | PG |
| [F5b](#f5b-follow-movements-and-classifications) | F5a | Released: report movement and classification faults | PG |
| [F6a](#f6a-run-strategies-in-shadow) | R, F3, F4b, F5b | Released: add full-profile entry points for shadow | PG, JS |
| [F6b](#f6b-send-through-the-guarded-connector) | F6a | Accept explicit send mode through those entry points | PG, JS |

The full startup refusal stayed through F5, and the parts were exercised through private assembly
until F6a. H is needed only for a longer warm-up. Optional publication is tested today on
data-only nodes, and its destination check against inbound publishers on its own. A full
configuration with `publication` is loaded by tests, but none runs a full node with it.
Testing it in both full modes waits for sending (F6b).

**Test setup.** Extend the [production tests](../../rust/tests/production.rs) with a
controlled clock and [`SimVenue`](../../rust/crates/sim-venue/README.md). Drive orders and
queries through `SimOrders` in memory. Its reports cover orders and executions only.
Use that incomplete report to test refusal. For successful reconciliation, have the
test connector supply independently scripted cash and position rows for each book.
For service tests, put the venue behind that connector speaking `connector-wire`,
publish its due facts on JetStream and use the data-only example's session peer
and recording notice receiver. Count command requests
at the connector. No test needs a broker account. Use disposable schemas with migrated
runtime roles and isolated streams and consumers. Inspect committed turns, receipts,
obligations and resulting state after restart as well as replies. PG-only rows exercise
local sources or injected inputs. Run F2–F5 together over PG and JS in F6a.

### R. Check replay rules before restore

**Released in v0.6.0.** The caller chooses `node.build`. In v0.4 and v0.5 the same
document can produce the same manifest under two different libraries. For example,
[v0.5.0 added hold notices](../../CHANGELOG.md#050). Replaying a v0.4.0 turn then yields
extra outputs. With a snapshot at the committed end there is no turn to compare, so an
incompatible writer could append unnoticed.

`node-app`'s manifest configuration now holds a library-owned **replay revision**. It is
compiled into the library and written at first open. There is no JSON setting or
override. It rises whenever the same manifest and input can change state, output bytes,
order, disposition or delivery selection, or old snapshots cease to mean the same thing.
It stays for compatible changes. Strategy identity, state schema and build still
have to match independently. A caller changing strategy behaviour must change its identity.

Both journal opens and `Config::open_reader` compare the manifests byte for byte immediately
before they take the writer lock. A mismatch is refused without taking the lock, so a process
holding the stream is not disturbed and the caller learns that the stream is not its own, not
that it is busy. This is safe because a stream's manifest is written once, when the stream is
created, and nothing rewrites it: the comparison gives the same answer just before the lock as
under it. A missing, newer or different revision is refused before snapshot selection, replay,
`Start` or delivery. Startup returns `RunnerError::ManifestMismatch`
and offline reading `ReaderError::ManifestMismatch`. No new turn or SQL schema is needed.
Keep the original binary and configuration to read or finish an old stream. To upgrade
incompatibly, follow the [new stream procedure](#release-plan). Never stamp an old
manifest with the new revision.

**Proof.** The [replay fixture](../../rust/crates/node-app/tests/fixtures/replay/README.md)
keeps a manifest, inputs, exact outputs and final state, and fails on divergence under the
same revision. A PostgreSQL test tries matching, unstamped and differently stamped streams
with the same build, both from genesis and with a snapshot at the head. Only a match
resumes. The refused stream's end, snapshot and obligations stay unchanged. State
migration remains separate.

### H. Fetch a longer daily window

**Released in v0.6.0.** The [data client](../../rust/crates/connector-client/README.md#history) allows
`MAX_HISTORY = 500` expected bars per stream. The standalone default is zero and `node-app`
requires at least one. Both validators use `MAX_HISTORY`. A strategy keeps its own
observations. For example, a crossover with `slow = 200` needs 200 closes to establish the
comparison and another to detect a crossing. Increasing strategy state alone cannot fetch
them.

The newest requested missing dates after the restored close are split into disjoint ranges
of at most 100 expected bars per request, and each answer stays bounded at 64 KiB. The
calendar, contract checks, pacing, retry policy and one catch-up deadline apply to the
whole batch. All ranges are validated before anything is emitted. A missing date, malformed
page or exhausted deadline faults the batch. The combined result goes through the existing
catch-up path oldest first, with continuous sequence numbers and just one recovery in the
next generation at the end.

**Proof.** A fake connector serves 100, 101 and 500, 501 is refused, and a broken second
page gives no input. On PostgreSQL a node restarted after the 100th committed bar of 201
admits the same closes and the same final recovery as an uninterrupted run. This proof
does not compare strategy state or check that no decision is made on a non-current bar. The strategy still
sizes its state and decides when it has enough observations. No extra history store or
intraday source is required.

### P1. Define the data event

**Released in v0.6.0.** [`contracts`](../../rust/crates/contracts/README.md) encodes
and decodes `Event::NodeData(NodeData)` as `node.data` version 1 with a closed `data.kind`.
The wire types are independent of `node` and the engines. A stream key names
the market source tag, instrument and kind, including the interval id for bars.

| Output of `Fact::Data` | Wire kind | Contents |
|---|---|---|
| `Admitted` | `admitted` | Stream key, revision, generation, sequence, event and receive times, observation value, continuity, freshness, defects and optional inclusive missing range |
| `Refused` | `refused` | Actual source tag, instrument, whether known, optional generation and sequence pair, refusal reason |
| `Quality` | `quality` | Stream key, freshness, remaining defects and optional inclusive missing range |
| `Recovered` | `recovered` | Stream key, new generation, baseline sequence and cleared defects |

For a daily bar the event time is the close. The observation includes open time,
open, high, low, close and volume. Quotes retain optional bid and ask price and
quantity pairs. Trades retain price, quantity and aggressor. Prices and sizes are
exact decimal strings. Observation times are integer Unix nanoseconds. Codes have stable names. The envelope's
`occurred_at_ms` is the record's processing time in Unix milliseconds. Its `source`
is the publisher, distinct from a market source.

**Proof.** [Wire fixtures](../../rust/crates/contracts/tests/events.rs) round-trip each kind,
including a fractional price, a missing range and a refusal without a position.
They cover unknown versions, unknown kinds, missing required fields and earlier events.
Consumers matching `Event` exhaustively need a new arm.

### P2a. Commit the publication with the turn

**Released in v0.6.0.** With publication configured, `store::Committed` selects
the four outputs above for destination 3. Commands keep destination 1 and notices 2.
Inputs, revision selections, bare-value rejections and other facts stay on their
existing paths. Each selected output gets its own row, including a quality change
on a timer and both the admission and recovery of a baseline.

The writer calls `PostgresJournal::open_publishing` with `Publication::new` and the
configured publisher. Its [mapping](../../rust/crates/node-app/src/store/publication.rs)
decodes the stored output as `OutputData<CommandData>`, applies the same selection rule
and returns the event on the configured subject. Defects appear once each in a fixed
order. A mismatch or failed mapping returns `None` and the append fails with
`InvalidObligations`. The turn, end, any inbox receipt, obligations and one outbox row
per selected record commit together. The journal marks these obligations projected.
Only the relay owns their progress.

**Proof.** [PostgreSQL tests](../../rust/crates/node-app/tests/publication.rs) compare
the outbox with the journal for history, a refusal, a missed bar and recovery. They
force a bad mapping after a valid one, verify rollback of every write, resolve a lost
commit reply and retry without a second row. Reopening refuses enabling, disabling or
rerouting publication. The unpublished path keeps its empty outbox and unchanged
replay fixture. P2b delivers the rows.

### P2b. Run the relay and define what a reader sees

**Released in v0.6.0** for the data-only profile. The
[crate guide](../../rust/crates/node-app/README.md#data-publication) covers its use.

Enable the existing `publication` section on both data-only entry points. Require the
relay grants, a separate relay pool on the same schema and a JetStream stream that
captures the destination and excludes **all** inbound subjects. Check the converse too.
The full profile's durable consumer reads its entire stream. Validate credentials and
connections at startup, failing startup on connection failure. Prove that the relay
reaches the writer's database on the same running server: on the writer session that then
opens the journal, take an advisory lock and require the relay to find it taken. Names
and ids are also those of a copy. Never fall back to
local-only mode. Start [`outbox::Relay`](../../rust/crates/outbox/README.md) after
`Start`, including for rows owed before this run. Finish the current cycle within
the shutdown budget or leave uncommitted marks for recovery.

- The relay publishes in journal order for one stream. Positions can skip because
  only selected outputs travel. There is no order across streams. A quality change
  or a refusal carries no new price. Readers need the admission to obtain the bar.
- Delivery is **at least once**. Use `event_id(stream, seq)` (32 hex digits, a hyphen
  and the decimal journal position) as both envelope id and `Nats-Msg-Id`. Wait for
  JetStream acknowledgement before marking sent. A lost reply or crash before the
  mark commits can repeat a whole batch. Deduplicate by id in the transaction applying
  each effect, even beyond the broker's duplicate window.
- During a broker outage the writer keeps committing locally. Retry the oldest unsent
  row with capped backoff. In a full run, loss of the inbound connection separately
  triggers the F2 gap path. At the default 20 failures the row parks and blocks all later
  rows in that outbox, including other streams. Expose coded overdue and parked
  indications via `Status`, without broker error text. They come from `Relay::stall`, which
  reads the oldest unsent row against the relay's budget and attempts. The alert hook alone
  is called once per row, so it would miss a row that parks later or before a restart.
  Repair the destination and [reset the parked row](../../rust/crates/outbox/README.md#how-it-works)
  to resume. Restart alone preserves attempts. Backlog places no trading hold.
  A relay task exit remains a supervision failure.

**Proof.** The [relay tests](../../rust/crates/node-app/tests/relay.rs), on PG and JS stop
the broker mid-run, commit two more observations, restore
the link and compare delivered ids and order to the journal. Lose an acknowledgement
and restart after publish but before settlement. Force a retry outside the duplicate
window and count one consumer effect. Exercise parking, alert, restart and reset.
No input publication, backfill of old streams or automatic hold is part of P2.

## What the full profile adds

F2 to F6a connect the adapters and the production chain in `node-app`. F6b, which adds sending,
is not built.
One owner still drives the runner and writer. The engines decide what an input means.
The adapters can supply inputs and carry committed outputs, never grant permission.

### F1. Merge local and broker inputs

**Released in v0.6.0** in `node-runtime`. `node-app`'s full profile uses it since v0.7.0.

Add `Bridge::turn_with` and `Bridge::wait_with` taking the runner and a mutable local
`Arrivals`. Keep `turn` and `wait` for broker-only callers. Rotate between ready local
inputs and the bridge's one held delivery. Keep the existing rotation within local
sources. Poll gaps independently even at full ingress, propagate either permanent end
latch and wake on either source or send results. The driver still waits separately
for the next timer deadline.

Only the bridge drives turns while attached. Keep the message, receipt and source key
through retries and unrelated timer, local or dispatch turns. Commit the original bytes
and receipt with the translated input, disposition and outputs. Acknowledge only the
matching committed key or its recorded original, including `NotApplied`. A shutdown
that leaves a receipt unacknowledged relies on redelivery.

**Proof.** Extend the in-memory bridge tests with simultaneous ready sources, a full
queue, timer, send result, gap and permanent loss from either side. Fail an append,
cancel a wait and redeliver. Assert both sources progress, no unrelated commit
acknowledges the message and the matching receipt admits it once. F2 adds transport.

### F2. Admit venue facts and signed messages

Connect `NatsBroker` and `FactsInbound` to one durable consumer with one outstanding
delivery. Require broker permissions exclusive to each publisher's subject tree.
Match subject to tag and check the envelope source before choosing a translator.
Use the existing `facts` settings and expose a permanent reader loss via
`Status::source_ended`. No new caller-supplied decoder is needed.

| Translator | Journal input | Evidence to inspect |
|---|---|---|
| `connector_client::order_event_input` | Version 2 order events as `Input::Venue`, version 1 `order.fee` as `Input::Accounting` | Order changes, fills booked by portfolio, reservations adjusted by risk, fees or refusals |
| `approval_input` | `Input::Approval` | Approval decision, recheck or refusal |
| `operator_input` | `Input::Operator` | Holds, queries, cancels or operator refusal |

Restrict the connector to the configured accounts, instruments and cash currencies.
Bind its tag for fees on each book. Park bad bytes, unsupported versions, unknown or
wrong publishers and session or login messages. Commit `LifecycleInput::InputFault`
and its halt and notice before resolving parking and acknowledging. A recorded id
with different bytes stops the runner and is parked without acknowledgement.
Liveness still comes from the Unix session.

**Proof.** Feed simulated fills and fees through a fake inbound, then through JS and
PG. Restart after commit before acknowledgement. Check one receipt per original
delivery, one booking per fill and no second debit for the same fee under another envelope id.
Exercise wrong subject, wrong currency, poison, conflicting bytes and recovery of
unresolved parking. Disconnect and then end the reader. Check journalled gaps and
the permanent block on placements until restart. F3 supplies real signed requests.

### F3. Serve both signed endpoints

Supervise `approval-http` at `POST /approvals` and `operator-http` at `POST /commands`
on separate loopback listeners. Reuse the validated distinct keys, principal tags,
scopes, subjects and publisher credentials. Give each endpoint its own `NatsPublisher`.
Read pending approval ids, terms and scopes from committed approval facts in the audit
projection. The endpoints verify signature, nonce, freshness and permitted scope.
HTTP success means JetStream confirmed storage. Only F2 admits the request and only
controls judges roles, expiry and current state. Keep HTTP exchanges out of the journal.

**Proof.** With recording publishers, refuse a changed signed body, stale timestamp,
reused nonce and disallowed scope before publication. With PG and JS withhold the
publish acknowledgement and require no HTTP success. Redeliver a valid decision and
check one effect. Deliver a release after expiry and one from a principal without the
role. Expect `OperatorRefused` and unchanged holds. F6 tests successful activation.

### F4a. Drive read-only queries

Start `QueryClient` with the configured contracts, instruments, cash currencies and
clock. Pass every committed `Fact::VenueQuery` through `VenueQueries::ask`, including
while halted. Take queries directly from the released turn. A watch of the latest
position can skip intervening turns. Poll answers as local `Input::Venue` under
`node.query_source`, retaining ids and observation cutoffs. Let execution and portfolio
record reconciliation, book reports, differences and holds.

Expose `QueryLoad` and the last coded `QueryFault` through status. Notify watchers on
increases in `limit_reached` or `faults_lost`. Keep draining answers and faults even
when idle. The configured limit bounds concurrent reads. Waiting queries can accumulate.
A timeout, dropped part or failed lookup supplies no absence proof.

**Proof.** Compare `SimOrders` with a fake HTTP connector on multipart reports and
lookups. Commit consecutive questions on PG, saturate the limit and check all ids,
load and fault reporting. Omit a report part and fail a lookup. Neither may establish
agreement. Accept `CommandNotFound` only with configured final absence and test that
an observation earlier than the unknown outcome cannot settle it. F4b handles crashes.

### F4b. Recover queries without repeating commands

After restore and committed `Start`, use the execution partition's tracked orders and
issued command ids to reconstruct unresolved command lookups. Include places still
awaiting acknowledgement and unknown places and cancels. Let the dispatcher return
outstanding delivery obligations as unknown through the normal turn first. Coalesce lookups by command id so a new query from that
turn is asked only once. Reissue reads with the original scope, command and client order
ids. Journal the new answers through F4a. Never run external calls during replay.

Do not continue a partial report with new rows from a different cutoff. Require an
operator to request a fresh report per book, waiting for both comparisons to finish
before the next request. Execution compares one report at a time.

**Proof.** Crash before asking, after asking and midway through a report. Restore
from PG with and without a snapshot. Check the simulated venue sees the outstanding
lookup, no resolved lookup and zero repeated commands. A partial or pre-restart report
cannot release startup. No new public API, automatic report scheduler or resend.

### F5a. Open the books and adopt existing positions

Use the manifest's `portfolio.books[].opening_cash` once at genesis. Check unique
books, currency scales, representable amounts and capacities with `PortfolioState`.
Start flat. Include even a zero balance for currencies needed by movements. Opening
cash is a starting balance, never a deposit input.

For configured `adoptions`, use `accounting_file::read_adoptions`, the reader behind
`AdoptionsSource::start`, to validate the entire file against a scratch book and
the selected instruments. Check each owner against its registered account and
instrument. Bind the ordered terms to the stream by including a SHA-256 digest of
the canonical adoption inputs in the full manifest.
Since v0.7.0, loading a configuration with `adoptions` reads the file.
Compute the digest there and retain those same rows for admission. Keep the opening
file with the configuration for reopening and offline reading. A changed opening
requires a new stream.

After `Start`, before ordinary arrivals or any release, drain the finite source in
file order as `Input::Accounting`. Each evidence id and numbered part identifies
up to seven FIFO lots. Require an applied `Fact::Adoption` or an identical duplicate
for each part. Stop opening on conflict, other refusal or a failed turn. Portfolio
adds lots without spending cash or booking a fill. Risk attributes only owned lots.
Reconcile quantities against venue reports. The operator must verify costs separately.

**Proof.** On PG refuse malformed cash, an unregistered owner, an off-grid lot and a
bad final row before admitting any part. Interrupt a holding of eight lots between
its two commits. While still opening, redeliver in order and check one duplicate,
eight lots, one total attribution and unchanged cash. The saved `startup_released`
flag closes adoption forever on first startup release. Skip the file's admission
after that, even though a restart places another startup hold. Test changed terms
and a late adoption. F5b handles ongoing files.

### F5b. Follow movements and classifications

Join `MovementsSource` and `ClassificationsSource` to local arrivals after opening.
Use the runner's clock. Bind each source tag to its book and permitted kinds. Add
coded file faults to `Status`. A bad file or row reported only by the reader is
outside the journal. Record each admitted accounting input and the resulting
movement, conversion, refusal, report difference or hold as applicable.

A conversion changes both currencies atomically. The source retains future movements
until effective. A classification supplies evidence that a foreign execution is
excluded or pre-adopted. It books nothing and cannot excuse a cash or position difference.
Restart readers from their files. The restored book decides duplicates and conflicts.

**Proof.** On PG advance time through a future movement, repeat a conversion after
restart and change a used id. Check the balances and refusal evidence. Classify a
foreign execution in a simulated report and leave a cash difference. Agreement must
still fail. End a reader and check its terminal fault. This slice adds no general
correction input or statement importer.

### F6a. Run strategies in shadow

Add `start_full<S: Strategy>` and `start_full_with_poster` accepting the configuration
and `Vec<Implementation<S>>`, with the same notice binding rules as today. Return a
running handle with `status` and `run_until`. Keep the data-only signatures so
`start(config, vec![])` still infers its types. Reuse `Config::compose` and the
existing registration checks. Require one venue, at most 16 books, matching contracts
and baseline risk policies. Apply the [account restriction](#prerequisites-for-trading).

Accept only `shadow` with `read_only`. Use the real query path and only `ShadowOrders`
for dispatch. The same production chain processes bars, strategy callbacks, approvals,
holds, risk reservations and execution. Record order facts, refusals, evidence, notices
and committed commands. A withheld place returns as `DeliveryCheck(ShadowWithheld)`
in a later turn. Execution closes it as never sent and risk releases the reservation.
Cancels return `NotSent`. There is no command transport or runtime mode switch.

**Proof.** Reject missing or mismatched implementations and write access. Run the
[refusal tests](#proof-before-a-place-leaves) on PG and JS. After valid reconciliation,
approval and release, drive a strategy with a bar. Check the command, withholding,
freed reservation and zero connector command requests, including on a cancel.
Crash before withholding commits and verify recovery treats the owed record as unknown.
F6b alone enables sending.

### F6b. Send through the guarded connector

Allow `node.orders = send` only with `orders_client.access = read_write`. Require the
client and execution to agree on venue behaviour. Before starting, require
`OrdersClient::connect` to confirm that access at `GET /v1/access`. Fail closed on
a mismatch or failed check. Use that client as the dispatcher's only orders port.
No caller gets the client or can substitute a guard.

After commit, run `Production::dispatch_guard` against the record, current committed
views, send time and stop latch. Call the port immediately on eligibility, with no
intervening turn. A guard refusal comes back as a journalled `DeliveryCheck`.
The connector gets one `POST /v1/commands` with the original command id as idempotency
key. A successful call is evidence of transport only. Journal `VenueFact::CommandDelivery`
for a call, then process venue acknowledgements, fills and fees through F2.

A lost answer or failed send task means unknown. Even `NotSent` and an owed record
left at restart take the conservative path through `DeliveryFailed`. Keep the
reservation, halt the affected account and look up the command through F4. A late
fill can still settle it. Never resend a committed record, even if the connector
advertises idempotence.

**Proof.** Run the same strategy and inputs as F6a on a fresh stream with PG and JS.
After the checks below, expect one matching request. Lose the answer after the
simulated venue acts, restart, recover the fill by lookup and redeliver it over JS.
Assert one booking, one fee, no second send and no premature release. Also test a
crash after command commit before the call. Order modification and retries remain
outside the profile.

### Proof before a place leaves

Run each case from a passing fixture, changing one condition at a time. Check the
startup error or journal evidence and **zero placement calls** at a recording port
in memory. Repeat externally reachable cases at the test connector in F6b. Test
changes to immutable settings such as a rule version with mismatched views in the
guard tests. In shadow, also check whether clearance reached withholding.
A refusal before staging produces no place command. A guard refusal after staging
leaves the committed command and records its disposition in a later turn.

| Boundary | Refusal tests and expected evidence |
|---|---|
| Startup | Omit a strategy, mismatch access in either direction, contradict venue guarantees or return read-only access to a send client. Startup fails before dispatch. |
| Reconciliation | Ask for startup release before a report, with one book missing, with an old cutoff, incomplete rows, differing positions, a pending or mismatched execution comparison, or an unknown order. The hold stays. Require fresh agreement by both engines on the same request per book after the hold. For a failed turn also require reports requested strictly after that failure. |
| Activation | Omit the connected reading since start, healthy audit reading, usable or closed reference, or a required activation grant in turn. Each blocks startup release. Break audit health after activation and check the audit hold. |
| Operator | Try an expired, unauthorized or wrongly targeted release. Place two distinct holds and release one by source, scope and reason. Verify the other still blocks the affected scope. Neither readiness nor reconciliation issues a release. |
| Liveness and gaps | Drop the session, reconnect, then present a report requested before or at reconnect. Keep the session hold until a later reconciliation and authorized release. Repeat for a gap using the last gap time. End the broker reader and verify even a release cannot clear the running process's stop latch. |
| Risk | Exceed a limit, exhaust reservation capacity, or propose an increase under reduce-only. Check refusal evidence or a failed turn and fault hold on exhaustion. Break an exposure cap while approval waits and require the breach to withdraw the request; move the price out of the collar while it waits and require a failed risk recheck on grant. |
| Controls | Deny, omit or expire per-order approval. Cross a session entry cutoff or lose a required price. Apply a halt before command release. Verify no clearance survives a failed barrier. |
| Dispatch | After staging, invalidate the reservation generation, rule, instrument or book revision, change the order, let approval lapse, expire the command, lose calendar coverage or let the reference go stale for an increasing order. Inject a restriction even if later lifted. Check the guard's rejection code in each case. |
| Runtime | Leave the append unresolved, move the clock behind, or request shutdown. No dispatch starts. Restore any unsettled command as unknown. |

The positive control reconciles every book, obtains the required activation grants,
releases each eligible operator-controlled hold with a fresh authorized command and
submits an in-session order with a current reference. Grant any per-order approval
against the resulting request. Risk must pass and reserve, controls must clear it and
execution must stage the same terms. Dispatch verifies those proofs. It does not
rerun the risk calculation. Test a still-staged, unexpired **cancel** separately.
A halt or gap permits it through the guard. An expired cancel fails, and so does one that
execution no longer holds as staged; the state of its order alone does not fail it.
Shadow never sends either.

### Prerequisites for trading

The [remaining work](../architecture.md#not-built-yet) limits which configurations
can safely use this first full profile.

- **Attribution for each account** is required before one strategy can trade the same
  instrument across accounts. Today risk attributes by strategy and instrument.
  For F6a and F6b reject registrations spanning multiple accounts and test that
  refusal, including an attempted reduction against another book's adopted lots.
  Separate single-account registrations can share a node. A risk rule binds the scope it
  is written for: a long-only rule of the node counts the node's whole position in an
  instrument, so with several accounts on a node it does not keep one account from selling
  what only another account holds. Give each account, or each strategy, its own rule.
- **A broker connector and gateway** must exist for real delivery. A user can supply
  one behind the shipped contracts. Require compatible client order ids, the liveness
  link, complete account reads and publication of missed executions and fees after
  reconnect. The operator must check id limits until the library can check them.
  A bundled connector, translation of session and login envelopes, other feeds, FIX
  and additional transports can wait. The simulator proves the composition only.
- **Booking a trade made by hand** can wait only for accounts where outside trades
  do not change tracked positions. Start with known cash and holdings and map all
  held contracts. Require reliable execution times and fees already effective
  on arrival. Use cash movements for credits. The source holds future file rows.
  Generic time bounds, deferred connector fees, rebates, statements and corrections
  can wait because discrepancies and incomplete reports prevent agreement.
- **Periodic or start-up reconciliation** and a report timeout can wait while an
  operator requests each report. An incomplete report never grants permission.
  Explicit holds, conservative unknown outcomes and one-shot sends also let hold ids,
  proven non-delivery, resends, modification and a second risk calculation wait.
  Strategy callbacks confer no permission, so a pre-callback check, configurable
  subscriptions, reservation notifications and a dedicated fill callback are
  independent work.
- **State and capacity migration** can wait if the operator sizes the books, ledgers
  and snapshots up front and can open a fresh stream. A failed turn stays recorded.
  Resolve the underlying difference before release. Richer failure codes, rejection
  text, hot loading, compaction, batching, metrics, publication holds, audit input
  publication, faster execution and backtest extensions add no required evidence.

### Release plan

v0.6.0, v0.7.0 and v0.8.0 are released. The last row is a proposed release. Publish a journal compatibility statement for
**every** release, including patches. Name the replay revision, which earlier streams
can be read and resumed, schema steps and snapshot compatibility, any changes to
record counts or limits and the upgrade and rollback procedure. Verify those claims
with the R fixtures before tagging.

| Release | Slices | Existing journals |
|---|---|---|
| v0.6.0, released | R, H, P1, P2a–P2b, F1. Data-only with optional publication | First stamped revision. Refuse all unstamped v0.4 and v0.5 streams, even at a snapshot head. Keep their matching binaries. Document the new event variant and relay grants. |
| v0.7.0, released | F2–F5 including both query and accounting steps, then F6a. Full shadow | Revision 3, as in v0.6.0: a v0.6.0 data-only stream with a matching manifest resumes. Full shadow starts a new stream. |
| v0.8.0, released ([book-gaps design](book-gaps.md#two-boundaries)) | D1, D2, C1–C2, E1, A1–A2 | Revision 4. Streams at revision 3 are not resumed: a new stream is started, even for a shadow run. |
| v0.9.0 | F6b. Explicit live delivery; B1–B3 (revision 5) beside it or after it | Preserve compatible data-only and shadow streams of revision 4 (5 once B ships) in their original modes. Streams of revision 3 are not resumed by v0.8.0 or v0.9.0. Send always starts a separate stream. |

If replay changes, bump the revision and require a new stream even where this table
expects compatibility. A change to history, publication, strategy, mode or another
manifest value also requires a fresh stream. For a compatible restart restore the
latest valid snapshot and replay the suffix, or replay from genesis. Restore input
cursors, timers, strategy bytes, reservations, holds, approvals, order ids and ledger,
book balances, FIFO lots, accounting identities, waiting fees and report state.
Resume durable receipts and delivery progress from PG. Require fresh startup evidence.

**New stream procedure.** Halt new placements, settle old obligations and reconcile
working or unknown orders with the original version. Close out outstanding orders
before switching, since adoption transfers only positions. Stop the node and preserve the old
journal and its configuration. Choose fresh stream and manifest ids, identify the
new build and avoid reusing command or client order ids. Isolate the new inbox and
consumer from old deliveries. Set opening cash and adopt verified holdings as of the
same cutoff. Reconcile again before release. Rolling back means returning to a
compatible binary and journal with reconciled books. Never splice histories or edit
stored manifests.
