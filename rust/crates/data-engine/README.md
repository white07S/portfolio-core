# data-engine

The one admission path for market data. It does no I/O and reads no clock: you pass the source
bound to the ingress that delivered a record, the processing time and the record. It checks the
record, keeps the latest accepted observation of each configured stream in a bounded
`cache::State`, and writes the outcome to your `Output`. Nothing allocates after construction. An
observation is not permission to trade.

An `Observation` is a `market-data` quote, trade or bar (a bar names its interval) with the
instrument revision, stream generation and sequence number. A stream is a source, instrument and
event kind. Its `Continuity` is declared: `Native` sequence numbers come from the source;
`IngressCounter` numbers come from the adapter and say nothing about loss upstream.

## Checks

They run in this order and never sort, repair or round a record. A refused record does not move
the cursor or replace the latest observation. "Hold" is a request for a halt of the instrument,
or of the node if the instrument is not configured.

| Check | Outcome |
|---|---|
| source, stream, instrument, revision | `UnknownSource`, `WrongSource`, `UnknownInstrument`, `UnknownStream`, `UnknownRevision`; hold |
| shape, price sign and grid, quantity lot (not bar volume) | `InvalidShape`: also a crossed quote, or a bar without `open_time` before its close and `low` ≤ `open`, `close` ≤ `high` |
| configured inclusive bounds | `DataBounds` |
| same sequence as the latest, same contents (receive time aside) | `DuplicateData` |
| same sequence, other contents | `DuplicateConflict`; hold |
| lower sequence, or another generation | `OutOfOrder`; hold |
| skipped sequence numbers | accepted with `GAP` and the missing range; hold |
| event time before the latest | `TimeRegression`; hold |
| a bar at the latest close time | `BarRevisionUnsupported` |
| received after `now`, or event time beyond receive time plus `max_clock_skew` | `FutureData`; hold |
| event time ahead within the skew | accepted with `CLOCK_SKEW` |
| a quote with a side missing | accepted with `ONE_SIDED` |

`GAP`, `CONFLICT` and `OUT_OF_ORDER` stay with the stream: a later good record does not clear
them. Recovery, which would clear them and start a new generation, is not built yet.

## Reference prices

`DataState::reference` returns the price of the one configured stream, without fallback, if its
observation is of the selected revision, has no defect and is current. A midpoint needs both
sides and must be exact in a `Price`; it need not be on the tick grid. Continuity does not
matter. Calendar freshness is not built yet, so you give the verdict: `Freshness::Current`,
`Stale` or `Unknown`; only `Current` gives a price.

```rust
use std::sync::Arc;

use data_engine::{DataConfig, DataState, Freshness, Revision, Settings, Unusable};
use ids::InstrumentId;
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::Currency;
use rust_decimal::Decimal;

# fn settings() -> Settings {
#     serde_json::from_str(r#"{"capacity":{"instruments":1,"revisions":1,"streams":1},
#     "streams":[{"source":1,"instrument":"ACME","revision":1,"kind":"quote",
#     "continuity":"native","generation":1,"baseline_sequence":0,
#     "bounds":{"min_price":"1","max_price":"100","max_quantity":"10"}}],
#     "references":[{"instrument":"ACME","source":1,"field":"midpoint"}]}"#).unwrap()
# }
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let id = InstrumentId::new("ACME")?;
let tick = Decimal::new(1, 2);
let usd = Currency::new("USD", 2)?;
let instrument = Instrument {
    id,
    spec: InstrumentSpec::new(tick, Decimal::ONE, Decimal::ZERO, usd, PriceSign::Positive)?,
    tick_table: TickTable::flat(tick)?,
};
let config = DataConfig {
    settings: settings(), // the `data` section of your configuration
    revisions: Arc::from([Revision {
        revision: 1,
        instruments: InstrumentSet::new(vec![instrument])?,
    }]),
};
let state = <DataState as cache::State>::try_new(&config)?;
assert_eq!(state.reference(&id, Freshness::Current), Err(Unusable::NoObservation));
# Ok(())
# }
```

`admit` takes a record and `select_revision` another preloaded definition of an instrument. The
[`node`](../node/README.md) crate implements `Output` for its data emitter and saves the
partition in snapshots. The settings are listed in the
[configuration reference](../../../README.md#configuration-reference).
