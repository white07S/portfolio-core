# A library to run a node

**Design only. This library and its example are not built.** See
[the adapters and their ports](../architecture.md#the-adapters-and-their-ports) for what ships today.

A program that collects bars and a program that trades on them both need to restore a journal,
drive the same engines and deliver what each turn commits. Put that work in **`node-app`**.
Strategies are Rust code linked by the caller. A library lets each caller build a short program
with its own strategies and use one configuration document to choose which parts run.

## What the caller supplies

This is the proposed shape of an async `main` on Tokio. For data only, `strategies_for`
returns an empty list.

```rust,ignore
let config = node_app::Config::load("node.json")?;
let strategies = strategies_for(config.registrations())?;
let running = node_app::start(config, strategies).await?;
let status = running.status();
running.run_until(shutdown_signal()).await?;
```

`Config::load(path)` reads the file and passes its bytes to `Config::from_document(&[u8])`.
A program that assembles instruments and calendars in memory can call
`Config::from_document(&serde_json::to_vec(&document)?)?` directly. Both paths use the same
strict decoder and validator and return the same opaque configuration. Decode directly from
JSON bytes so a duplicate key cannot disappear into an intermediate map. Resolve relative
file references from the process working directory in both cases.

The caller constructs one implementation per registration in ascending tag order, using
the registered parameters. As in
[`Production<S>`](../../rust/crates/node/README.md#the-production-chain), use an enum for several
kinds. The library supplies an uninhabited strategy type for the empty list. Each caller-supplied
entry pairs the strategy with its tag, implementation name, version and state schema version.
`start` checks these against the registrations before opening a stream.
Missing, repeated or extra implementations are errors. Linking a strategy cannot enable it.

`start` builds the default HTTP notice destination. A caller that needs a different document
or transport calls `node_app::start_with_poster(config, strategies, poster)` with its own
[`NoticePoster`](#notices). Both use the same builder and return after restore and assembly.
`run_until` drives the node until the caller requests shutdown or a fatal error occurs.
The caller can watch readiness and coded faults on the status receiver. It gets neither
a handle to the orders port nor a way to assert that a check passed.
Keep Tokio, SQL and transport dependencies in this outer crate, outside the decision turn.
Neither the engines nor `node` nor `node-runtime` depends on it.

## One document, two profiles

The profile follows from the document. There is one builder and one turn loop. No build feature,
separate data runner or live switch at runtime selects a different chain.

- **Data only.** Require the common settings below, empty `strategy.registrations` and the
  default `node.orders` value of `shadow`. Omit the orders client, inbound broker, signed
  endpoints and accounting files. Optional `closes` adds a second source. With `publication`
  absent, PostgreSQL is the only external service the example needs.
- **Full.** Add registrations and the `orders_client`, `facts`, `approval` and `operator`
  sections together. The inbound broker and signed endpoints require JetStream even if
  outgoing data publication is absent. Add `movements`, `adoptions` and `classifications`
  independently. Start with `shadow` and read-only queries. Require **both**
  `"orders": "send"` in `node` and `orders_client.access` set to `read_write` to send.
  Reject incomplete combinations, write access in shadow, and sending without a strategy.
  Until the full profile ships, validate its examples but refuse to start it.

### Configuration contract

Use strict JSON. Reuse the [settings schemas](../../README.md#configuration) for each engine and
adapter. Compose the individual section types, since the aggregate `ConnectorClientSettings`
requires an orders client even when only bars and liveness are wanted. Validate all sections,
including optional ones when present, before starting tasks. Report the key of a duplicate,
unknown, malformed, out-of-range or contradictory setting without printing its value.

The new schema owns the following settings. Examples here illustrate the proposed values.
The generated reference and complete example files will be authoritative.

- **Identity and inputs.** Require `node.stream` and `node.manifest` (distinct 16-byte ids,
  for example arrays of sixteen 1s and sixteen 2s), `node.build` (nonempty linked build id,
  e.g. `example-1`), `node.instruments` and `node.calendars` (nonempty arrays of versioned
  definitions, e.g. one ACME equity revision and a calendar with one daily bar schedule).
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
  Apply the broker transport checks of `facts-nats`. Use the relay's existing retry and
  parking defaults. Until the relay ships, reject startup with this section present.
- **Notices.** Require exactly one destination even with no strategies. Use the existing
  `notify` section for `start`. Omit it for `start_with_poster`, where the caller supplies
  a configured destination. Reject a missing or double binding before opening the journal.
- **Liveness.** Require `session`. The optional `node.session_peer_uid` is the connector's
  numeric Unix user id (unsigned 32-bit, e.g. 1002). It defaults to the node's effective uid.
- **Supervision.** Require positive integer seconds for the full audit check interval and
  shutdown deadline, e.g. 3600 and 30. Require `projections-postgres` with both the current
  projector and audit enabled, the full audit kind set and a positive maximum lag. Refuse
  disabled settings even where the standalone adapter defaults to off.

As for the other crates, generate `config-schema.json` from the settings types and test equality
in CI. Give every leaf a type, meaning, default or required condition, and example. Extend
[`just config-reference`](../../scripts/check_config_reference.py) to cover the new section
and check the generated settings pages. Keep the [all-options example](../guides/example-manifest.json)
for coverage. Separately load the minimal and full files through the real validator in CI,
including negative cases for profile dependencies and secret handling.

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

Issue the controls emitters once. Build `Production::try_new` with that bundle and the reserved
monitor tag, and `Node::try_new` with `Production::subscriptions()`. Always wrap the release
handler in `Dispatcher` with `Production::dispatch_guard`. No setting replaces the chain, skips
a barrier, clears a hold or sends directly.

The first committed `Start` places the startup hold. The runner then becomes live for inputs.
[Production's subscriptions](../../rust/crates/node/src/production.rs) deliver market, timer
and lifecycle inputs to data. [Its data handler](../../rust/crates/node/src/production/trading.rs)
calls `data_engine::check` at start and on the data timer, `admit` for observations and
`recover` for a new baseline. None of those calls tests trading state. An accepted bar, a
refusal, a missed bar at its deadline and a recovery therefore still yield journal evidence.
With a second stream the price comparison detector can report disagreement too. No engine
change is needed.

In data only there is no strategy to propose an order and no operator input to release the hold.
The manifest excludes a trading journal. A halt alone would still allow cancels, so even here
use [`ShadowOrders`](../../rust/crates/node-runtime/README.md#shadow-running) with the
dispatcher's capacity. It holds no transport. A placement is withheld, a cancel or modify
returns `NotSent`. **No order command can leave the node.** Data reads, the liveness session,
notices and any configured publication still use their respective links.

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

One task owns the runner, writer and dispatcher. Follow the
[adapter acceptance loop](../../rust/tests/adapters/program.rs) for the ports and the
[production tests](../../rust/tests/production.rs) for the chain. Leave the tests' permissive
guard, manual prerequisites and in-memory delivery lists in the tests.

1. Merge local `Arrivals` round-robin with bounded queues. Forward gaps and permanent source
   loss even when ingress is full. Start `DataClient` with the restored generation, sequence
   and last close of each stream, its revisions, calendar and the runner's clock. Let it
   fetch missing history oldest first and end with the recovery. Start `ClosesSource` from
   restored data when configured. Its independent tag may never be a pricing reference.
   Require a matching second stream and `cross_source_price` detector for comparison.
   Feed `LivenessClient` session changes and the audit monitor through the same merge.
2. In the full profile include query answers and accounting inputs. Broker deliveries need
   [`Bridge`](../../rust/crates/node-runtime/README.md#inbox-admission) to hold a receipt,
   commit and acknowledge, including parking poison and stopping on conflicts. Extend its
   internal feed to take local arrivals alongside the one broker delivery, preserving the
   existing methods for broker-only callers. Give both sources fair turns and propagate
   both gap paths and end latches. Never let a separate call to `Runner::turn` consume a
   queued delivery behind the bridge's back.
3. Drive turns and dispatch until idle or blocked. On idle wait for input, a send result,
   a timer deadline, supervisor work or shutdown. Back off on a retryable append or a clock
   behind the journal. Leave unknown commits to the runner's read-back procedure. Stop on
   a stopped runner or lost writer session. Only a fresh restore can resume.

## What leaves the journal

The release handler assigns one destination per selected output before append. Use distinct,
stable ids for publication, notices and commands. The dispatcher alone assigns commands.
On commit, wake the delivery tasks. Loss of a wake-up must cost at most a polling interval.

### Optional publication of data facts

Without `publication`, use `PostgresJournal::open`. Journal the same data facts and assign
no publication obligations. Skip the relay connection and the data publisher.
The [journal](../../rust/crates/journal-postgres/README.md#delivery) fixes the choice on
first open and refuses a change on restart.

There is a missing wire contract. [`contracts::Event`](../../rust/crates/contracts/src/events.rs)
has no bar or quality event. Add `node.data` version 1 for the production data facts
`Admitted`, `Refused`, `Quality` and `Recovered`. Use a closed variant per kind, carrying
the corresponding fact's fields, with decimal text for amounts and integer nanoseconds for
bar times. When configured, publish precisely these outputs in either profile. Other records
stay available in the journal. Keep the wire types independent of the engines.

For that destination use `PostgresJournal::open_publishing` with a pure mapping from the
stored output to that event. A mapping failure fails the append.
The outbox row commits with the turn. Only `outbox::Relay` publishes it, in order, to a
JetStream stream disjoint from all inbound subjects. Consumers deduplicate by the event id
derived from stream and sequence even after the broker's duplicate window. Report parked
rows through the relay's alert hook. They block later publication without placing a node hold.

### Notices

At startup and between turns, page through `Deliveries::pending` for the notice destination.
It returns positions only. Add a bounded lookup in `journal-postgres` for the committed turn
containing a position, verify its framing and decode with `node::decode_turn`. Check the
selected output is a notice. A missing or mismatched record is a store error.

Define `NoticePoster` in `node-app` with one async operation,
`post(&self, at: NoticeAt, notice: &Notice) -> Result<Posted, PostError>`. Reuse the
position and outcomes from [`notify-http`](../../rust/crates/notify-http/README.md).
Implement the trait for its `Notifier` in `node-app` by delegating to `Notifier::post`.
A custom poster may encode another document. It must bound each attempt, preserve
`notice_id(at.stream, at.seq)` as the idempotency key and return only a coded error on
failure. The default sends the key in the body and the `Idempotency-Key` header.

Hand one notice at a time to a separate task. Keep the writer with the runner, free to
commit while the post waits. Pass `NoticeAt { stream, seq }` unchanged on every attempt.
Only the writer settles `Progress::Acknowledged`, on `Delivered` or `BelowMinimum` (filtered
without sending). A suppression would require a later turn. On any failure leave the
obligation pending and retry with capped backoff. A crash after success but before
settlement can repeat the post. The receiver deduplicates by the same key.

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

## What the full profile adds

**Orders and queries.** Require one venue across session, books and execution and at most
16 distinct books. Check each registration against the books, instrument definitions,
contract mappings and baseline risk policies. Require matching venue behaviour in execution
and the client. Before sending, `OrdersClient::connect` must also confirm write access at
the connector. A mismatch fails startup. Keep `ShadowOrders` in the full shadow run.

Use the [guarded dispatch path](../../rust/crates/node-runtime/README.md#dispatch) in both
cases. The runtime checks committed state, time and the stop latch immediately before the
call. The order id and command id survive delivery. A transport success says nothing about a
fill. A lost answer, a panicked send task or a command owed across restart may mean the venue
acted. Let the runtime and execution engine record uncertainty and keep the reservation.
Never send an old record again.

For each committed `Fact::VenueQuery`, call `QueryClient::ask` through `VenueQueries`,
even while halted. Track the command or report request id. Poll each answer part into the
merge as `Input::Venue` under the query tag, retaining its observation cutoff where carried
by the fact. Drain `QueryFault`, report lost faults and notify on increases of
`QueryLoad::limit_reached`. A timeout, dropped answer or inconclusive lookup proves no
absence. Only the client's configured final absence proof counts. After a crash reissue
outstanding read-only command lookups by their original ids. Obtain a fresh report by
operator request for each book in turn. Never infer agreement from a partial report.

**Signed inputs and venue facts.** Read pending approval ids, scopes and terms from committed
approval facts in the audit projection. Serve `approval-http` and `operator-http` on separate
loopback listeners. Bind distinct keys, principal tags, scopes, publisher credentials and
exclusive broker subjects. Use `NatsPublisher` for each and acknowledge HTTP success only
after JetStream confirms storage. The endpoints verify signatures, freshness and scope.
They never call the node directly. Require configured principals with the roles to reconcile,
release, halt, cancel and grant the approvals the policy requires.

Bind `NatsBroker` and `FactsInbound` to one durable consumer. Route by authenticated publisher
tag with the envelope source checked. Use `approval_input`, `operator_input` and
`connector_client::order_event_input` with the permitted scopes, instrument set and cash
currencies. The last maps version 2 order events including fills and version 1 fees. Bind
the connector tag to each relevant book for fees. Park wrong publishers, undecodable or
unsupported events, including session and login envelopes. Liveness comes over the Unix
socket. Only the bridge acknowledges deliveries after durable admission or resolved parking.

**Accounting and activation.** Validate each `accounting-file` source's book, currencies,
tag and allowed kinds. Admit the finite, prevalidated adoption file in order during opening,
before accepting a release. Poll movements (including conversions) and classifications,
leaving future movements to the source and duplicate decisions to the book.

The library never requests release itself. An authorized, fresh operator release still needs
the [production evidence](../../rust/crates/node/README.md#the-production-chain), including
post-hold reconciliation and matching execution reports for all books, no unknown orders,
usable or closed references, a connected session, required activation approvals and a
healthy audit reading since start. An approval for an order still goes through risk's recheck.

## Migrations and row security

Stop the node, projectors and any relay. Run `node-migrate` with an owner connection
reference and the names of the runtime roles. It resolves the reference and calls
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

1. **Check the schema.** Run migrations separately before startup. The running process
   verifies the expected versions and needs no owner credentials or DDL rights.
2. **Restore.** Validate settings, bindings and strategy identities. Open the journal with
   the stream's publication choice on a dedicated Postgres session, acquiring its single writer lock.
   Construct the node and engines from the manifest with fresh emitters. Use
   [`node_runtime::restore`](../../rust/crates/node-runtime/README.md#lifecycle) with the
   runner's config. Load the latest valid snapshot or start at genesis, replay the suffix
   without delivery and fail on divergence. Preserve existing holds.
3. **Start.** Open the other connections, run the initial full audit check and construct the
   configured adapters from restored state. Bind listeners before reporting success. On
   failure tear down acquired resources in reverse order. Drive `Start` to an applied
   commit before admitting external inputs or dispatching. Start the delivery loops,
   including old obligations, and process monitor and session readings. A lifecycle turn
   recorded as not applied stops the runner.
4. **Report readiness.** The status receiver starts unready. Report ready once startup has
   committed, the selected tasks and listeners are running, the initial chain check passed
   and healthy audit and connected session readings have been applied since startup.
   Withdraw readiness on loss of either, a permanent source failure or shutdown. Report
   lag and delivery faults separately. A data-only node can be ready and halted for its
   entire life. Readiness grants no trading permission.
5. **Stop.** Withdraw readiness and stop accepting requests and new arrivals. Do not start
   another dispatch. Call `Runner::shutdown` with the deadline. It finishes a pending
   turn, records a waiting gap and commits `Stop`. Drain committed notices and any publications
   within the budget, then let the runner snapshot. Stop and join owned tasks, drop adapter
   handles and release the writer last. Report deadline, drain and snapshot failures.
   On timeout or writer loss recover as after a crash. Unacknowledged deliveries can return,
   unsettled obligations remain and orders already at the venue can still execute.

### When a source ends

Keep draining fault channels while the runner waits. Report codes without credentials or
payloads. Distinguish an adapter's own reconnect or read retry from replacing a dead task.
Never restart a dead source inside the same runner.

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

Ship a data-only Cargo example and a clone-to-run guide. Require the pinned Rust toolchain
and PostgreSQL alone. Show how to prepare an isolated schema and roles, set secret references,
run migrations and launch `cargo run -p node-app --example data_only` from `rust/`.
Omit `publication`. Include expected readiness, where to read the committed bars and projected
holds, and how to stop, restart and clean up.

Use `connector_client::fake::FakeDataConnector` for details, hours and daily bars, the
[session test acceptor](../../rust/crates/connector-client/tests/liveness.rs) for liveness,
a temporary closes file and a local recording notice receiver. Keep fake support in dev
dependencies. Make the example exercise the public API with a small checked file and
temporary fixture paths. No broker account or market session is needed.

Run it in CI with only PostgreSQL, using the [acceptance fixtures](../../rust/tests/adapters.rs).
Fail if the database is absent. Script history, a missing bar, recovery
and a notice retry. Assert the corresponding journal facts, startup hold, projection cursor,
audit chain, empty outbox, receiver deduplication and zero command requests. Restart on
the same stream and verify that fetches resume after the stored close and delivery resumes
without duplicate effects. Once publication ships, use a second test with a fresh stream,
PostgreSQL and JetStream to check the published events and their ids across retries.

## Maintainer decisions

| Decision | Proposed default | Reason |
|---|---|---|
| Crate | `node-app` | One place above the adapters keeps their dependencies out of the engines and reusable runtime. |
| Migrations | Explicit `migrate` library call, also offered as `node-migrate` | Callers can supply the owner connection. The writer never needs the owner's privileges. |
| Publication | Omit `publication` | Bar collection and quality checks need no broker. |
| Notice destination | `notify-http` via `NoticePoster` | A caller can change the document or transport without owning delivery progress. |
| Health route | None. Expose a status receiver. | The embedding application can choose how to serve it without opening another listener. |

## Implementation slices

Each row is one issue. PG means PostgreSQL and JS means NATS with JetStream. Connector tests
use fakes. A dash means no dependency or no external service. Files are relative to
`rust/crates/<crate>/` unless they start with `/` (repository root). Braces list files
with a common prefix. Keep unit tests in the named modules unless a test file is listed.

### First data-only release

**D12 is the release point.** It needs neither a broker nor any later slice. D3, D4 and
D9 can proceed together after D1. D6 owns the shared dependencies, module declarations
and the runner's input, monitor and notice queues. After D5, D6 and D9, the three adapter
slices D7, D8 and D10 can extend those modules in parallel. D11 connects the three.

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

Publication and the full profile can start independently after D12. The full profile needs
a broker for inputs even when it publishes no data. D1 declares the modules for inbound,
query and accounting settings. F2, F4 and F5 extend them independently. D6 puts journal opening
and destination selection in `store.rs`. D11 puts delivery task startup and draining in
`deliveries.rs`. P2 can therefore add publication without editing the runner or the full
profile's startup code in F6.

| Slice | Size | Crate and change | Files | Acceptance test | Needs | Services |
|---|---|---|---|---|---|---|
| P1 | M | `contracts` — define `node.data` version 1 and update the envelope codec. | `src/{events,envelope,lib}.rs`, `tests/events.rs`, `README.md` | Round-trip all four kinds, preserve exact prices and reject unknown versions. | D12 | — |
| P2 | M | `node-app` — map data outputs, open the publishing journal and supervise the relay. | `Cargo.toml`, `/rust/Cargo.lock`, `src/{store,deliveries}.rs`, `src/store/publication.rs`, `tests/publication.rs`, `/.github/workflows/ci.yml` | Reject changing publication on reopen. Roll back an invalid mapping. Republish after a lost acknowledgement with the same id and no second outbox row. | P1 | PG, JS |
| F1 | M | `node-runtime` — extend bridge polling and waiting to merge local arrivals. | `src/bridge.rs`, `tests/bridge/mod.rs` | Interleave timers, local inputs, poison, gaps and broker redelivery. Acknowledge only the matching committed delivery. | D12 | — |
| F2 | M | `node-app` — wire inbound subjects and the three translations through the bridge. | `src/inbound.rs`, `src/inbound/tests.rs` | Admit a fill and duplicate fee once, park a wrong publisher and latch a dead reader. | F1 | PG, JS |
| F3 | M | `node-app` — serve both signed endpoints with separate publishers. | `src/inbound.rs`, `src/inbound/endpoints.rs`, `src/inbound/endpoints/tests.rs` | Reject bad signatures, expired releases and unauthorized scopes. Commit a valid decision once. | F2 | PG, JS |
| F4 | M | `node-app` — route committed queries, merge answers and report query pressure. | `src/queries.rs`, `src/queries/tests.rs` | Check multipart reports, a failed lookup, bounded concurrency and recovery of an unresolved lookup. | D12 | PG |
| F5 | M | `node-app` — attach opening adoptions, movements, conversions and classifications. | `src/accounting.rs`, `src/accounting/tests.rs` | Reject an invalid opening, replay a duplicate and hold a future row until effective. | D12 | PG |
| F6 | M | `node-app`, `adapter-acceptance` — enable full shadow and explicit send with the guarded client. | `src/{start,runner,orders,lib}.rs`, `/rust/tests/{Cargo.toml,full.rs}` | Refuse access mismatch, block a held place, compare shadow and send after authorized release, then lose an answer and reconcile without resending. | F3, F4, F5 | PG, JS |
