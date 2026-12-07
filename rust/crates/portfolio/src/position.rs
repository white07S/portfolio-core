use std::collections::VecDeque;

use contracts::OrderSide;
use money::{
    Currency, MoneyError, Price,
    arithmetic::{exact_add, exact_mul, exact_sub},
};
use rust_decimal::Decimal;

use orders::Execution;

use crate::Balance;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Lot {
    quantity: Decimal,
    price: Price,
}

/// One net position, with FIFO cost basis and realized profit. Long quantities and
/// basis are positive, short quantities and basis negative (negative prices can
/// reverse the basis sign). Lot order is the order in which fills were accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    quantity: Decimal,
    basis: Balance,
    realized: Balance,
    lots: VecDeque<Lot>,
}

impl Position {
    pub(crate) fn flat(currency: Currency) -> Self {
        Self {
            quantity: Decimal::ZERO,
            basis: Balance::new(Decimal::ZERO, currency),
            realized: Balance::new(Decimal::ZERO, currency),
            lots: VecDeque::new(),
        }
    }

    pub fn quantity(&self) -> Decimal {
        self.quantity
    }
    pub fn cost_basis(&self) -> Balance {
        self.basis
    }
    pub fn realized_profit(&self) -> Balance {
        self.realized
    }

    // Work on a private candidate; the book commits it only after cash also succeeds.
    pub(crate) fn after(&self, execution: &Execution) -> Result<Self, MoneyError> {
        self.basis.check_currency(execution.currency)?;
        let mut next = self.clone();
        let direction = match execution.side {
            OrderSide::Buy => Decimal::ONE,
            OrderSide::Sell => Decimal::NEGATIVE_ONE,
        };
        let mut remaining = execution.fill.quantity.to_decimal();
        next.quantity = exact_add(self.quantity, exact_mul(direction, remaining)?)?;
        if !self.quantity.is_zero() && self.quantity.is_sign_negative() != direction.is_sign_negative() {
            while let Some(lot) = next.lots.front_mut() {
                let closed = remaining.min(lot.quantity);
                lot.quantity = exact_sub(lot.quantity, closed)?;
                remaining = exact_sub(remaining, closed)?;
                let removed = exact_mul(-direction, exact_mul(lot.price.to_decimal(), closed)?)?;
                next.basis.amount = exact_sub(next.basis.amount, removed)?;
                let proceeds = exact_mul(-direction, exact_mul(execution.fill.price.to_decimal(), closed)?)?;
                next.realized.amount = exact_add(next.realized.amount, exact_sub(proceeds, removed)?)?;
                if lot.quantity.is_zero() {
                    next.lots.pop_front();
                }
                if remaining.is_zero() {
                    break;
                }
            }
        }
        if !remaining.is_zero() {
            next.basis.amount = exact_add(
                next.basis.amount,
                exact_mul(
                    direction,
                    exact_mul(execution.fill.price.to_decimal(), remaining)?,
                )?,
            )?;
            next.lots.push_back(Lot {
                quantity: remaining,
                price: execution.fill.price,
            });
        }
        Ok(next)
    }
}
