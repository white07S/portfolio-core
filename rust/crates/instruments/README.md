# instruments

Venue rules for instruments, separate from the values and arithmetic in `money`. This crate
depends on `ids` and `money`; it does no I/O and reads no clock.

`InstrumentSpec::new` takes a positive tick and lot, a nonnegative minimum notional, a settlement
`Currency`, and `PriceSign::Positive` or `PriceSign::Any`. There are no built-in instrument
definitions or defaults. Tick, lot and tick-table edges must fit the nine decimal places and
range of `money::Price` and `money::Quantity`; excess precision or range is refused.

Use `spec.price(decimal)` and `spec.quantity(decimal)` for grid-checked values,
`spec.round_price(decimal, mode)` for explicit rounding, and `spec.check_order(price, quantity)`
to recheck both values and the absolute notional floor. `InstrumentError` distinguishes venue
rule failures from `Value(money::MoneyError)` for numeric failures.

`TickTable` retains its independent tiered-grid API: `new`, `flat`, `parse`, `tick_at`, `on_grid`
and `round`. It supports at most 64 strictly increasing edges, starting at zero, with positive
increments. `parse` reads `edge:increment` pairs separated by semicolons, for example
`0:0.01;10:0.05`. It covers nonnegative prices; `on_grid` and `round` accept positive limits only.
Its rounding always checks the result against the band it lands in.

`Instrument` groups an `ids::InstrumentId`, its spec and its tick table. The table is queried
separately and does not replace the spec's fixed-tick check. `InstrumentSet::new` consumes a
vector at startup and refuses any repeated id, including identical entries. It stores a sorted
slice with no mutation API; `get` returns a borrowed instrument or `None` in logarithmic time
without allocating. An empty set is allowed. Instrument updates and calendars are not supported.

```rust
use ids::InstrumentId;
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::{Currency, Rounding};
use rust_decimal::Decimal;

let id = InstrumentId::new("EXAMPLE")?;
let tick = Decimal::new(1, 2);
let spec = InstrumentSpec::new(
    tick, Decimal::ONE, Decimal::new(10, 0), Currency::new("USD", 2)?, PriceSign::Positive,
)?;
let instruments = InstrumentSet::new(vec![Instrument {
    id, spec, tick_table: TickTable::flat(tick)?,
}])?;
let instrument = instruments.get(&id).ok_or("unknown instrument")?;
let price = instrument.spec.round_price(Decimal::new(10001, 3), Rounding::Down)?;
let quantity = instrument.spec.quantity(Decimal::ONE)?;
instrument.spec.check_order(price, quantity)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```
