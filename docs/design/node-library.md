# A library to run a node

**Design only. This library and its example are not built.** See
[the adapters and their ports](../architecture.md#the-adapters-and-their-ports) for what ships today.

A program that collects bars and a program that trades on them both need to restore a journal,
drive the same engines and deliver what each turn commits. Put that work in **`node-app`**.
Strategies are Rust code linked by the caller. A library lets each caller build a short program
with its own strategies and use one configuration file to choose which parts run.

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

`load` returns an opaque validated configuration. The caller constructs one implementation per
registration in ascending tag order, using the registered parameters. As in
[`Production<S>`](../../rust/crates/node/README.md#the-production-chain), use an enum for several
kinds. The library supplies an uninhabited strategy type for the empty list. Each caller-supplied
entry pairs the strategy with its tag, implementation name, version and state schema version.
`start` checks these against the registrations before opening a stream.
Missing, repeated or extra implementations are errors. Linking a strategy cannot enable it.

`start` returns after restore and assembly. `run_until` drives the node until the caller requests
shutdown or a fatal error occurs. The caller can watch readiness and coded faults on the status
receiver. It gets neither a handle to the orders port nor a way to assert that a check passed.
Keep Tokio, SQL and transport dependencies in this outer crate, outside the decision turn.
Neither the engines nor `node` nor `node-runtime` depends on it.

## One file, two profiles

The profile follows from the file. There is one builder and one turn loop. No build feature,
separate data runner or live switch at runtime selects a different chain.

- **Data only.** Require the common settings below, empty `strategy.registrations` and the
  default `node.orders` value of `shadow`. Omit the orders client, inbound broker, signed
  endpoints and accounting files. Optional `closes` adds a second source.
- **Full.** Add registrations and the `orders_client`, `facts`, `approval` and `operator`
  sections together. The same file can add `movements`, `adoptions` and `classifications`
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
  including the broker's unknown publisher tag. Reserve `audit-log` for the monitor.
- **Bounds.** Require positive integer limits for the node's messages, outputs, timers and
  timer burst, runner ingress, dispatch capacity, and journal outputs per turn, manifest bytes and
  snapshot bytes. For example, reserve 256 messages, 128 outputs, 64 timers, a burst of 8,
  32 inputs, 128 commands, 256 journal outputs, 1048576 and 16777216 bytes. Check the codec,
  runner and engine bounds together. Require a positive timer lateness limit in nanoseconds,
  e.g. 1000000000. `node.orders` is the enum `shadow` (default) or `send`.
- **Storage.** Require database connection references for writer, current projections, audit
  and relay. The separate migration command alone takes an owner connection reference.
  A reference names one environment variable or one protected file, for example
  `{"env":"JOURNAL_URL"}` or `{"file":"secrets/journal"}`. Keep existing file-only secret
  fields file-only. Refuse inline credentials, missing or unreadable secrets and unsafe file
  permissions. Keep resolved secrets out of diagnostics, status and the manifest.
- **Publication.** Require JetStream server URLs (a nonempty list, e.g.
  `["nats://127.0.0.1:4222"]`), publisher name and subject (strings, e.g. `example` and
  `data.example`). A broker credential reference is optional for anonymous loopback.
  Apply the broker transport checks of `facts-nats`. Use the relay's existing retry and
  parking defaults. Require `notify` even with no strategies.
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
requires the identical manifest. Changing profile, strategy or calendar requires a new stream
until state migration exists.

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
fact publication and notices still use their respective links.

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

### Data facts

There is a missing wire contract. [`contracts::Event`](../../rust/crates/contracts/src/events.rs)
has no bar or quality event. Add `node.data` version 1 for the production data facts
`Admitted`, `Refused`, `Quality` and `Recovered`. Use a closed variant per kind, carrying
the corresponding fact's fields, with decimal text for amounts and integer nanoseconds for
bar times. Publish precisely these outputs in both profiles. Other records stay available
in the journal. Keep the wire types independent of the engines.

Use [`PostgresJournal::open_publishing`](../../rust/crates/journal-postgres/README.md#delivery)
with a pure mapping from the stored output to that event. A mapping failure fails the append.
The outbox row commits with the turn. Only `outbox::Relay` publishes it, in order, to a
JetStream stream disjoint from all inbound subjects. Consumers deduplicate by the event id
derived from stream and sequence even after the broker's duplicate window. Report parked
rows through the relay's alert hook. They block later publication without placing a node hold.

### Notices

At startup and between turns, page through `Deliveries::pending` for the notice destination.
It returns positions only. Add a bounded lookup in `journal-postgres` for the committed turn
containing a position, verify its framing and decode with `node::decode_turn`. Check the
selected output is a notice. A missing or mismatched record is a store error.

Hand one notice at a time to a separate task. Keep the writer with the runner, free to
commit while [`Notifier::post`](../../rust/crates/notify-http/README.md) waits. Pass
`NoticeAt { stream, seq }` unchanged on every attempt. On `Delivered` or `BelowMinimum`
return the result to the writer to settle as `Progress::Acknowledged`. The latter completes
the configured filter without an HTTP request. A suppression would require a later turn.
On transport, timeout or status failure leave it pending and retry with capped backoff.
A crash after success but before settlement can repeat the post. The receiver deduplicates
by `Idempotency-Key`. No in-memory queue is the record of what is owed.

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

## Lifecycle

1. **Migrate separately.** With the node and projectors stopped, run the proposed
   `node-migrate` command against the schema as owner. Apply each missing migration
   atomically with its version record, in order. Use `inbox::MIGRATION`, the
   [journal, snapshot and delivery migrations](../../rust/crates/journal-postgres/README.md#open-and-append),
   `outbox::MIGRATION`, then the [base, fee and audit projections](../../rust/crates/projections-postgres/README.md#tables).
   Refuse unexplained version differences. The running process checks versions and needs no
   schema privileges.
2. **Restore.** Validate settings, bindings and strategy identities. Open the publishing
   journal on a dedicated Postgres session, acquiring the stream's single writer lock.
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
   turn, records a waiting gap and commits `Stop`. Drain committed notices and publications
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

Ship a data-only Cargo example and a clone-to-run guide. The guide will list the pinned Rust
toolchain, PostgreSQL and NATS with JetStream, show how to prepare an isolated schema and stream,
set secret references, run migrations and launch `cargo run -p node-app --example data_only`.
Include expected readiness, where to read the committed bars, projected holds and published
events, and how to stop, restart and clean up.

Use `connector_client::fake::FakeDataConnector` for details, hours and daily bars, the
[session test acceptor](../../rust/crates/connector-client/tests/liveness.rs) for liveness,
a temporary closes file and a local recording notice receiver. Keep fake support in dev
dependencies. Make the example exercise the public API with a small checked file and
temporary fixture paths. No broker account or market session is needed.

Run it in the existing database test job with PostgreSQL and JetStream, using the
[acceptance fixtures](../../rust/tests/adapters.rs). Script history, a missing bar, recovery
and a notice retry. Assert the corresponding journal facts, startup hold, projection cursor,
audit chain, broker event ids, receiver deduplication and zero command requests. Restart on
the same stream and verify that fetches resume after the stored close and delivery resumes
without duplicate effects. Fail the test if either service is absent in that job.

## Maintainer decisions

| Decision | Proposed default | Reason |
|---|---|---|
| Crate | `node-app` | One place above the adapters keeps their dependencies out of the engines and reusable runtime. |
| Migrations | Separate `node-migrate` command | The writer never needs the owner's privileges. |
| Health route | None. Expose a status receiver. | The embedding application can choose how to serve it without opening another listener. |

## Implementation slices

Each row is one issue. PG means PostgreSQL and JS means NATS with JetStream. All connector
tests use fakes. A dash means no dependency or no external service. D1–D12 complete data
only. F1–F6 add the full profile using the same configuration and public entry points.

| Slice | Size | Crate and change | Acceptance test | Needs | Services |
|---|---|---|---|---|---|
| D1 | M | `node-app` — compose section schemas, profile rules and secret references. Add dependency policy entry and checked examples. | Load minimal and full files. Refuse unknown keys, inline credentials, missing sections and unsafe send combinations. | — | — |
| D2 | M | `node-app` — build the manifest, validated engine settings and production chain from registrations. | Empty strategies and one book admit a bar and detect a miss under startup hold. Reject zero books, aliasing tags and mismatched implementations. | D1 | — |
| D3 | S | `node-app` — add the migration command using exported SQL. | Migrate twice, check both schema versions and refuse unknown history. Open as a non-owner. | D1 | PG |
| D4 | M | `contracts` — define version 1 of the data event and update exhaustive readers. | Round-trip all four kinds, preserve exact prices and reject unknown versions. | — | — |
| D5 | M | `node-app` — map data outputs, open the publishing journal and run the relay. | Roll back an invalid mapping. Republish after a lost acknowledgement with the same id and no second outbox row. | D2, D3, D4 | PG, JS |
| D6 | M | `node-app` — restore, drive the runner and dispatcher with shadow orders, merge arrivals and wait on timers. | Replay a snapshot suffix, reject a changed manifest and preserve gaps under load. A due timer wakes an idle runner. | D2, D5 | PG |
| D7 | M | `node-app` — attach bars, history, optional closes, liveness and fault drains. | Resume interrupted history, compare closes, disconnect the session and observe terminal stream faults. | D6 | PG |
| D8 | M | `node-app` — run both projectors, reserve the monitor input and schedule whole-chain checks. | Tamper with an older row and observe the audit hold. Deny head updates and verify shutdown. | D6 | PG |
| D9 | S | `journal-postgres` — look up the turn for a pending output position. | Find the middle output of a turn and reject a missing or corrupt record. | — | PG |
| D10 | M | `node-app` — post and settle pending notices off the turn path. | Delay a post without blocking commits, filter a notice, and restart between success and settlement with the same id. | D6, D9 | PG |
| D11 | M | `node-app` — expose startup, status and shutdown, supervise tasks and drain deliveries. | Observe ready while held, loss of readiness on failure, orderly stop and restore after deadline expiry. | D7, D8, D10 | PG, JS |
| D12 | M | `node-app`, `adapter-acceptance` — ship the fake example, guide and CI service test. | Run the guide's example through recovery and restart, checking all outputs and zero writes as above. | D11 | PG, JS |
| F1 | M | `node-runtime` — extend bridge polling and waiting to merge local arrivals. | Interleave timers, local inputs, poison, gaps and broker redelivery. Acknowledge only the matching committed delivery. | D12 | — |
| F2 | M | `node-app` — wire inbound subjects and the three translations through the bridge. | Admit a fill and duplicate fee once, park a wrong publisher and latch a dead reader. | F1 | PG, JS |
| F3 | M | `node-app` — serve both signed endpoints with separate publishers. | Reject bad signatures, expired releases and unauthorized scopes. Commit a valid decision once. | F2 | PG, JS |
| F4 | M | `node-app` — route committed queries, merge answers and report query pressure. | Check multipart reports, a failed lookup, bounded concurrency and recovery of an unresolved lookup. | D12 | PG |
| F5 | M | `node-app` — attach opening adoptions, movements, conversions and classifications. | Reject an invalid opening, replay a duplicate and hold a future row until effective. | D12 | PG |
| F6 | M | `node-app`, `adapter-acceptance` — enable full shadow and explicit send with the guarded client. | Refuse access mismatch, block a held place, compare shadow and send after authorized release, then lose an answer and reconcile without resending. | F3, F4, F5 | PG, JS |
