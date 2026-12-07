# market-data

Fixed-size, allocation-free `Copy` values for bars, quotes and trades. Each event carries a
`Header`: an `ids::InstrumentId`, a compact `SourceTag`, the source's event time and the node's
receive time as `clock::Timestamp`. The node maps source tags to configured feed names at
startup; every `u16` tag is available, including zero.

Constructors accept typed values only. `money::Price`, `Quantity` and `Size` enforce their
representation rules. **Cross-field checks belong to the validators at the data port**:
high against low, crossed quotes, time ordering and staleness are not checked here. These
events carry observations, not proof that the data passed validation. Constructors do not
read a clock or round values.

```rust
use clock::Timestamp;
use ids::InstrumentId;
use market_data::{Aggressor, Bar, Header, Quote, SourceTag, Trade};
use money::{Price, Quantity, Size};
use rust_decimal::Decimal;

let header = Header::new(
    InstrumentId::new("EXAMPLE")?,
    SourceTag::new(1),
    Timestamp::from_unix_nanos(1_700_000_000_000_000_001),
    Timestamp::from_unix_nanos(1_700_000_000_000_000_002),
);
let price = Price::from_decimal(Decimal::new(100_25, 2))?;
let quantity = Quantity::from_decimal(Decimal::from(2))?;
let trade = Trade::new(header, price, quantity, Aggressor::Unknown);
let quote = Quote::new(header, Some((price, quantity)), None);
assert_eq!(trade.header, quote.header);
assert_eq!(quote.ask, None); // An empty side, not a zero quantity.

// event_time is the bar's close. An explicit open time also fits calendar periods.
let bar = Bar::new(
    header,
    Timestamp::from_unix_nanos(1_699_999_940_000_000_001),
    price, price, price, price,
    Size::ZERO,
);
assert_eq!(bar.volume, Size::ZERO);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Tests pin the sizes of the header, tags, aggressor and events to catch accidental growth.
The memory layout is not a wire format: adapters must encode fields explicitly.
