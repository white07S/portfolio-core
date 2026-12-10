# projections-postgres

Read-side PostgreSQL tables for people and tools, and the projector that fills them from the
journal. A projection is derived and rebuildable: the journal is the one authority, nothing reads
these tables to make a decision, and a projector that stops or falls behind does not affect the
node.

## Tables

`MIGRATION` and then `FEE_MIGRATION` create these tables in the schema that holds the journal
tables (apply them after the journal migrations, each atomically, with your migration runner; the
schema version is 2):

| Table | One row per | Holds |
|---|---|---|
| `projection_position` | venue, account, instrument | the signed position after the latest booked execution |
| `projection_order` | client order id | the latest status and filled size; working orders are those whose status is not final |
| `projection_execution` | venue, account, execution id | each execution the node booked, with side, quantity, price and venue time |
| `projection_fee` | venue, account, fee id | the latest change of the fee: execution, currency, amount, status (`waiting`, `overdue` or `applied`), deadline while it waits, evidence |
| `projection_hold` | source engine, scope and reason | the latest change of the hold; the current holds are those with `placed` |
| `projection_cursor` | stream | the last journal position applied |

Quantities and prices are `numeric`, never floating point. Every row carries `seq`, the journal
position of the record that set it.

The tables and their columns are a versioned public contract; a change to them is a new schema
version.

To move from version 1 to 2, stop the projector, apply `FEE_MIGRATION`, grant the projector's role
the new table and start the new projector. The migration clears the cursors, so the projector
applies the journal again and fills `projection_fee` with the fees already recorded.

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
runs beside the node, on a connection and role of its own. `Settings` (`enabled`, default `false`, which the composition reads to decide whether to run the projector; `batch`, default 500; and the required `statement_timeout_ms`; unknown keys refused) is an argument
of the composition that runs it, and may be read with serde. `statement_timeout_ms` is at least one,
because PostgreSQL reads zero as no limit; `open` refuses more than `2147483647`.

## Database roles

Use a non-owner, non-superuser role without `BYPASSRLS` and without schema rights: `SELECT` on
`journal_stream` and `journal_turn`, and `SELECT`, `INSERT`, `UPDATE` and `DELETE` on the
`projection_*` tables. Migrations run under an owner role.

## Tests

Database tests are ignored by default. Point them at a disposable PostgreSQL database, with a role
that can create schemas and roles:

```sh
PROJECTIONS_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
  cargo test -p projections-postgres --locked -- --ignored --test-threads=1
```

They cover the current-state tables, a rebuild equal to the incremental result, a record applied
twice, a failed batch leaving neither rows nor cursor, an unknown schema version and a role without
schema rights.
