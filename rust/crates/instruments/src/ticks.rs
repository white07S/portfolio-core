//! A tiered price grid: some venues let the minimum price step grow with the price. The grid is
//! a list of (lower price edge, increment) pairs; the step for a price is the increment of the
//! highest edge at or below it. It applies to prices at or above zero.

use rust_decimal::Decimal;

use money::{Price, Rounding, round_to_step};

use crate::InstrumentError;

/// A tiered tick table: edges strictly increasing from 0, increments positive.
/// Every edge and increment must fit the fixed-point price range and precision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickTable {
    steps: Vec<(Decimal, Decimal)>,
}

impl TickTable {
    /// The most steps a table may have: it bounds input read from a venue or a file. Real
    /// tiered grids have a handful.
    pub const MAX_STEPS: usize = 64;

    /// One increment at every price.
    pub fn flat(tick: Decimal) -> Result<Self, InstrumentError> {
        Self::new(vec![(Decimal::ZERO, tick)])
    }

    pub fn new(mut steps: Vec<(Decimal, Decimal)>) -> Result<Self, InstrumentError> {
        let ok = !steps.is_empty()
            && steps.len() <= Self::MAX_STEPS
            && steps.first().is_some_and(|(edge, _)| edge.is_zero())
            && steps.iter().all(|(_, inc)| *inc > Decimal::ZERO)
            && steps.windows(2).all(|w| matches!(w, [a, b] if a.0 < b.0));
        if ok {
            for (edge, increment) in &mut steps {
                *edge = Price::from_decimal(*edge)?.to_decimal();
                *increment = Price::from_decimal(*increment)?.to_decimal();
            }
            Ok(Self { steps })
        } else {
            Err(InstrumentError::InvalidTickTable)
        }
    }

    /// Reads `edge:increment` pairs separated by `;` (`0:0.001;2:0.002;20:0.01`). Numbers are
    /// read exactly: one with more digits than a decimal holds is refused, not rounded.
    pub fn parse(text: &str) -> Result<Self, InstrumentError> {
        let mut steps = Vec::new();
        for pair in text.split(';') {
            if steps.len() == Self::MAX_STEPS {
                return Err(InstrumentError::InvalidTickTable);
            }
            let (edge, inc) = pair
                .trim()
                .split_once(':')
                .ok_or(InstrumentError::InvalidTickTable)?;
            let exact =
                |s: &str| Decimal::from_str_exact(s.trim()).map_err(|_| InstrumentError::InvalidTickTable);
            steps.push((exact(edge)?, exact(inc)?));
        }
        Self::new(steps)
    }

    /// The increment that applies at `price` (`None` for a negative price).
    #[must_use]
    pub fn tick_at(&self, price: Decimal) -> Option<Decimal> {
        if price < Decimal::ZERO {
            return None;
        }
        self.steps
            .iter()
            .rev()
            .find(|(edge, _)| *edge <= price)
            .map(|(_, inc)| *inc)
    }

    /// Whether `price` is a valid limit: positive and a multiple of its own increment.
    #[must_use]
    pub fn on_grid(&self, price: Decimal) -> bool {
        Price::from_decimal(price).is_ok()
            && price > Decimal::ZERO
            && self
                .tick_at(price)
                .and_then(|t| price.checked_rem(t))
                .is_some_and(|r| r.is_zero())
    }

    /// Puts `price` on the grid in the named direction: `Down` for a buy limit (never pay more
    /// than asked), `Up` for a sell limit. Rounding at a band edge can land in the next band;
    /// the result is checked against its own band and refused if off it.
    pub fn round(&self, price: Decimal, mode: Rounding) -> Result<Decimal, InstrumentError> {
        let tick = self.tick_at(price).ok_or(InstrumentError::NonPositivePrice)?;
        let out = round_to_step(price, tick, mode)?.normalize();
        Price::from_decimal(out)?;
        if self.on_grid(out) {
            Ok(out)
        } else {
            Err(InstrumentError::OffTick)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str_exact(s).expect("test literal")
    }

    // An invented grid for the tests.
    const TIERED: &str = "0:0.0002;1:0.001;4:0.002;12:0.004;20:0.01";

    #[test]
    fn the_band_of_the_price_decides_its_step() {
        let t = TickTable::parse(TIERED).expect("table");
        assert_eq!(t.tick_at(dec("3.99")), Some(dec("0.001")));
        assert_eq!(
            t.tick_at(dec("4")),
            Some(dec("0.002")),
            "an edge belongs to the band above"
        );
        assert_eq!(t.tick_at(dec("30")), Some(dec("0.01")));
        assert!(t.on_grid(dec("30.01")) && !t.on_grid(dec("30.005")));
        assert!(t.on_grid(dec("7.002")) && !t.on_grid(dec("7.001")));
        assert!(!t.on_grid(Decimal::ZERO));
        assert_eq!(
            TickTable::parse("0:0.02").expect("flat").tick_at(dec("80")),
            Some(dec("0.02"))
        );
    }

    #[test]
    fn rounding_follows_the_band_and_its_direction() {
        let t = TickTable::parse(TIERED).expect("table");
        assert_eq!(t.round(dec("30.0149"), Rounding::Down), Ok(dec("30.01")));
        assert_eq!(t.round(dec("30.0101"), Rounding::Up), Ok(dec("30.02")));
        // Just below an edge, rounding up lands on the edge, which is on the next band's grid.
        assert_eq!(t.round(dec("19.998"), Rounding::Up), Ok(dec("20")));
        // Many digits below a grid point: still down, never onto the point.
        assert_eq!(
            t.round(dec("30.0199999999999999999999999"), Rounding::Down),
            Ok(dec("30.01"))
        );
    }

    #[test]
    fn malformed_tables_are_refused() {
        for bad in [
            "",
            "label: 0:0.01",
            "0:0",
            "0.5:0.001",
            "0:0.01;5:0.02;5:0.03",
            "0:0.01;3:0.02;2:0.03",
            "0:x",
            "0;0.01",
            "0:0.12345678901234567890123456789",
        ] {
            assert_eq!(
                TickTable::parse(bad),
                Err(InstrumentError::InvalidTickTable),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_step_limit_holds_exactly() {
        let table = |n: usize| (0..n).map(|i| format!("{i}:0.01")).collect::<Vec<_>>().join(";");
        assert!(TickTable::parse(&table(TickTable::MAX_STEPS)).is_ok());
        assert_eq!(
            TickTable::parse(&table(TickTable::MAX_STEPS + 1)),
            Err(InstrumentError::InvalidTickTable)
        );
    }
}
