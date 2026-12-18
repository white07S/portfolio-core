# projections-postgres

Read-side PostgreSQL tables for people and tools, and the projector that fills them from the
journal. A projection is derived and rebuildable: the journal is the one authority, nothing reads
these tables to make a decision, and a projector that stops or falls behind does not affect the
node.

## Tables

After the journal migrations, apply `MIGRATION`, `FEE_MIGRATION`, `AUDIT_MIGRATION` and
`STRATEGY_RECORD_MIGRATION` in order, each atomically in the journal schema. The resulting
projection schema is version 4.

| Table | One row per | Holds |
|---|---|---|
| `projection_position` | venue, account, instrument | the signed position after the latest booked execution |
| `projection_order` | client order id | the latest status and filled size; working orders are those whose status is not final |
| `projection_execution` | venue, account, execution id | each execution the node booked, with side, quantity, price and venue time |
| `projection_fee` | venue, account, fee id | the latest change of the fee: execution, currency, amount, status (`waiting`, `overdue` or `applied`), deadline while it waits, evidence |
| `projection_hold` | source engine, scope and reason | the latest change of the hold; the current holds are those with `placed` |
| `projection_strategy_record` | stream, journal position | one committed strategy decision, including in shadow |
| `projection_cursor` | stream | the last journal position applied |
| `projection_audit` | stream, position in its chain | one control-relevant record: see [Audit log](#audit-log) |
| `projection_audit_head` | stream | where the audit chain ends, how far the journal is applied to it, and a recorded break |

Quantities and prices are `numeric`, never floating point. The journal position of an output is
its `seq`.

In `projection_strategy_record`, the key is (`stream_id` as 16 bytes, `seq` as `bigint`).
`at_ns` is the turn's Unix time in nanoseconds (`bigint`). `strategy_tag` and `code` are
integers. `client_order_id` and `instrument` are text. `value_1` through `value_4` are signed
`bigint` values in the strategy's slot order. An omitted id, instrument or value is SQL
`NULL`. The [strategy example](../strategy-engine/README.md#recording-a-decision) shows a query.

The tables and their columns are a versioned public contract; a change to them is a new schema
version.

To move from version 1 to 2, stop the projector, apply `FEE_MIGRATION`, grant the projector's role
the new table and start the new projector. The migration clears the cursors, so the projector
applies the journal again and fills `projection_fee` with the fees already recorded.

To move from version 2 to 3, stop the projector, apply `AUDIT_MIGRATION`, and start the new
projector. The position tables are not touched. The audit log starts empty and, once run, covers
the journal from its start.

To move from version 3 to 4, stop both projectors, apply `STRATEGY_RECORD_MIGRATION` and grant
the current projector `SELECT` and `INSERT` on `projection_strategy_record`. Restart both at
version 4. The migration clears all current cursors so each stream replays from the start
when its projector runs. Expect lag until earlier decisions have been backfilled. The audit
log and its head stay in place. For a schema managed by
[`node-migrate`](../node-app/README.md#migrations), use that command for the entire upgrade.

## Running the projector

```rust,no_run
use journal::{Codec, StreamId};
use projections_postgres::{Error, Projector, Settings};
use sqlx::PgConnection;
use std::num::{NonZeroU32, NonZeroUsize};

async fn run(connection: PgConnection, codec: Codec, stream: StreamId) -> Result<(), Error> {
    let settings = Settings {
        enabled: true,
        batch: NonZeroUsize::new(500).unwrap_or(NonZeroUsize::MIN),
        statement_timeout_ms: NonZeroU32::new(10_000).unwrap_or(NonZeroU32::MIN),
        audit: Default::default(),
    };
    let mut projector = Projector::open(connection, codec, stream, settings).await?;
    projector.catch_up().await?;       // apply what is committed now
    let behind = projector.lag().await?; // journal positions not yet applied: the lag metric
    # let _ = behind;
    projector.rebuild().await?;        // empty this stream's tables and apply the journal again
    Ok(())
}
```

`step` applies whole turns, at most `batch` journal records (a larger turn is applied alone), in one transaction together with the cursor, so a crash
resumes from the stored cursor and a failed batch changes nothing. Each row keeps the record of
the highest position, so applying a record twice changes nothing. `open` refuses a schema version
it does not know, and a stored turn it cannot decode stops the projector with
`Error::Unrecognised`; it never skips a record.

The projector only reads the journal's tables and never takes the journal's writer lock, so it
runs beside the node, on a connection and role of its own. `Settings` (`enabled`, default `false`, which the composition reads to decide whether to run the projector; `batch`, default 500; the required `statement_timeout_ms`; and `audit`; unknown keys refused) is an argument
of the composition that runs it, and may be read with serde. `statement_timeout_ms` is at least one,
because PostgreSQL reads zero as no limit; `open` refuses more than `2147483647`.

## Database roles

Use a non-owner, non-superuser role without `BYPASSRLS` or schema creation rights.
The current projector needs `SELECT` on `journal_stream`, `journal_turn` and `projection_schema`,
and `SELECT` and `INSERT` on its data tables and `projection_cursor`. Grant `UPDATE` on
the cursor, position, order, fee and hold tables. A rebuild also requires `DELETE` on the
current data tables (including `projection_strategy_record`) and cursor. Reserve that for
maintenance. Migrations run under an owner role.

## Audit log

An append-only record, for review, of what controlled the node, derived from the journal by
`AuditProjector`. Each stream has one chain, with a cursor of its own, so the log may be switched
on later and still starts at the journal's first record.

The kinds are fixed:

| `kind` | A row for |
|---|---|
| `approval` | each approver's decision that was admitted |
| `approval_disposition` | what became of a request for approval, a failed recheck included |
| `hold` | each hold placed or released |
| `operator_command` | each command of an operator |
| `control_finding` | each detector's finding |
| `control_decision` | each decision of a control other than a pass, a refused release included |
| `manifest` | the configuration manifest of the first turn, and each change of it |
| `notice` | each notice committed for delivery |

A row holds its journal position (`seq`, and `cause_seq` for an output), the turn's time
(`at_ns`), the source tag, the principal whose input caused it, if one did, the scope, if the
record names one, and the record's payload as JSON (`detail`), which carries the causal ids.

`hash` is SHA-256 over the text `portfolio-audit-1`, `prev_hash` (32 zero bytes for the first
row), the stream id, `position`, `seq`, `cause_seq`, `kind`, `at_ns`, `source`, `principal`,
`scope` and `detail`, in that order. Each is written as the byte 1, its length as a big-endian
64-bit number and its bytes (integers big-endian, at the width of their column), and an absent
one as the byte 0. The chain shows an edited, removed or reordered row. It does **not** protect
against someone who can rewrite the whole table and its head; for that, set `audit.export_head`
to a file in a place the node's host cannot rewrite, and compare its lines with the `hash` at the
same `position`.

```sh
PROJECTIONS_DATABASE_URL=postgres://auditor@localhost/node \
  cargo run -p projections-postgres --bin audit-verify -- 01010101010101010101010101010101
```

`audit-verify` (also `verify_audit_log`) checks every row of one stream. It exits 0 when the
chain is intact, 1 naming the first bad position, and 2 when it could not check. A break is
recorded in the head if the role may write it, and the projector then writes nothing more until
the log is rebuilt. Each step itself checks only that the last row matches the head, so run the
whole check on a schedule.

Give the running role `SELECT` on the journal tables and `projection_schema`, `SELECT` and
`INSERT` on `projection_audit`, and `SELECT`, `INSERT` and `UPDATE` on `projection_audit_head`.
`AuditProjector::rebuild` also needs `DELETE` on both, so run it under another role. A rebuild
discards the rows it replaces, so keep a copy of a broken log before you rebuild it.

### Holds

`AuditProjector::finding` reports what calls for a hold: a broken chain, a projector whose last
step failed or whose database cannot be asked, or a log more than `audit.max_lag` journal
positions behind. The report clears only when its cause does.

Run an enabled log with `AuditMonitor`, which turns the finding into a hold. It is a
`node_runtime::Arrivals` source: it steps the projector itself and reports a
`VenueFact::SessionStatus` of the venue `audit-log`, connected while there is no finding. It also
reports unhealthy when its task has ended or a step has not returned for 30 seconds.

```rust,ignore
let monitor = AuditMonitor::start(projector, AUDIT_SOURCE)?; // a source tag of its own
// Merge it with your other `Arrivals`, subscribe controls to `Tag::VenueInput`, and in
// `Engines::controls`:
if let Some(healthy) = node::audit_log_health(received, AUDIT_SOURCE) {
    controls.audit_log(healthy, received.now, &mut out)?;
}
```

[`tests/composition`](tests/composition/mod.rs) is a node composed this way.

Controls then holds a node-wide halt, `Reason::AuditLog`, until a healthy reading. No setting,
operator or emitter lifts it. A failure that healed before the node asked is still reported, so
the hold is placed and then released. Give the venue id `audit-log` to no venue and the source
tag to nothing else.

Starting the monitor and passing its readings on are the composition's part: without them nothing
places the hold. The node starts halted by its startup hold; release that only after the
monitor's first healthy reading.

## Tests

Database tests are ignored by default. Point them at a disposable PostgreSQL database, with a role
that can create schemas and roles:

```sh
PROJECTIONS_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
  cargo test -p projections-postgres --locked -- --ignored --test-threads=1
```

They cover the current-state tables, a rebuild equal to the incremental result, a record applied
twice, a failed batch leaving neither rows nor cursor, an unknown schema version and a role without
schema rights. For the strategy-record table they cover each decision's position and optional values
kept on replay and on rebuild, an upgrade from version 3 that backfills the decisions and leaves the
audit chain as it was, and a role without the table's rights, which rolls back the order and the
cursor. For the audit log they cover the listed kinds, a rebuild with identical hashes, a
changed, removed or swapped row, the findings, the hold placed and released for each of them,
the `audit-verify` command on an intact and a
damaged log, and a replayed run whose log equals the live one.
