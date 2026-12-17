# strategy-engine

Restricted callbacks for trading strategies. It does no I/O and reads no clock: the node gives a
strategy one event at a time, the bytes of its own state and an `Emitter`, and judges everything
the strategy asks for. Nothing allocates after construction.

The application composes the implementations (a type that implements `Strategy`) and registers
each under a tag in the `strategy` settings. There is no plugin loading. Strategies are called in
ascending tag order, as the partition lists them.

## What a callback gets

A `Context` holds `now`, the strategy's tag and immutable `parameters`, the trading permission
(`Trading::Open`, `ReduceOnly` or `Halted`), a read-only `DataState` and the `Event`: an accepted
observation of one of its instruments, one of its timers, a fact about one of its orders, or a
fee, cash movement or conversion of one of its accounts. It
also gets its own state as a byte slice, as large as `capacity.state_bytes`, and an `Emitter`.
It gets no clock, storage, network, random source, other strategy's state, bank or proof. A
`Context` and an `Emitter` can be made only here. Rust cannot stop an implementation from
reading a clock or a socket by itself: that takes contract tests and review. `testing::Probe` is
a deterministic strategy and `testing::Recorder` an `Output` that keeps what it is given; run
your strategies through the same checks.

Facts reach a strategy while trading is halted, so it can keep its state and cancel. A fact the
node learns of while it finalizes a turn is queued with `record_disposition` (no strategy code
runs) and delivered later, one per firing of the strategy's notification timer, which is armed
for the earliest time after `now`.

An `Event::Fee`, `Event::Movement` or `Event::Conversion` is delivered after the book changed. It reaches a strategy
only if it is registered for the account. An applied fee whose `owner` you name reaches that
strategy alone; a waiting or overdue fee has no verified execution yet and reaches every strategy
of the account you deliver it to.

## What it may ask for

| Request | Refusal |
|---|---|
| `place`: a limit order for an account, instrument, side, quantity, limit price, phase/session and deadline | `StrategyScope` (account or instrument not registered), `UnsupportedIntent` (closing auction without `closing_auction`), `TradingHalted`, `IntentExpired` (deadline not after `now`) |
| `modify` the quantity, limit and deadline of an order | `TradingHalted`, `IntentExpired` |
| `cancel` an order | never refused |
| `schedule_timer` / `cancel_timer` of one of its own timers | `InvalidTimer`: not after `now`, or not one of its timers |
| `request_hold` of `ReduceOnly` or `Halt` | none; a request is never permission to trade |

The registered tag, never one the strategy names, is on every intent. A market price cannot be
proposed. An order or timer refusal returns `Disposition::Refused` and commits a coded output. The emitter keeps a failed output or a spent `capacity.emissions` and `deliver` then
returns an `Error`: roll the turn back. So does a callback that returns `StrategyFault`.

## Recording a decision

Set `strategy.registrations[].record` to `true` for each strategy whose decisions you want to
keep. This boolean defaults to `false`. Each call to `Emitter::record` spends one emission.
When disabled, it returns `Disposition::Refused(Refusal::RecordDisabled)` to the callback
and writes nothing, including no refusal notice.

For example, a strategy might define code 1 as “no signal” and use the first slot for the
number of bars it examined. Document the meaning and units of each code and slot with your strategy.

```rust
use strategy_engine::{DecisionRecord, Emitter, Failed, Output};

fn no_signal<O: Output>(out: &mut Emitter<'_, O>, bars: i64) -> Result<(), Failed> {
    out.record(DecisionRecord {
        code: 1,
        order: None,
        values: [Some(bars), None, None, None],
        instrument: None,
    })?;
    Ok(())
}
```

The node journals an accepted record with the registered tag and the turn's time. It
creates no order, booking or delivery. Read it as `node::OutputData::StrategyRecord`.

While the node runs, query [the current projection](../projections-postgres/README.md#tables).
For example, read the latest “no signal” decision for strategy 7 in one stream.

```sql
SELECT seq, at_ns, code, value_1 AS bars_examined
FROM projection_strategy_record
WHERE stream_id = decode('01010101010101010101010101010101', 'hex')
  AND strategy_tag = 7 AND code = 1
ORDER BY seq DESC
LIMIT 1;
```

The projector follows the journal asynchronously. Check `Status::projection_lag` if a
recent decision has yet to appear.

## Timers

A strategy's timer `local` (below `capacity.timers`) is the node timer `timer_number(tag, local)`.
It cannot name another strategy's timer or the notification timer, `NOTIFICATION_TIMER`. A
firing that does not match the deadline the strategy armed is an error.

## State

`StrategyState` is a `cache::State`: it reserves the state bytes, timer slots and pending facts
of every registration at construction and `copy_from` copies all of them, counters and queued
facts included, without allocating. `restore` takes saved strategies, which must be exactly the
registered ones with the same `state_schema_version`, and changes nothing if one does not fit.

## What a callback reads

Besides market data, the context gives three read-only views, filled from `Inputs::views`:
`orders` (the orders the strategy placed), `accounts` (the book of each account the strategy is
registered for; another account's book is `None`) and `attribution` (the positions risk
attributes to the strategy, per instrument over its accounts). The production chain fills all
three; a composition of your own fills what it passes in `Inputs::views`. A strategy raises its own coded notice with `Emitter::notice`.

Not built yet: data/account-fact subscriptions in the settings (the node's `Subscriptions`
choose what is delivered).

## Configuration

See the README at the repository root, "Configuration reference", under `strategy.`.

```rust
use strategy_engine::{Settings, StrategyState, StrategyTag};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let settings: Settings = serde_json::from_str(
    r#"{"registrations": [{"tag": 1, "implementation": "example", "version": 1,
        "state_schema_version": 1,
        "accounts": [{"venue": "XNAS", "account": "main"}], "instruments": ["ACME"],
        "capacity": {"state_bytes": 8, "pending": 2, "timers": 1, "emissions": 4}}]}"#,
)?;
let state = <StrategyState as cache::State>::try_new(&settings)?;
assert_eq!(state.strategy(StrategyTag(1)).map(|view| view.state.len()), Some(8));
# Ok(())
# }
```
