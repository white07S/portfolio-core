# example-strategies

Plain textbook strategies that show what a strategy of your own needs, and a small tool that
backtests them. Neither is tuned, and nothing in them is advice about trading. The library
depends on the strategy interface and the types it hands a strategy, and on nothing of the node;
`default-features = false` leaves the tool and its dependencies out.

## The bar strategy: a moving-average crossover

`MovingAverageCrossover` trades one instrument on closed bars of one bar stream, long or flat.
It keeps the last `slow` closes in its own state and compares the mean of the last `fast` of
them with the mean of all of them, by cross-multiplying the sums, so nothing is divided.

- **Buy** `quantity`, when flat, if the fast mean rises above the slow one: it was at or below it
  at the bar before. The first bar that fills the window only records how the means compare.
- **Sell** the whole position while the fast mean is below the slow one, so a sale that did not
  fill is asked for again at the next bar.
- Orders are limit orders at the close of the bar they answer, with a deadline `order_ttl` after
  it. While one of the strategy's orders is open it places no other.
- A bar that closes no later than the last one it took, such as a correction, is ignored.
- Every admitted bar enters the window and moves the comparison, but only a current bar is
  decided on. A stream that starts with earlier bars, or is repaired with them, fills the window
  from them. A repaired bar and the live bar after it are both admitted current, and at a start
  inside that span the two newest bars both are, so the strategy may decide on a bar that is a
  day old and, with one order at a time, then skip the live bar. One that must act once for each
  bar compares the bar's close with the one it expects.

### Registration

A registration in the node's `strategy` settings names
`"implementation": "moving_average_crossover"`, `"version": 2`, `"state_schema_version": 1`, the
account and instrument, and a capacity with at least `24 + 16 * slow` `state_bytes` and one
`emissions`. All of these `parameters` are required, as text:

| Parameter | Meaning | Example |
|---|---|---|
| `venue`, `account` | The account to trade; the registration must list it. | `V1`, `A1` |
| `instrument` | The instrument to trade; the registration must list it. | `ACME` |
| `fast` | Closes in the fast mean, at least 1. | `2` |
| `slow` | Closes in the slow mean, more than `fast`. | `4` |
| `quantity` | What to buy, an exact decimal above zero. | `10` |
| `session`, `occurrence` | The session occurrence of the calendar's continuous phase the orders are for. | `1`, `1` |
| `order_ttl` | Nanoseconds an order may work. | `15000000000` |

`MovingAverageCrossover::check` refuses a registration that does not fit, a parameter name it
does not know included, which a program does at start-up. Two limits follow from the strategy interface and the bar fill rules:

- A strategy is not told the calendar, so `session` and `occurrence` are fixed: one registration
  trades one occurrence, such as one day.
- An order can fill on the bar after the one it answers at the earliest, so `order_ttl` and the
  node's `execution.command_ttl` must both be longer than a bar.

## The quote strategy: mean reversion on the midpoint

`MidpointMeanReversion` trades one instrument on its quotes, long or flat. It keeps the last
`window` midpoints in its own state, the newest quote included, and compares prices with their
mean by multiplying the price by `window`, so nothing is divided.

- **Buy** `quantity`, when flat, if the ask is more than `ticks` ticks below the mean. The limit
  is the ask.
- **Sell** the whole position if the bid is at or above the mean. The limit is the bid, and a
  sale that did not fill is asked for again while that holds.
- Orders have a deadline `order_ttl` after the quote they answer. While one of the strategy's
  orders is open it places no other, so an order larger than the size shown fills in parts, on
  that quote and the later ones, until it is filled or its deadline passes.
- It takes only a quote the data engine would price from: both sides, current, and with no
  unresolved defect such as a gap. Give the instrument one quote stream.

### Registration

A registration names `"implementation": "midpoint_mean_reversion"`, `"version": 1`,
`"state_schema_version": 1`, the account and instrument, and a capacity with at least
`16 + 16 * window` `state_bytes` and one `emissions`. All of these `parameters` are required, as
text. `venue`, `account`, `instrument`, `quantity`, `session`, `occurrence` and `order_ttl` mean
what they do for the [bar strategy](#registration), and:

| Parameter | Meaning | Example |
|---|---|---|
| `window` | Midpoints in the mean, at least 2. | `4` |
| `tick` | The price of one tick, an exact decimal above zero. A strategy is not told the instrument's grid, so give its tick size here. | `0.01` |
| `ticks` | How many ticks below the mean the ask must be more than, at least 0. | `2` |

`MidpointMeanReversion::check` refuses a registration that does not fit, as the bar strategy's
does.

## The tool: `example-backtest`

The tool is part of this crate, as the backtest library never names a strategy and the tool has
to compose one. From `rust/`:

```sh
mkdir -p output/bars
cargo run -p example-strategies -- run \
    crates/example-strategies/examples/bars/recording \
    crates/example-strategies/examples/bars/settings.toml \
    output/bars/journal.jsonl --verify
cargo run -p example-strategies -- report output/bars/journal.jsonl output/bars/report
```

`run` reads a [recording](../backtest/README.md#format) and a settings file, writes the journal
of the run (replacing the file, and making no directory), and with `--verify` replays it from
genesis and from a snapshot and fails on any difference
([the self-check](../backtest/README.md#the-self-check)). It also fails if a turn of the run was
not applied. `report` reads the journal alone and writes the
[four report files](../backtest/README.md#the-report).

The journal file is [JSON Lines](https://jsonlines.org): the manifest, then one turn on each
line. The tool's journals hold at most 1024 outputs in a turn, a manifest of 256 KiB and a
snapshot of 4 MiB; `node.outputs` must be within the first.

### Settings file

A TOML file. There are no defaults. [`config-schema.json`](config-schema.json) describes what
this crate adds to a node's settings, the `journal` table and the strategy's parameters.

| Table | Meaning |
|---|---|
| `node`, `audit_monitor`, `data`, `strategy`, `risk`, `controls`, `execution`, `portfolio`, `definitions`, `calendar` | The [node's setup](../backtest/README.md#configuration), in the same shape. `audit_monitor` is left out while the audit log is off. |
| `backtest` | The run's [`RunSettings`](../backtest/README.md#configuration). |
| `journal.turns` | The most turns the run may commit, such as `512`. |
| `journal.bytes` | The room for their encoded documents, such as `4194304`. |
| `journal.obligations` | The most commands the run may send, such as `64`. |

## The example runs

### Bars

[`examples/bars`](examples/bars) holds made-up settings, fourteen 10-second bars and the report
they give, in `expected/`. With `fast` 2 and `slow` 4:

| Bar closes at | Close | Fast mean | Slow mean | What happens |
|---|---|---|---|---|
| 60 s | 20.00 | 19.80 | 19.775 | Rises above: buy 10 at a limit of 20. |
| 70 s | 20.40 | 20.20 | 19.925 | The order fills at this bar's open, 20.00. |
| 110 s | 20.20 | 20.40 | 20.65 | Falls below: sell 10 at a limit of 20.20. |
| 120 s | 19.80 | 20.00 | 20.40 | The order fills at this bar's open, 20.20. |

With a fee of 0.01 a unit, the book ends flat with 1001.80 of its 1000 USD.

### Quotes

[`examples/ticks`](examples/ticks) holds made-up settings, ten quotes a second apart and the
report they give, in `expected/`. With `window` 4 and `ticks` 2 of 0.01:

| Quote at | Bid x size | Ask x size | Mean of midpoints | What happens |
|---|---|---|---|---|
| 5 s | 19.89 x 20 | 19.91 x 4 | 19.975 | The ask is more than 0.02 below: buy 10 at a limit of 19.91. 4 fill. |
| 6 s | 19.89 x 20 | 19.91 x 8 | 19.95 | The remaining 6 fill. |
| 7 s | 19.94 x 7 | 19.96 x 20 | 19.9375 | The bid is at or above: sell 10 at a limit of 19.94. 7 fill. |
| 8 s | 19.95 x 20 | 19.97 x 20 | 19.9275 | The remaining 3 fill, at this bid. |

With a fee of 0.01 a unit, the book ends flat with 1000.13 of its 1000 USD. Run it with the
commands above, with `ticks` in place of `bars`.
