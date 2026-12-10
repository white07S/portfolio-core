//! The one book of a run as its facts leave it: cash, positions, realized profit and fees. Each
//! balance is the one the journal recorded after a booking.

use std::collections::BTreeMap;

use contracts::OrderSide;
use ids::InstrumentId;
use money::arithmetic::{exact_add, exact_mul, exact_sub};
use money::{Currency, MoneyError, Price};
use portfolio::{Balance, FeeChange, MovementChange};
use portfolio_engine::PortfolioChange;
use rust_decimal::Decimal;

/// A position as its last booked fill left it.
#[derive(Clone, Copy)]
struct Position {
    quantity: Decimal,
    realized: Balance,
    /// The notional bought less the notional sold.
    spent: Decimal,
}

/// An open position and what it cost.
#[derive(Clone, Copy)]
pub(crate) struct Open {
    pub instrument: InstrumentId,
    pub quantity: Decimal,
    /// Whatever lots the book closes, `spent + realized` is the cost of those still open.
    pub cost_basis: Decimal,
}

#[derive(Default)]
pub(crate) struct Holdings {
    cash: Vec<Balance>,
    positions: BTreeMap<InstrumentId, Position>,
    fees: Vec<Balance>,
    /// The book's revision after its last booking.
    pub(crate) revision: u64,
}

fn set(balances: &mut Vec<Balance>, balance: Balance) {
    match balances
        .iter_mut()
        .find(|held| held.currency() == balance.currency())
    {
        Some(held) => *held = balance,
        None => balances.push(balance),
    }
}

impl Holdings {
    pub(crate) fn opening(cash: Vec<Balance>) -> Self {
        Self {
            cash,
            ..Self::default()
        }
    }

    pub(crate) fn filled(&mut self, fill: &PortfolioChange) -> Result<(), MoneyError> {
        let notional = exact_mul(fill.filled.to_decimal(), fill.price.to_decimal())?;
        let spent = self
            .positions
            .get(&fill.instrument)
            .map_or(Decimal::ZERO, |position| position.spent);
        let spent = match fill.side {
            OrderSide::Buy => exact_add(spent, notional)?,
            OrderSide::Sell => exact_sub(spent, notional)?,
        };
        let position = Position {
            quantity: fill.quantity,
            realized: fill.realized,
            spent,
        };
        self.positions.insert(fill.instrument, position);
        set(&mut self.cash, fill.cash);
        self.revision = fill.revision;
        Ok(())
    }

    pub(crate) fn fee(&mut self, fee: &FeeChange) {
        let currency = fee.amount.currency();
        set(&mut self.cash, Balance::new(fee.cash, currency));
        set(&mut self.fees, Balance::new(fee.applied_fees, currency));
        self.revision = fee.revision;
    }

    pub(crate) fn moved(&mut self, movement: &MovementChange) {
        let currency = movement.amount.currency();
        set(&mut self.cash, Balance::new(movement.cash, currency));
        self.revision = movement.revision;
    }

    pub(crate) fn cash(&self) -> &[Balance] {
        &self.cash
    }

    /// The open positions held in `currency`.
    pub(crate) fn open(&self, currency: Currency) -> impl Iterator<Item = Result<Open, MoneyError>> {
        self.positions
            .iter()
            .filter(move |(_, position)| {
                !position.quantity.is_zero() && position.realized.currency() == currency
            })
            .map(|(instrument, position)| {
                Ok(Open {
                    instrument: *instrument,
                    quantity: position.quantity,
                    cost_basis: exact_add(position.spent, position.realized.amount())?,
                })
            })
    }

    pub(crate) fn realized(&self, currency: Currency) -> Result<Decimal, MoneyError> {
        self.positions
            .values()
            .filter(|position| position.realized.currency() == currency)
            .try_fold(Decimal::ZERO, |total, position| {
                exact_add(total, position.realized.amount())
            })
    }

    pub(crate) fn fees(&self, currency: Currency) -> Decimal {
        self.fees
            .iter()
            .find(|fees| fees.currency() == currency)
            .map_or(Decimal::ZERO, |fees| fees.amount())
    }

    /// Cash plus the position at `price`; unknown without a price for an open position.
    pub(crate) fn equity(
        cash: Decimal,
        open: Option<Open>,
        price: Option<Price>,
    ) -> Result<Option<Decimal>, MoneyError> {
        match (open, price) {
            (None, _) => Ok(Some(cash)),
            (Some(open), Some(price)) => {
                exact_add(cash, exact_mul(open.quantity, price.to_decimal())?).map(Some)
            }
            (Some(_), None) => Ok(None),
        }
    }
}
