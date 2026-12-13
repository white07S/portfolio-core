# Run a data-only node

The [Cargo example](../../rust/crates/node-app/examples/data_only.rs) collects made-up ACME
bars, misses a close, then restarts on the same journal to recover it. The connector,
Unix socket peer and notice receiver run in the example process. PostgreSQL is the only
service. There is no broker account, market session or NATS server. To send the data facts
to a broker, see [publish the data facts](#publish-the-data-facts).

## Prepare a disposable database

Use a Unix system with Git, rustup and PostgreSQL 17 tools (`initdb`, `pg_ctl` and
`psql`) on your path. Run as an ordinary user in one shell. The checkout pins the
[Rust toolchain](../../rust/rust-toolchain.toml).

```sh
git clone https://github.com/white07S/portfolio-core
cd portfolio-core/rust
rustup toolchain install
```

Create a temporary cluster that accepts connections only on a Unix socket in a private
directory. Local trust lets anyone with access to that directory act as any database role.
Use it only for this isolated example. Both the cluster and the example use private
directories under `/tmp` to keep Unix socket paths short. A long checkout path or
`TMPDIR` can exceed the platform's socket address limit.

```sh
work=$(mktemp -d /tmp/data-only.XXXXXXXX)
initdb -D "$work/db" -U postgres --auth-local=trust --auth-host=reject
pg_ctl -D "$work/db" -l "$work/log" -o "-c listen_addresses='' -k $work -p 5432" -w start
psql -X -h "$work" -p 5432 -U postgres -d postgres -v ON_ERROR_STOP=1 <<'SQL'
CREATE ROLE node_owner LOGIN;
CREATE ROLE node_writer LOGIN;
CREATE ROLE node_current LOGIN;
CREATE ROLE node_audit LOGIN;
CREATE SCHEMA node_data AUTHORIZATION node_owner;
SQL
```

Install the journal and projections before starting the node. The migration command takes
the **name** of the variable holding the owner's connection URL. The three runtime roles
get separate grants and row security policies.

```sh
db="localhost:5432/postgres?host=$work&options[search_path]=node_data"
OWNER_URL="postgres://node_owner@$db" cargo run --locked -p node-app --bin node-migrate -- \
    OWNER_URL node_writer node_current node_audit
```

## Run through a restart

```sh
export JOURNAL_URL="postgres://node_writer@$db"
export CURRENT_URL="postgres://node_current@$db"
export AUDIT_URL="postgres://node_audit@$db"
cargo run -p node-app --example data_only
```

The example starts with [minimal.json](../../rust/crates/node-app/examples/minimal.json).
It writes the three runtime URLs and fake connector token to temporary files with mode
`0600`, sets the file references and socket path, and adds a second source from a CSV
file for the `cross_source_price` detector. It omits `notify` to supply its own
recording `NoticePoster` and passes the assembled document through `Config::from_document`.

The example compares unadjusted closes on the instrument grid. In the separate
[all-options manifest](example-manifest.json), source 1 requests `adjusted_last`.
Source 2 supplies closes on the same adjustment basis, so both ACME bar streams use
`bar_price_step` of `"0.001"`. The detector requires matching grids.

1. **Ready for data.** The node has committed Start, a connected session and a healthy
   audit reading. The startup hold stays in force. There are no strategies and the
   guarded shadow dispatcher has no order transport.
2. **Missing bars.** Start checks the calendar before the connector supplies January 1
   and 2, 1970 as history. The overdue bars place one halt on ACME even though trading
   is already halted. The receiver records a critical `hold_placed` notice and loses
   the reply, even on retry. Its `hold_reason` is `{"finding":{"control":4,"number":3}}`,
   the holds control's ingress gap in this configuration. The next bar closes five
   seconds after the example sets up the calendar. Normally, only the CSV has that
   close and the grace timer records the miss 100 milliseconds later.
   The same hold still stands, so there is no second gap notice. The example requests
   shutdown and reaches the notice drain deadline with delivery still pending.
3. **Ready again.** The example adds the missing bar and calls `start_with_poster` again
   with the same document. The connector fetches only the missing date. The new baseline
   clears the missing-bar defect. The receiver acknowledges the pending notice using
   the same stream and position key, so retries have one effect.
4. **Stopped.** Once both projectors reach recovery, the example resolves the shutdown
   future, drains notices and saves a snapshot. Expect nine connector reads, six before
   restart, and at least three attempts for the same gap notice ID. The audit hold's
   placement and release have their own notice IDs on each run.

If the client attaches after the close, it requests all three bars together.
The missing bar holds back the whole range. The miss recorded at Start stays
open even if Start runs during grace. On restart the client fetches all three
bars again. Expect six reads in total, three before restart.

**Known gap in the data engine.** If the client attaches before the close but
Start commits after grace, the baseline for the two historical bars clears the
stream's missing-bar defect even though the third bar is overdue and missing.
The journal shows recovery and records no miss for that close until the next
check (here, the next Start). Meanwhile, the stream's freshness reads `Stale`
and the ACME hold placed on the first miss stays in force until an operator
releases it. [#395](https://github.com/white07S/portfolio-core/issues/395)
tracks the fix.

If the bar is still unavailable on restart and the miss remains open, the ACME
halt stays in force, the journal records no new miss and the receiver gets the
pending notice again with its original ID. The node is ready for input and
`Status::last_input_fault` reports `NoBar` for the missing close.

## Inspect the results

In a Rust program, keep the validated configuration and use
[`Config::open_reader`](../../rust/crates/node-app/README.md#read-a-stopped-nodes-journal)
after shutdown to read the committed turns from both runs in order. The reader
holds the writer lock until you close or drop it.

Read committed bars from `journal_turn`. The current projection tracks holds, while the
audit projection records control decisions and notices. This query uses the disposable
cluster's administrator to inspect all three.

```sh
psql -X -h "$work" -p 5432 -U postgres -d postgres -v ON_ERROR_STOP=1 <<'SQL'
SET search_path = node_data;
SELECT first_seq, output->'payload'->'fact'->'data' AS data_fact,
       output->'payload'->'notice' AS notice
FROM journal_turn
CROSS JOIN LATERAL jsonb_array_elements(convert_from(document, 'UTF8')::jsonb->'outputs') AS output
WHERE output->'payload'->'fact' ? 'data' OR output->'payload' ? 'notice'
ORDER BY first_seq, (output->>'seq')::bigint;
SELECT reason, placed, state FROM projection_hold WHERE reason = 'startup';
SELECT c.applied_end, a.applied_end AS audit_end, a.broken_at
FROM projection_cursor c JOIN projection_audit_head a USING (stream_id);
SELECT seq, acknowledged FROM journal_obligation;
SELECT count(*) FROM outbox;
SQL
```

Look for three admitted bars from source 1 and one close from source 2. Source 1's
last recovery has sequence 3 and generation 3 (generation 2 if all three bars
arrived together after restart). The startup hold is placed and halted,
`broken_at` is null, notices are acknowledged and the outbox is empty. The final Stop
turn can leave a cursor just behind the journal end.

The [acceptance tests](../../rust/tests/data_only.rs) also check the audit chain and
reject any command request. They cover attachment before and after the close,
Start before and after the grace deadline, and a restart with the bar still
missing. They run in the database job. To run them on fresh schemas in this
cluster, use the same shell.

```sh
JOURNAL_TEST_DATABASE_URL="postgres://postgres@localhost:5432/postgres?host=$work" \
    cargo test --locked -p adapter-acceptance --test data_only -- --ignored
```

## Publish the data facts

A data-only node can send each committed data fact to a NATS JetStream stream. The example
program does not do this. For a program of your own:

1. Create a relay role and name it last when you migrate the schema:

   ```sh
   psql -X -h "$work" -p 5432 -U postgres -d postgres -c 'CREATE ROLE node_relay LOGIN'
   OWNER_URL="postgres://node_owner@$db" cargo run --locked -p node-app --bin node-migrate -- \
       OWNER_URL node_writer node_current node_audit node_relay
   export RELAY_URL="postgres://node_relay@$db"
   ```

2. Start a JetStream server and create a stream for the subject:

   ```sh
   nats-server -js -a 127.0.0.1 &
   nats stream add NODE_DATA --subjects data.example --dupe-window 1h --defaults
   ```

3. Add the section to the node's configuration, before the stream is first opened:

   ```json
   "publication": {
     "relay": {"env": "RELAY_URL"},
     "urls": ["nats://127.0.0.1:4222"],
     "publisher": "example-node",
     "subject": "data.example"
   }
   ```

4. Start the node. `nats stream view NODE_DATA` shows the events. The node's README says
   [what a reader may rely on](../../rust/crates/node-app/README.md#data-publication) and
   how to resume a parked row.

## Clean up

Both stops and the restart happen automatically within one invocation. A new invocation
chooses new temporary paths, a new connector port and a new calendar. These belong to
the manifest, so start with a fresh cluster for another demonstration. For a program
with persistent bindings, see [restore and shutdown](../../rust/crates/node-app/README.md#run-a-data-only-node).

```sh
unset JOURNAL_URL CURRENT_URL AUDIT_URL db
pg_ctl -D "$work/db" -m fast -w stop && rm -rf -- "${work:?}"
unset work
```
