//! From the broker's market-data records to the data interface's types, and the broker's error
//! text to the interface's errors. Pure: no I/O.

use connector_wire::data::{ApiError, ContractDetails, DailyBar};
use jiff::civil::Date;

use crate::Refusal;
use crate::number::{clip, decimal_of};
use crate::records::{BarRecord, ContractRecord};

/// The longest hours text passed on: more than the broker ever sends.
const MAX_HOURS_TEXT: usize = 4000;

/// The bars of `records` between `from` and `to`, both included, in the order given. The broker's
/// answer for a request is a little wider than the dates asked for (see [`crate::window`]).
pub fn daily_bars(records: &[BarRecord], from: Date, to: Date) -> Result<Vec<DailyBar>, Refusal> {
    let mut bars = Vec::with_capacity(records.len());
    for b in records.iter().filter(|b| from <= b.date && b.date <= to) {
        bars.push(DailyBar {
            date: b.date,
            open: decimal_of(b.open)?,
            high: decimal_of(b.high)?,
            low: decimal_of(b.low)?,
            close: decimal_of(b.close)?,
            volume: decimal_of(b.volume)?,
        });
    }
    Ok(bars)
}

/// The broker's hours list as one text; a list too long is refused, never cut in the middle.
fn whole(items: &[String]) -> Result<String, Refusal> {
    let text = items.join(";");
    if text.len() > MAX_HOURS_TEXT {
        return Err(Refusal::new("the broker's hours text is too long"));
    }
    Ok(text)
}

/// A contract's details. Free text is clipped to a fixed length.
pub fn contract_details(c: &ContractRecord) -> Result<ContractDetails, Refusal> {
    Ok(ContractDetails {
        conid: c.conid,
        symbol: clip(&c.symbol, 40),
        sec_type: c.sec_type.clone(),
        long_name: clip(&c.long_name, 200),
        primary_exchange: clip(&c.primary_exchange, 20),
        currency: clip(&c.currency, 10),
        local_symbol: clip(&c.local_symbol, 40),
        trading_class: clip(&c.trading_class, 40),
        min_tick: decimal_of(c.min_tick)?,
        valid_exchanges: c.valid_exchanges.iter().map(|e| clip(e, 20)).collect(),
        time_zone: clip(&c.time_zone, 40),
        trading_hours: whole(&c.trading_hours)?,
        liquid_hours: whole(&c.liquid_hours)?,
    })
}

/// The data-interface error for a failure the broker reported in text.
#[must_use]
pub fn broker_error(text: &str) -> ApiError {
    // Error 200: "No security definition has been found for the request".
    if text.contains("No security definition") {
        ApiError::NotFound {}
    } else {
        Refusal::new(text).into()
    }
}
