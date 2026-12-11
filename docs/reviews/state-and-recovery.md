# State ownership, recovery and failure handling before v0.2.0

| ID | Severity | Result | Proposed item |
|---|---|---|---|
| F1 | **blocks v0.2.0** | An ordinary session-loss event leaves an active node able to stage and dispatch exposure. | Turn loss of the configured venue session into a durable hold and invalidate prior clearances. |
| F2 | **blocks v0.2.0** | A dead liveness task can leave the last session state healthy; a dead facts reader can disappear without a gap. | Supervise adapter task termination and make loss of the producer restrict trading. |
| F3 | should be fixed | The connector query task set has no admission bound. | Bound outstanding questions, with explicit backpressure. |
| F4 | should be fixed | Query faults overflow silently; a failed task loses even its query identity. | Retain or coalesce failure evidence and correlate task failures. |
| F5 | should be fixed | A zero pacing limit admits every request and grows its history. | Validate pacing limits before admitting requests. |
| F6 | note | Simulator histories and delayed-fact queues have no configured capacity. | Document and bound simulation memory before using it for indefinite paper runs. |
| F7 | note | The simulator's saturated fact counter eventually reuses a queue key. | Refuse counter exhaustion before inserting a fact. |
| F8 | should be fixed | Production-engine restart tests and real-adapter tests are separate; several failure boundaries have no combined test. | Add the missing recovery cases listed below to the existing harnesses. |
| F9 | note | Architecture status text is stale, and its `NotSent` explanation differs from production recovery. | Reconcile the architecture's implementation status and delivery wording with the tested behavior. |
| — | — | **Nothing found** that gives a second engine write access to another production partition, omits a production partition from persistence, or releases an order before the journal commit. | Preserve the ownership, rollback and recovery tests listed below. |

## Scope and method

Audited **all 38 crates under `rust/crates`** at main commit
[`bcd9dfdbcf03f70579846adb6728a1da70718136`](https://github.com/white07S/portfolio-core/tree/bcd9dfdbcf03f70579846adb6728a1da70718136),
the branch point when this review began. File/line references below refer to that commit, not
to a later main. Paths starting with a crate name are relative to `rust/crates/`.

The contract is [the architecture](../architecture.md), particularly “A turn and its commit,”
“Cache ownership and bounds,” “Exact turn order and failure propagation,” and “Adapters.” A
journal-owning node coordinates with a connector, a message broker and projections. Not every
crate needs independent persistence.
The production composition, the adapter ports and the tests were read; tests and mechanical
checks actually executed are recorded separately under Validation.

The workspace has 40 members: the 38 crates plus `decision-checks` and `adapter-acceptance`.
The latter two were examined as evidence. Toolchain: Rust/Cargo **1.97.1**, edition 2024,
the pinned `rust/rust-toolchain.toml`. Checks use workspace/default features and `--locked`;
workspace test dependencies enable `journal/test-support` and `connector-client/test-support`,
and `example-strategies` defaults to its `tool` feature. The dependency gate also checks
all features of each pure graph. This is not an exhaustive cross-target/feature matrix.

The review traced a place command, compared partition fields with copy/save/restore code,
searched source and tests for recovery boundaries, and inspected production occurrences of
panic-prone operations, collection growth, discarded results and task completion. Search hits
in unit modules, integration tests, doctests and the explicitly enabled connector test harness
were distinguished from decision code. Lint success alone is not evidence that a dependency,
callback or allocation cannot panic.

No implementation, schema, test, workflow or documentation-site changes are made here. Memory
safety, vulnerability analysis and a full dependency/gate audit are outside this review; the
last is tracked separately in #246. The diff of open PR #252 was inspected; it
changes configuration schema descriptions and their checker, not these recovery paths. No
code from it is assumed to exist at the audited commit.

## Command trace and crash boundaries

One production place follows this path:

1. `Runner::turn` selects an input and records one processing time
   (`node-runtime/src/runner.rs:446`, `:674`). `Production::run_strategies` supplies read views
   and partition-owned strategy bytes (`node/src/production/strategy.rs:67`);
   `strategy_engine::deliver` validates registration and budgets (`strategy-engine/src/run.rs:196`).
2. `Production::admit` sends the intent through risk (`node/src/production/trading.rs:200`);
   `RiskState::admit` checks and reserves (`risk-engine/src/check.rs:461`). Controls submits or
   waits for approval and rechecks before release (`node/src/production/controls.rs:360`,
   `controls-engine/src/approval.rs:404`). Execution stages the place and its stable ids
   (`node/src/production/trading.rs:277`, `execution-engine/src/state.rs:426`). These mutations
   are in the working bank, not committed state.
3. `Node::step` resets that bank, runs the complete turn and replaces a failed turn with the
   reserved fault transition (`node/src/turn.rs:457`, `:574`). The recorder produces input,
   outputs and footer. `Runner::run` appends the turn and its obligations before swapping banks
   or calling `Release::release` (`node-runtime/src/runner.rs:522`).
4. `PostgresJournal::append_with_receipts` writes the exact input receipt, turn, delivery
   obligations, applicable outbox rows and stream end in one transaction
   (`journal-postgres/src/append.rs:18`, `journal-postgres/src/delivery.rs:74`). The dedicated
   session owns the stream advisory lock; opening verifies the schema, manifest and durability
   settings (`journal-postgres/src/lib.rs:109`). Commit errors become `UnknownOutcome`.
5. `Runner::dispatch` asks the guard against current committed state, time and the ingress
   latch, then constructs the opaque dispatch capability (`node-runtime/src/dispatch.rs:343`).
   `ProductionGuard::place` checks the staged terms, reservation, revisions, restrictions,
   market and approval again (`node/src/production/guard.rs:45`). `OrdersClient::start` sends
   once with the same command/client-order ids; `see` and `result::transport` classify the
   answer (`connector-client/src/orders_client.rs:119`, `:248`, `src/result.rs`).
6. The send result becomes a later journalled input. Unknown retains the reservation, asks for
   a hold and emits a query (`execution-engine/src/state/recovery.rs:204`). Authoritative facts
   resolve it; not-found is useful only under the recorded venue guarantees. A restored or
   overflowed dispatch obligation is returned to the node as unknown, never blindly resent.

| Stop point | Recovery behavior | Evidence |
|---|---|---|
| Before append, or a known failed append | Committed bank is untouched; retry the same input/ids. | `node-runtime/tests/runner.rs::a_failed_append_installs_nothing_and_retries_the_same_turn` |
| Append committed, reply lost | Read and compare the complete turn; install once, retry unchanged only if absent, stop on conflict/unreadability. | `runner.rs::a_lost_reply_after_commit_installs_the_turn_once`; `runner.rs::other_contents_or_an_unreadable_journal_stop_the_runner_for_good` |
| Future cancelled during append | Retain the pending input; an identical append resolves it. | `runner.rs::a_dropped_call_appends_the_same_turn_again` |
| Commit before install/release | Restore the journal and outstanding delivery projection; no candidate memory is needed. | `node-runtime/tests/replay/mod.rs::replay_survives_stops_before_append_after_commit_and_after_publish` |
| Send accepted, answer/result turn lost | Outstanding command remains unknown, reserved and queryable by original ids. | `node-runtime/tests/acceptance.rs::a_send_of_unknown_outcome_is_reconciled_after_a_restart_and_not_repeated` |
| Result turn committed, delivery settlement lost | Re-returned obligation is idempotent; original result and order state remain. | `node-runtime/tests/production.rs::a_place_given_back_is_unknown_until_the_venue_answers_and_then_start_up_can_be_released` |
| Broker delivery committed, acknowledgement lost | Receipt returns the original result without running another turn. | `facts-nats/tests/contract.rs::a_redelivery_after_a_commit_and_no_acknowledgement_runs_no_second_turn` |
| Shutdown deadline or crash before drain completes | Pending obligations survive; next start restores and adds the startup halt. | `node-runtime/tests/lifecycle/mod.rs::a_deadline_bounds_the_commit_and_the_drain` |

These are logical crash-boundary tests. They are not a power-loss test of storage media; F8
names the remaining process/transport fault-injection gaps.

## State owners and persistence

`NodeState` has private partitions (`node/src/state.rs:113`). Splits return one engine's write
handle and other engines' read handles; the fill path is the explicit exception, with the
portfolio write held by `Books`, which calls the existing accounting path. `cache::Banks`
constructs both banks from the same configuration, resets by `State::copy_from`, and swaps only
after confirmation (`cache/src/banks.rs:42`). `NodeData`, `save` and `load` include all six
engine partitions and the kernel (`node/src/durable.rs:351`, `:375`). A refused restore changes
only scratch state. No second balance book or second fill-id owner was found in the composition.

| Decision state | Sole production writer; saved contents | Restore/restart evidence |
|---|---|---|
| Data and instrument selection | `DataState`; immutable loaded definitions/calendar in configuration, selected revisions, stream generations/sequences, latest observations, defects/missing ranges/freshness, armed deadline. Copy: `data-engine/src/state.rs:163`; persistence: `node/src/data.rs:174`, `:204`. | `node/tests/data.rs::a_snapshot_restores_the_data_partition_and_a_wrong_one_is_refused`; `node-runtime/tests/acceptance.rs::a_gap_in_unsequenced_data_holds_across_restarts` |
| Strategy | `StrategyState`; bytes, owned timers, pending notification ring, head/count and notification deadline. Implementations receive `&self`, with mutable bytes from the partition. Copy: `strategy-engine/src/state.rs:87`; persistence: `node/src/strategy.rs:221`, `:238`. | `strategy-engine/tests/strategy.rs::copying_and_restoring_give_the_same_state_and_the_same_future`; `node/tests/strategy.rs::the_partition_saves_and_restores_through_serde_without_allocating`; production restart test below |
| Risk | `RiskState`; reservations, generations, strategy attribution and rate windows. Copy: `risk-engine/src/state.rs:80`; persistence: `node/src/risk.rs:151`, `:166`. | `risk-engine/tests/checks.rs::copy_and_restore_carry_the_reservations_and_the_windows`; `node/tests/saved_risk.rs::every_state_that_accepted_inputs_produce_is_saved_and_restored_equal`; unknown-send restart above |
| Controls | `ControlsState`; active/released holds and epochs, prerequisite gates, detector bytes/comparison pairs, findings, approval entries/counters/timer. Copy: `controls-engine/src/state.rs:488`; persistence: `node/src/controls/snapshot.rs:289`, `:294`. | `controls-engine/tests/holds.rs::a_snapshot_restores_holds_epochs_runs_and_prerequisites`; `controls-engine/tests/approvals.rs::requests_copy_snapshot_and_restore_without_allocating`; `controls-engine/tests/comparison.rs::pending_pairs_copy_and_restore_without_allocating` |
| Execution | `ExecutionState`; orders, retained ledger, issued counter, original pending command ids/outcomes, due counter, report staging/comparison and kill-sweep cursor. Copy: `execution-engine/src/state.rs:356`; persistence: `node/src/execution.rs:536`, `:585`. | `execution-engine/tests/execution/recovery.rs::a_staged_report_and_delivery_states_copy_and_restore`; `node-runtime/tests/production.rs::a_restart_in_a_kills_sweep_lets_the_remaining_cancels_leave_by_themselves`; reclaimed-order restart below |
| Portfolio | `PortfolioState` owns one `Book` per configured scope; cash, lots, realized totals, fee/movement identities and totals, waiting/overdue fee deadlines, revisions and report staging/comparison. Copy: `portfolio-engine/src/state.rs:196`; persistence: `node/src/books.rs:241`, `:253`. | `node/tests/accounting.rs::a_restored_book_keeps_fees_movements_and_original_deadlines`; `node/tests/reports.rs::a_snapshot_taken_mid_comparison_restores_and_finishes_alike`; `node-runtime/tests/acceptance.rs::a_waiting_fee_keeps_its_deadline_and_late_fills_and_fees_are_applied` |
| Kernel | Node owns timer heap/generations/suspension, timer-burst count, journal position and last time; calendars are immutable. Copy: `node/src/state.rs:165`; persistence: `node/src/durable.rs:351`. | `timers/tests/timers.rs::copying_restores_timers_suspension_and_the_generation_counter`; `node-runtime/tests/lifecycle/mod.rs::a_snapshot_at_the_end_keeps_the_last_turn_time`; `node-runtime/tests/replay/mod.rs::not_applied_fault_turns_replay_without_allocating_or_losing_the_hold` |

Common production evidence is
`node/tests/production.rs::a_failed_turn_leaves_all_six_partitions_as_committed`,
`a_restored_partition_equals_the_saved_one_in_every_table`, and
`a_restored_node_goes_on_alike_and_allocates_nothing_in_a_turn`.
`node-runtime/tests/production.rs::a_restart_from_a_snapshot_and_one_from_the_journal_alone_go_on_alike`
compares complete saved state and subsequent outputs for both restore modes.

`restore` first compares the complete recorded manifest, optionally restores a validated
snapshot, then replays the suffix (`node-runtime/src/restore.rs:60`). Replay uses `Node::step`
and compares outputs/footer before commit (`src/replay.rs:132`); it has no delivery ports.
The application must construct the same implementations/settings as that manifest. Arbitrary
strategy/detector implementations can still use interior mutation or I/O; neither the type
system nor these tests certify third-party implementations. The supplied example strategies
keep their changing state in the provided bytes.

The journal is the durable authority, not the projected SQL balances. The receipt and delivery
ports share its transaction. Projection rows and their cursor change together; their rebuild
is permitted to delete derived state and replay (`projections-postgres/src/lib.rs:148`, `:263`).
The notifier owns no delivery-progress cache. Approval nonces are ephemeral, bounded replay
protection; the envelope id is stable across an endpoint restart and the node's receipt and
approval decision provide the durable duplicate barrier. Liveness is reacquired as a new input,
not used to silently overwrite restored controls state.

## Recovery tests and remaining gaps

The runtime acceptance helper at `node-runtime/tests/acceptance.rs:45` runs each scenario
from both `RestoreFrom::LatestSnapshot` and `RestoreFrom::Genesis`, compares restored state,
then compares subsequent outputs and final state. In addition to the tests above:

| Required path | Named evidence | Limit of that evidence |
|---|---|---|
| Genesis and snapshot recovery | `node-runtime/tests/production.rs::a_restart_from_a_snapshot_and_one_from_the_journal_alone_go_on_alike`; `node-runtime/tests/replay/mod.rs::genesis_and_snapshot_reproduce_every_output_and_partition_without_allocating` | Memory journal; the second test uses test partitions. |
| Unknown place and retained reservation | `node-runtime/tests/acceptance.rs::a_send_of_unknown_outcome_is_reconciled_after_a_restart_and_not_repeated`; `connector-client/src/orders_client/tests.rs::a_lost_or_unreadable_answer_is_unknown` | Actual HTTP loss classification and production restart are separate tests. |
| Unknown cancel and query correlation | `execution-engine/tests/execution/recovery.rs::an_unknown_cancel_stays_outstanding_until_a_correlated_answer` | Engine-level; no real-connector restart of an unknown cancel found. |
| Absence proof | `node-runtime/tests/production.rs::without_final_absence_a_command_given_back_stays_unknown_when_not_found`; `connector-client/tests/query_client.rs::not_found_proves_absence_only_where_the_venue_declares_it` | Relies on the configured connector guarantee; a real connector must pass its contract suite. |
| Reconciliation across turns/restart | `execution-engine/tests/execution/recovery.rs::a_comparison_goes_on_over_turns_and_survives_a_restore`; `node/tests/reports.rs::a_snapshot_taken_mid_comparison_restores_and_finishes_alike` | In-memory restored partitions; no database-backed mid-report process kill found. |
| Connector session loss after activation | No existing production restriction/release test found; F1 reproduces the gap | Startup session checks do not cover loss after startup release. |
| Startup halt release | `node/tests/production.rs::a_report_from_before_a_restart_releases_no_start_up_hold`; the unknown-send acceptance test also releases startup after both restore modes | Proves old reports cannot authorize a new start. |
| Kernel fault halt release | `node/tests/production.rs::a_fault_hold_needs_a_new_report_and_no_order_of_unknown_outcome` | Live release test; no matching genesis/snapshot restart immediately before this release found. |
| Kill halt and continued cancels | `controls-engine/tests/holds.rs::a_kill_halts_and_its_hold_stays_until_the_orders_are_resolved`; `node-runtime/tests/production.rs::a_restart_in_a_kills_sweep_lets_the_remaining_cancels_leave_by_themselves` | Release and restarted sweep are covered separately. |
| Overdue-fee halt release | `node/tests/overdue.rs::an_overdue_fee_holds_its_account_until_every_fee_reconciliation_and_an_operator` | Fee deadlines have restart tests; no paired genesis/snapshot trace through the complete release sequence found. |
| Condition-cleared hold | `controls-engine/tests/comparison.rs::a_pass_clears_a_condition_hold_but_not_for_an_older_close` | Pair restoration is separate from the release test. |
| Approval, fill, duplicate and reclamation | `node-runtime/tests/acceptance.rs::an_approved_and_filled_order_replays_without_being_sent_again`; `a_late_fill_and_fee_of_a_reclaimed_order_are_not_applied_after_a_restart` | No automatic booking of a forgotten execution. |
| Lost store reply and reopening | `journal/tests/store.rs::an_unknown_append_is_resolved_by_reading_and_retrying`; `journal-postgres/tests/postgres.rs::failed_statements_and_failed_commit_leave_no_partial_batch` | The SQL test injects a deferred commit failure and explicitly closes/reopens after success; it does not drop a successful COMMIT response on the wire. |
| Snapshots and writer ownership in SQL | `journal-postgres/tests/postgres.rs::snapshot_reopen_bounds_and_failed_writes_preserve_previous`; `invalid_snapshots_fall_back_without_changing_history`; `exclusive_writer_manifest_and_dead_session` | Store contract evidence, not a power-loss test. |
| Publish/notice recovery | `outbox/tests/outbox.rs::a_crash_between_commit_and_publish_publishes_once_after_restart`; `notify-http/tests/post.rs::a_repeat_of_the_same_record_has_the_same_id_and_another_record_does_not` | Receiver deduplication remains a contract; broker deduplication is not an infinite exactly-once guarantee. |
| Approval restart | `approval-http/tests/endpoint.rs::a_replay_is_refused_and_after_a_restart_is_the_same_delivery`; `facts-nats/tests/contract.rs::an_approval_published_twice_is_admitted_once` | Nonce cache is intentionally not the durable business receipt. |
| Full adapter run | `rust/tests/adapters.rs::an_approved_order_with_a_lost_answer_is_found_filled_noticed_and_audited` | Uses test `Composed`/`Guard` (`:335`), not `Production`/`ProductionGuard`; no node restart in this scenario. |

No task-panic/producer-closure test was found for `LivenessClient`, `NatsBroker`, `DataClient`
or `ClosesSource`; no query-saturation, fault-channel-overflow or query-task-panic test was
found. These are F2–F4, not implied by the normal disconnect/retry tests. No zero-limit pacing
test or simulated fact-counter-exhaustion test was found (F5/F7). F8 proposes the combined
recovery cases above; it does not claim existing live or component tests are absent.

## Failure handling and bounds

### Panics, indexing and arithmetic

**Nothing found** in the production turn that accepts an ordinary input and then executes an
unchecked `unwrap`, `expect`, index or overflowing primitive arithmetic operation. The evidence
is the workspace lint policy (`rust/Cargo.toml`), source review of the turn/engines and the
checked money, counter and timer operations, together with the executed lint/test gates below.
This is a scoped finding, not a proof over all possible extensions or dependencies.

The non-test exceptions inspected were:

- `ids/src/text.rs:32`: `expect` on a private ASCII/length representation whose only constructor
  validates it. No safe public construction violating that invariant was found.
- `node/src/schedule.rs:11`: constant `NonZeroU32::new(64).unwrap()`; message-size assertions in
  `node/src/message.rs` and `node/src/emit.rs` are compile-time assertions.
- `orders/src/ledger.rs:303`: `assert_eq!` deliberately panics for unequal copy capacities or
  retention horizons. The node builds both banks from the same configuration. Similar debug
  assertions and equal-length slice copies in the partitions rely on that documented contract;
  they are not input-validation paths. A standalone caller must honor it.
- `money/src/fixed.rs` and `money/src/arithmetic.rs` use checked operations and return typed
  errors; their arithmetic lint allowances are in tests. `money/tests/fixed.rs::overflow_is_an_error`
  and `a_sum_of_notionals_is_checked` exercise overflow. Journal sequences stop at their limit.
- Clock and some diagnostic/retention counters saturate by documented policy. The simulator
  queue's saturation changes identity rather than merely a diagnostic total: F7.
- `connector-client/src/contract.rs` intentionally asserts/panics under `test-support`, and
  `venue-contract` contains test-harness machinery. These do not run in a production turn.

### Collections and queues

| Area checked | Bound and exhaustion behavior |
|---|---|
| Bus and turn outputs | `bus/src/queue.rs:11` allocates fixed slots and counts total deliveries, not just queue occupancy; full faults the turn. Node reserves its fault outputs separately. |
| Data/strategy | Fixed configured stream/revision tables; boxed state bytes, timers and pending rings. Full strategy output/pending budget is a structural error. |
| Risk/controls | Configured reservations, attribution, rate windows, holds, approvals, detector bytes and comparison pairs. Fault hold has reserved capacity. No unbounded growth found in the production calls. |
| Execution/portfolio | Bounded order table, retained ledger, report rows, sweep/compare work, positions/lots/currencies, accounting identities and waiting fees. Full returns an error/hold, not silent eviction. Closed-order and ledger reclamation use their explicit retention rules. |
| Timers/kernel | Fixed timer capacity and checked generation; failed timer generation is suspended. Ingress and dispatch queues/in-flight tables have required capacities (`node-runtime/src/ingress.rs:76`, `dispatch.rs:150`). |
| In-memory journal | Explicit turn/byte/obligation capacities (`journal/src/memory.rs:15`); capacity exhaustion is returned. |
| HTTP commands | 4 KiB response bound, timeout and one task per dispatch. `OrdersClient` has no independent cap, but the normal dispatcher bounds unsettled sends until results return; no unbounded growth found along that composition. |
| HTTP queries | 4 MiB per answer and a deadline do not bound the number of tasks or completed answers retained by the task set: F3. |
| Facts and liveness | One broker message and one loss wake-up; configured publisher gap queue. Liveness keeps latest state plus a loss counter. Producer termination is F2. Incoming broker payload bytes depend on the broker's payload limit; this crate does not impose its own byte ceiling before cloning/decoding them (`facts-nats/src/nats.rs:195`). |
| Approval HTTP | 32 connections, 4 KiB body, time limits and 4,096 live nonces (`approval-http/src/server.rs:27`, `endpoint.rs:17`). |
| Data/close sources | One task per configured data stream / one close-reader task; input/fault channels sized by streams. Calendar bars are finite startup collections. Close-file rows/bytes have configured limits; its `taken` map is limited by the scheduled dates. |
| SQL projections/outbox | Batches limit fetched rows; audit verification pages the chain. Durable journal/outbox/receipt tables grow with history by design; no retention/compaction is certified here. The relay holds a transaction across bounded broker waits (`outbox/src/relay.rs:145`); this is a documented lock-duration trade-off, not an order sent before commit. |
| Mapping/simulation/offline tools | Standard pacing presets expire history; invalid custom limit is F5. Simulator history/fact queues are F6; the recording, report and example journal-file tools materialize finite input/history outside the decision turn. They have no general total-memory guarantee. |

The portfolio's FIFO lots are bounded in this commit
(`portfolio/tests/accounting.rs::a_full_book_refuses_a_new_position_lot_or_currency_and_changes_nothing`);
the old architecture statement that they are unbounded is not current evidence.

### Dropped errors

The turn's fallible outputs and structural errors lead to rollback and the reserved halt.
`node/src/turn.rs:585` deliberately ignores `timers.suspend` refusal only when no matching
generation remains to suspend. Runtime `let _ = poll_report(...)` discards a poll readiness
value after collecting state, not an error. Snapshot creation before the first turn returns
no snapshot (`node-runtime/src/runner.rs:509`); the underlying `Snapshot::new` requires a
committed boundary.

Full coalesced wake-up channels are harmless where the full state/loss counter is still kept
(`liveness`, NATS disconnect wake-ups, audit monitor). Closed data/close fault receivers opt out
of diagnostics; expected-bar timers still detect missing data. Failed approval connections
are not acknowledged as accepted, but their join errors are currently discarded by the server.
Notifier formatting targets a `String`; its ignored formatting results are not dropped network
errors. Backtest clock advancement clamps to the current time before ignoring the result.

The harmful omissions found are the missing session-loss transition in F1, missing task-end
restriction in F2 and lost query failure evidence in F4. As a useful existing counterexample, `OrdersClient::poll_result` maps a task
failure to `Unknown` with its record id, `session-uds::collect` observes failed connection tasks,
and `AuditMonitor::poll_input` treats a closed producer as unhealthy. Those mechanisms should
be reused where appropriate.

## Findings and proposed work

### F1 — Session loss does not halt an active node

**Severity: blocks v0.2.0. Classification: confirmed by an executed production-harness probe.**

The architecture says that a lost connector session becomes a hold (`docs/architecture.md:2232`).
However, `node/src/production/controls.rs:110–117` only records
`StartupPrerequisite::SessionUsable = connected` and returns. `record_startup` changes that
boolean without placing a hold or advancing the restriction epoch
(`controls-engine/src/state.rs:850`). Once startup is released, the permission barrier checks
reconciliation, holds, calendar phase and reference data, but not that boolean
(`controls-engine/src/barrier.rs:313`). The calendar's session phase is not connector liveness.
`ProductionGuard::place` uses those same permissions (`node/src/production/guard.rs:86`).

A temporary test reused the unchanged `Run::active`, `Run::step`, `Run::propose` and `guarded`
helpers from `node/tests/production.rs`. It committed `SessionStatus(false)` for the configured
venue at 150 ms, then proposed an order at 200 ms with a fresh quote and checked the real
production dispatch guard. Requiring no eligible exposure command failed:

```text
after SessionStatus(false): trading=Active, place_commands=1, eligible=1
test a_lost_session_must_stop_an_active_node ... FAILED
test result: FAILED. 0 passed; 1 failed
```

This used the existing six-engine production composition and guard; no adapter crash or
transport anomaly was needed. The probe was outside `rust/` and is not committed as a test.
The existing `a_second_venue_is_refused_and_another_venues_session_does_not_count` covers startup
release only; no test of a disconnect after activation was found.

**Proposed item:** make loss of the configured venue session place a durable restriction through
the existing controls hold/epoch machinery. Specify the fresh connection/reconciliation and
release evidence needed to clear it. Preserve outstanding orders and their reservations; do
not infer cancellation or resend from liveness. **Acceptance:** disconnect after activation,
check both a previously staged place and a new proposal, and prove neither can dispatch while
the hold stands. Necessary cancels must still pass their existing guard. Repeat from genesis
and a snapshot; an old report or an unrelated venue's status must not clear the hold.

### F2 — Lost producer can leave trading enabled

**Severity: blocks v0.2.0. Classification: confirmed by an executed closed-producer probe
and code trace; an actual task panic was not injected.**

`connector-client/src/liveness.rs:108` calls `observe(false)` only after a normal return from
`initiate`. If that task unwinds after reporting up, the callback is skipped. Its `JoinSet` is
held but never polled; `poll_input` reads the last watch value and treats a closed change
channel as `Pending` (`:129–144`). The last `SessionStatus(true)` can therefore remain the
controls input indefinitely. A ready market feed and existing permissions need not be revoked
by anything on this path. Ordinary returned transport errors do call `observe(false)` and
are not the defect.

A temporary standalone test compiled the unchanged production `liveness.rs` module with its
workspace dependencies, constructed the client with its real watch/change channels, reported
up, polled that input, dropped both producer senders, then required another input. It failed:

```text
test a_closed_producer_must_report_down_after_up ... FAILED
closed producer retained its last up state and returned Pending
test result: FAILED. 0 passed; 1 failed
```

This probe exercised `LivenessClient::poll_input` itself, not a reimplementation of it. It was
kept outside `rust/` and is not an added repository test.

Similarly, `facts-nats/src/nats.rs:168–174` retains an unobserved reader task;
`:213–227` treats closed channels as idle. A reader that panics can stop delivering fills with
no new gap while the separate venue session remains up. Normal broker-stream errors are
handled by the retry/loss loop at `:180–190`; that loop does not execute after unwinding.

**Proposed item:** observe task completion/producer closure, emit a coalesced down/gap and keep
the source unhealthy until explicitly restarted. Reuse the closed-producer treatment at
`projections-postgres/src/audit/monitor.rs:160` and task correlation in
`session-uds/src/transport.rs:263`. Also diagnose failed data/close tasks, whose current
expected-bar timers restrict stale data but do not explain why their producers died.
**Acceptance:** inject a panic after the first healthy reading, then assert a down/gap input,
a committed hold and no later exposure send. Exercise a permanently closed producer too.
This depends on F1 for the session-loss input to restrict an already-active node.
No fabricated venue fact or lost-fill acknowledgement should be introduced.

### F3 — Query concurrency has no bound

**Severity: should be fixed. Classification: confirmed by code trace.**

`QueryClient::ask` always spawns into `asked` (`connector-client/src/query_client.rs:151–160`).
`VenueQueries::ask` returns `()` and specifies no admission limit
(`node-runtime/src/queries.rs:37`). Neither the client nor its settings caps that set. With a
slow connector, a burst of committed reconciliation/query requests creates arbitrarily many
tasks. Completed tasks also retain answers until polled; a deadline and the 4 MiB per-response
limit (`query_client/answer.rs:28`) are not a bound on aggregate memory. The dispatcher limit
applies to sends, not these independently driven questions.

**Proposed item:** add explicit bounded query admission/backpressure, keeping unadmitted
obligations pending and identities stable. Use the existing dispatcher capacity discipline as
the model; do not silently discard a query. **Acceptance:** hold the connector silent, submit
more than the configured capacity, and prove a fixed outstanding-work bound, observable
backpressure and eventual processing after capacity is released.

### F4 — Failed questions lose diagnostic evidence

**Severity: should be fixed. Classification: confirmed by code trace.**

`connector-client/src/query_client.rs:23` fixes the fault channel at 64; `:174–180` drops a
fault when `try_send` fails and discards every `JoinError`. A burst of 65 failed questions
without draining faults loses a failure; a panic loses its query identity entirely. Execution
does correctly remain unknown, so this is not evidence of reservation release or an unsafe
automatic retry. It is missing recovery/operator evidence while questions stop producing facts.

**Proposed item:** retain bounded, observable failure state (or a coalesced overflow indication)
and track task ids to query ids as the orders client tracks task ids to records. **Acceptance:**
test fault-channel saturation and a task panic; every question must either yield its correlated
result/fault or be covered by an explicit overflow signal. Query failure must never mean final
absence.

### F5 — Zero pacing limit fails open

**Severity: should be fixed. Classification: confirmed by executed reproducer.**

`ibkr-mapping/src/pacing.rs:34` accepts `Limit { max: 0, per: ... }`. At `:80–81`, the capacity
branch asks for `hits.get(hits.len())`, which is always `None`. Requests proceed to `:93`,
growing the history even when time does not advance. This affects the public custom-limit
constructor; the supplied historical/contract-detail presets use positive limits.

A standalone Rust probe importing that source module constructed
`Pacer::new(&[Limit { max: 0, per: Duration::from_secs(60) }], Duration::ZERO)` and called
`admit(Duration::ZERO, "request")` 10,000 times. Its output was:

```text
max=0, same timestamp: 10000/10000 accepted
```

**Proposed item:** reject invalid limits at construction, or define zero as admitting nothing;
use the existing `Pacer` rather than a second limiter. **Acceptance:** zero-limit admission and
same-timestamp stress tests, plus the existing positive-limit pacing tests. Define empty-limit
behavior explicitly so it is not mistaken for bounded admission.

### F6 — Simulation storage grows with the run

**Severity: note. Classification: confirmed by code trace.**

`sim-venue/src/venue.rs:163–184` retains order, execution and command histories and delayed/lost
reports in vectors. `sim-venue/src/facts.rs:13` is an uncapped `BTreeMap` of future facts.
The configured capacity of the node does not bound its simulated venue. A long run with many
closed orders or delayed reports grows these structures. This is outside the live decision
turn and is acceptable only with a finite, sized simulation workload; it is not evidence that
the node's bounded tables are broken.

**Proposed item:** document the finite-run limitation and define a total history/queue budget
before offering indefinite paper operation; refuse exhaustion without losing deduplication or
query history. **Acceptance:** a long synthetic run and delayed-fact flood that reach the
budget with an explicit error and reproducible journal.

### F7 — Simulator counter saturation can overwrite a fact

**Severity: note. Classification: confirmed boundary condition by code trace; not executed.**

`TimedFacts::push` inserts at `(at, queued)` and saturates `queued`
(`sim-venue/src/facts.rs:24–27`). Once the counter reaches `u64::MAX`, two more facts at the
same timestamp use the same key; the second replaces the first. Reaching this naturally is
impractical, so this is not a release blocker, but saturation is not a safe identity policy.

**Proposed item:** check the next counter before insertion and return an exhaustion error.
**Acceptance:** a module-level test seeded near `u64::MAX` verifies that all accepted facts
remain available in order and the excess fact is refused without replacing one.

### F8 — Combined recovery evidence is incomplete

**Severity: should be fixed. Classification: confirmed test gap, not a demonstrated state defect.**

The recovery table names tests for every requested category, but not every composition and
failure boundary. `rust/tests/adapters.rs:335` constructs `Composed` and `Guard`, whereas the
production restart harness uses the memory journal (`node-runtime/tests/harness/mod.rs`).
The Postgres failure test (`journal-postgres/tests/postgres.rs:370`) uses an injected COMMIT
failure and explicit close/reopen, not a process killed after a successful database commit or
a successful response dropped by transport.

**Proposed item:** extend the existing harnesses with (a) `Production` plus Postgres and fake
connector, restarting from genesis and a mid-report snapshot after an unknown place/cancel;
(b) paired restore-mode traces through kernel-fault, kill and overdue-fee halt release; and
(c) an actual lost successful COMMIT response/process interruption before install/ack. Reuse
the journal contract suite and acceptance helper, not a parallel recovery implementation.
**Acceptance:** equal state/outputs, retained reservations, no duplicate send/booking, old
reports unable to release a new hold, and original command ids in every recovery query.
Physical power-loss durability remains a separate storage qualification even if these pass.

### F9 — Architecture text understates implementation and overstates `NotSent`

**Severity: note. Classification: confirmed documentation mismatch.**

`docs/architecture.md:119` still says full-turn/replay checks require a node/journal that do not
exist; `:2553` likewise says there is no node or engine chain. The FIFO-lot open question near
`:2830` is superseded by `portfolio::Limits`. More consequentially, the broker-orders result
table at `:2165` says `NotSent` may release a reservation, while the production runtime routes
it to `DeliveryFailed` and `ExecutionState::delivery_failed` retains it as unknown
(`node-runtime/src/dispatch.rs:75`, `execution-engine/src/state/recovery.rs:53`). The runtime
production test explicitly requires that conservative behavior.

**Proposed item:** update implementation status and distinguish a guard's proven unsent
disposition from a transport failure's conservative recovery. **Acceptance:** architecture
links to the current production and recovery tests, and its result table agrees with
`a_place_given_back_is_unknown_until_the_venue_answers_and_then_start_up_can_be_released`.
Do not weaken the implementation to match stale prose.

## Crate coverage

Every scoped crate appears below. “Nothing found” means no additional finding in the stated
ownership/recovery/failure review, not certification of every public API. The partition and
recovery tables above give the named restart tests; stateless values and rebuildable adapter
state do not require independent business-state snapshots.

| Crate | What was checked; result |
|---|---|
| `approval-http` | Endpoint nonce owner, stable envelope identity, publish-before-success, bounded server and restart test; nothing additional found. Connection cleanup discards errors as described above; publication errors remain refusals. |
| `backtest` | `run`, `setup`, `verify`: the production runner and manifest/replay reuse, finite recording/report buffers. `backtest/src/run/tests/faults.rs::restarts_at_every_turn` compares replay from every turn boundary; F6's simulator limit still applies. |
| `bus` | Queue/subscription bounds, checked cursors, no persistence of transient messages; nothing found. |
| `cache` | Independent bank construction, complete reset contract and borrowed access; nothing found. |
| `clock` | Monotonic/simulated clock rules and timestamp boundary behavior; replay uses recorded time, real-clock drift is a documented limitation; nothing additional found. |
| `closes-file` | File row/byte bounds, scheduled-stream cursor rebuilt from data state, errors and replay test; failed producer supervision is included in F2's follow-up. |
| `connector-client` | Send classification/id retention, data resumption, query/report mapping, liveness and task/channel lifetimes; F2–F4. |
| `connector-wire` | Typed command/query/data wire forms, strict decoders and decimal conversion; no decision-state owner; nothing additional found. |
| `contracts` | Envelope/version/name validation and event decoding; allocating wire values remain outside turns. Nothing additional found; input-byte admission depends on the adapter. |
| `controls-engine` | Holds, approvals, prerequisite gates, detector state, bounds, copy/restore and release tests; no missing saved production state found; F1 is the missing session-loss restriction and F8 covers combined-test gaps. |
| `data-engine` | Revision/stream/freshness/gap owner, timers, refusal paths and snapshot reconstruction; nothing additional found. |
| `example-strategies` | Crossover/reversion state bytes, full-window copy/restore tests and CLI journal verification; no hidden mutable strategy state found. Offline files are finite-run artifacts, not a live durable journal. |
| `execution-engine` | Lifecycle, commands, ledger, reclamation, unknown outcomes, reports and kill cursor; nothing additional found beyond F8's coverage gaps. |
| `facts-nats` | Subject-bound identity, sequential receipt bridge, duplicate/reconnect behavior and reader/channel lifetime; F2. Payload size relies on broker configuration. |
| `ibkr-mapping` | Data/order/number/hours/window mappings and pacing state; no business ledger; F5. Pacing history is volatile and must stay with the connector session, not be reset by a node restart. |
| `ids` | Opaque fixed ASCII representation, validation and constant widths; invariant `expect` examined, nothing found. |
| `inbox` | Caller-owned receipt transaction, duplicate/conflict rules and durable poison-alert obligation; receipt restart tests; nothing found. |
| `instruments` | Immutable startup set, duplicate checks and checked price/tick/lot rules; definitions belong in the manifest, not an independently mutable partition; nothing found. |
| `journal` | Strict/versioned records, bounded memory store, manifest/snapshot identity, sequence checks, unknown outcomes and shared contracts; nothing found. MemoryStore is explicitly not physically durable. |
| `journal-postgres` | Exclusive stream writer, schema/durability checks, atomic receipt/turn/obligations/end, snapshots, delivery and poison recovery; nothing additional found; F8 describes the physical failure-test limits. |
| `market-data` | Fixed typed events/time metadata; validation/state are owned by data, no hidden mutable storage; nothing found. |
| `money` | Checked fixed/decimal arithmetic and typed conversion errors; overflow properties; nothing found. |
| `node` | Partition splits, complete save/load, record-before-release, fault rollback, both controls barriers, production recovery and guard; F1 confirms session loss leaves the guard permissive. |
| `node-runtime` | Pending-turn lifecycle, cancelled/unknown append, restore/replay, receipt bridge, bounded ingress/dispatch and delivery settlement; nothing additional found; query composition responsibility is explicit. |
| `notify-http` | Stable record-derived id, time bound, failed posts leave delivery pending, slow destination isolation; nothing found. |
| `orders` | One lifecycle implementation and execution-ledger admission/booking witness, retained ids, checked totals and bounded unknowns; nothing found under the documented copy precondition. |
| `outbox` | Atomic enqueue with caller transaction, single relay lock, bounded batches/retries and retained parked rows; no lost obligation found. Bounded network wait inside relay transaction is a documented trade-off. |
| `portfolio` | Atomic checked book changes, bounded lots/identities, fee/movement replay, comparison cursor and restored-total validation; nothing found. |
| `portfolio-engine` | Scoped book owner, source binding, fee deadlines and bounded report staging/continuation; nothing additional found. |
| `projections-postgres` | Rebuildable rows/cursors, audit chain/cursor transaction, paged verification and unhealthy/closed-producer reporting; nothing found in the decision-state ownership contract. |
| `risk-engine` | Single reservation/attribution/rate-window owner, atomic check/reserve, saved windows/generations and conservative unknown valuation; nothing found. |
| `session` | Pure transition machine, deadlines, duplicate/sequence rules and recorded-input replay test; liveness session starts anew rather than restoring business state; nothing found. |
| `session-uds` | Bounded decoding/connections, collected task failures, drain/reconnect behavior and paused-time tests; nothing found. Latest-only application messages are its explicit transport contract, not the fill path. |
| `sim-venue` | Command/query history, scripted unknowns, fill accounting and delayed fact queues; F6/F7. Node replay does not claim to reconstruct an external venue process. |
| `strategy-engine` | Restricted callbacks, partition bytes/notification ring, timer ownership, sticky output-budget failures and persistence; nothing found for supplied implementations. |
| `timers` | Fixed heap/generation, suspension, restore validation and immutable calendar schedules; nothing found. |
| `venue-access` | Stateless mode parsing and required configured/reported equality; nothing found. |
| `venue-contract` | Reusable scripted unknown/cancel/query/dedup checks and negative fake tests; evidence for an implementation, not a production state owner. No real broker durability claim is made. |

## Validation

Cargo commands below ran from `rust/` unless another directory is stated. Results describe
this review run, not a future CI run.

| Check | Result |
|---|---|
| `cargo fmt --all --check` | Passed. |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Passed. |
| `cargo test --workspace --locked` | Passed: 1,287 tests, no failures, 61 ignored. The separate database recipe runs 50 of the service-dependent tests and one ignored doctest; ten documentation examples remain ignored. |
| `just database-tests` | Passed: 51 tests, including the ignored PostgreSQL/NATS contracts, end-to-end adapter test and applicable doctest. |
| `just tracked-files` | Passed, including its four tests. |
| `uv run --no-project --with-requirements scripts/requirements.txt python -m unittest discover -s scripts -p 'test_*.py'` | Passed: 18 tests. |
| `just config-reference` | Passed: reference agrees with schemas. |
| `just decision-dependencies` | Passed: every workspace member classified; direction rules and pure dependency graphs passed. |
| `cargo build --locked` in `rust/fuzz/` | Passed; this builds the target, not a coverage-guided fuzz campaign. |
| `PROPTEST_CASES=20000 cargo test -p session-uds --locked --lib -- never_panics` | Passed: both decoder properties, 20,000 cases each. |
| `cargo bench -p decision-checks --bench instructions --locked` | Completed all seven workloads. **Ceilings were not enforced:** local Valgrind 3.24 differs from the committed 3.22 baseline; the existing harness explicitly switches to reporting only. The matching-version CI gate remains unverified here. |
| `cargo bench -p decision-checks --bench wall_clock --locked` | Completed all four workloads; timings are informational. |
| Review record | All 38 crate rows accounted for, fully qualified function references checked against source, and whitespace checked with `git diff --check`. |

The first database recipe invocation exited before test output without a diagnostic. A repeat
with shell tracing completed the suite successfully and removed its temporary services.

The separate temporary probes are deliberate counterexamples, not passing regression tests:
F1 and F2 failed their required safety assertions; F5 observed 10,000 admissions under a zero
limit. Their results and reuse of existing code are recorded with each finding. No proposed
finding is fixed here, and no probe, generated result or build output is part of this change.

The missing combined recovery tests in F8, real task-panic injection in F2, physical power-loss
durability, other targets and an exhaustive feature matrix remain unverified. The documentation
site was neither changed nor built, as excluded by the issue.
