use money::{Currency, MoneyError, Price, Quantity, Rounding, notional, round_to_step};
use rust_decimal::Decimal;

use crate::InstrumentError;

/// Whether an instrument's prices may be zero or negative (some spreads and contracts trade
/// below zero), or must be positive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceSign {
    Positive,
    Any,
}

/// What the venue accepts for one instrument. Built at run time from the venue's instrument
/// data, never hard-coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstrumentSpec {
    tick: Decimal,
    lot: Decimal,
    min_notional: Decimal,
    settlement: Currency,
    sign: PriceSign,
}

impl InstrumentSpec {
    /// Tick and lot must be positive and fit nine decimal places and the value range.
    /// The nonnegative notional floor retains Decimal's range and precision.
    pub fn new(
        tick: Decimal,
        lot: Decimal,
        min_notional: Decimal,
        settlement: Currency,
        sign: PriceSign,
    ) -> Result<Self, InstrumentError> {
        if tick <= Decimal::ZERO || lot <= Decimal::ZERO || min_notional < Decimal::ZERO {
            return Err(InstrumentError::InvalidSpec);
        }
        // A venue grid must be representable by the values checked against it.
        let tick = Price::from_decimal(tick)?.to_decimal();
        let lot = Quantity::from_decimal(lot)?.to_decimal();
        Ok(Self {
            tick,
            lot,
            min_notional,
            settlement,
            sign,
        })
    }

    /// The price step: every price is a multiple of it.
    #[must_use]
    pub fn tick(&self) -> Decimal {
        self.tick
    }

    /// The quantity step: every order and fill quantity is a multiple of it.
    #[must_use]
    pub fn lot(&self) -> Decimal {
        self.lot
    }

    #[must_use]
    pub fn settlement(&self) -> Currency {
        self.settlement
    }

    /// The last value check before an order leaves. `Price` and `Quantity` do not remember
    /// their spec, so both grids are checked again here, then the notional floor (on the
    /// notional's size, for an instrument that trades below zero).
    pub fn check_order(&self, price: Price, qty: Quantity) -> Result<(), InstrumentError> {
        self.price(price.to_decimal())?;
        self.quantity(qty.to_decimal())?;
        if notional(price, qty).abs_below(self.min_notional) {
            return Err(InstrumentError::BelowMinNotional);
        }
        Ok(())
    }

    /// Accepts only a representable price already on the tick grid with the allowed sign.
    pub fn price(&self, raw: Decimal) -> Result<Price, InstrumentError> {
        let price = Price::from_decimal(raw)?;
        self.check_sign(raw)?;
        let rem = raw.checked_rem(self.tick).ok_or(MoneyError::Overflow)?;
        if !rem.is_zero() {
            return Err(InstrumentError::OffTick);
        }
        Ok(price)
    }

    /// Accepts only a positive, representable quantity already on the lot grid.
    pub fn quantity(&self, raw: Decimal) -> Result<Quantity, InstrumentError> {
        let quantity = Quantity::from_decimal(raw)?;
        let rem = raw.checked_rem(self.lot).ok_or(MoneyError::Overflow)?;
        if !rem.is_zero() {
            return Err(InstrumentError::OffLot);
        }
        Ok(quantity)
    }

    /// Rounds onto the tick grid with the named mode, then checks range and sign.
    /// A passive buy rounds `Down`, a passive sell `Up`.
    pub fn round_price(&self, raw: Decimal, mode: Rounding) -> Result<Price, InstrumentError> {
        self.price(round_to_step(raw, self.tick, mode)?)
    }

    /// Check just the instrument's sign rule, including for prices on a separate data grid.
    pub fn check_sign(&self, price: Decimal) -> Result<(), InstrumentError> {
        match self.sign {
            PriceSign::Positive if price <= Decimal::ZERO => Err(InstrumentError::NonPositivePrice),
            PriceSign::Positive | PriceSign::Any => Ok(()),
        }
    }
}
