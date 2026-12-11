# Roadmap

| Release | Adds | State |
|---|---|---|
| v0.1.0 | `money`, `session`, `session-uds` | released |
| v0.2.0 | the [base types](../architecture.md#base-types) (`money`, `instruments`, `clock`, `ids`, `market-data`, `contracts`, `orders`, `portfolio`, `venue-access`); the node (`node`, `node-runtime`, `journal`, `cache`, `bus`, `timers`); the engines (`data-engine`, `strategy-engine`, `risk-engine`, `controls-engine`, `execution-engine`, `portfolio-engine`); the proof (`sim-venue`, `venue-contract`, `backtest`, `example-strategies`); the adapters (`journal-postgres`, `projections-postgres`, `outbox`, `inbox`, `connector-wire`, `connector-client`, `ibkr-mapping`, `facts-nats`, `closes-file`, `approval-http`, `notify-http`) | released |
| later | what [Not built yet](../architecture.md#not-built-yet) lists, such as a broker connector and a program that composes the adapters into a node | planned |

What remains has no version numbers or order assigned yet. The order the crates were built in is
in [Order of work](../architecture.md#order-of-work).
