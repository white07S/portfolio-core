# Roadmap

| Release | Adds | State |
|---|---|---|
| v0.1.0 | `money`, `session`, `session-uds` | released |
| v0.2.0 | the [base types](../architecture.md#base-types) (`money`, `instruments`, `clock`, `ids`, `market-data`, `contracts`, `orders`, `portfolio`, `venue-access`); the node (`node`, `node-runtime`, `journal`, `cache`, `bus`, `timers`); the engines (`data-engine`, `strategy-engine`, `risk-engine`, `controls-engine`, `execution-engine`, `portfolio-engine`); the proof (`sim-venue`, `venue-contract`, `backtest`, `example-strategies`); the adapters (`journal-postgres`, `projections-postgres`, `outbox`, `inbox`, `connector-wire`, `connector-client`, `ibkr-mapping`, `facts-nats`, `closes-file`, `approval-http`, `notify-http`) | released |
| v0.3.0 | the cash of each currency, a connector's fee event and conversions of cash; adoption of the positions an account already holds; the operator's endpoint (`operator-http`, `signed-http`) and commands that expire; version 2 of the connector's order events and their translation; `accounting-file`; the orders port for shadow running; the history and repair of a bar stream; several instruments in the simulated venue and the backtest; cash movements and adoptions in a backtest's recording ([changelog](../../CHANGELOG.md#030)) | released |
| v0.4.0 | [`node-app`](../../rust/crates/node-app/README.md) and the [data-only example](data-only.md) with PostgreSQL, migrations, recovery, projections, audit checks and notices. Unix sessions and liveness across users, per-stream bar price grids and journal lookup by output position ([changelog](../../CHANGELOG.md#040)) | released |
| v0.5.0 | Notices when the node places or releases a hold, a startup check for the acceptor's socket directory in `session-uds` and an offline reader for existing streams in `journal-postgres` ([replay and migration notes](../../CHANGELOG.md#050)) | released |
| v0.5.1 | `node-app` adds `Config::open_reader` to read a stopped node's committed turns from its validated configuration ([changelog](../../CHANGELOG.md#051)) | released |
| v0.6.0 | `node-app` refuses a stream written under other replay rules and can [publish a data-only node's facts](../../rust/crates/node-app/README.md#data-publication) as [`node.data`](../../rust/crates/contracts/README.md) events; a daily history of up to 500 bars; local arrivals beside broker deliveries in `node-runtime`; a recovery keeps a missing bar that is past its grace ([changelog and migration notes](../../CHANGELOG.md#060)) | released |
| v0.7.0 | `node-app` runs the full profile in [shadow](../../rust/crates/node-app/README.md#run-the-full-profile-in-shadow) with `start_full`, which sends no order command: venue facts and signed messages, the two signed endpoints, the venue's read-only queries and their recovery after a restart, the opening of the books with adopted positions, and the movements and classifications files ([changelog and migration notes](../../CHANGELOG.md#070)) | released |
| later | Sending orders from `node-app`, a broker connector and the other items in [Not built yet](../architecture.md#not-built-yet) | planned |

The [release plan](../design/node-library.md#release-plan) proposes v0.8.0 for explicit live
delivery. The order the crates were built in is
in [Order of work](../architecture.md#order-of-work).
