//! The one book of a run as its facts leave it: cash, positions, realized profit and fees. Each
//! balance is the one the journal recorded after a booking.

use std::collections::BTreeMap;

use contracts::OrderSide;
use ids::InstrumentId;
use money::arithmetic::{exact_add, exact_mul, exact_sub};
use money::{Currency, MoneyError, Price};
use portfolio::{Balance, ConversionChange, FeeChange, MovementChange};
use portfolio_engine::{AdoptionChange, PortfolioChange};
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

    /// An adoption, which only the opening of the stream takes, so that nothing is realized yet.
    pub(crate) fn adopted(&mut self, adoption: &AdoptionChange) {
        let cost = adoption.cost_basis;
        // The book opens a balance of zero in a currency it adopts in and holds no cash of.
        if !self.cash.iter().any(|held| held.currency() == cost.currency()) {
            self.cash.push(Balance::new(Decimal::ZERO, cost.currency()));
        }
        let realized = self
            .positions
            .get(&adoption.instrument)
            .map_or(Balance::new(Decimal::ZERO, cost.currency()), |position| {
                position.realized
            });
        let position = Position {
            quantity: adoption.quantity,
            realized,
            spent: cost.amount(),
        };
        self.positions.insert(adoption.instrument, position);
        self.revision = adoption.revision;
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

    pub(crate) fn converted(&mut self, conversion: &ConversionChange) {
        for leg in [conversion.sold, conversion.bought] {
            set(&mut self.cash, Balance::new(leg.cash, leg.amount.currency()));
        }
        self.revision = conversion.revision;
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

    /// Cash plus each position at its price; unknown while an open position has no price.
    pub(crate) fn equity(
        cash: Decimal,
        positions: &[(Open, Option<Price>)],
    ) -> Result<Option<Decimal>, MoneyError> {
        let mut total = cash;
        for (open, price) in positions {
            let Some(price) = price else { return Ok(None) };
            total = exact_add(total, exact_mul(open.quantity, price.to_decimal())?)?;
        }
        Ok(Some(total))
    }
}
