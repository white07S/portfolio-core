use clock::Timestamp;
use ids::{EvidenceId, MovementId};
use money::Currency;
use orders::Scope;
use rust_decimal::Decimal;

use crate::{ApplyError, Balance};

/// What a cash movement is. The kind fixes the sign of its amount, except for interest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovementKind {
    /// Capital paid in: a positive amount. Not profit.
    Deposit,
    /// Capital paid out: a negative amount. Not a loss.
    Withdrawal,
    /// Interest earned or paid: either sign, never zero.
    Interest,
    /// A dividend received: a positive amount.
    Dividend,
    /// Any other charge: a negative amount.
    Charge,
}

/// A cash movement of a book that is not a fill or an execution fee, with its own identity.
/// The amount is signed: positive credits cash, negative debits it. A movement never touches
/// positions, lots or gross trading profit.
///
/// Built only by [`CashMovement::new`], which refuses a zero amount and one whose sign does
/// not fit the kind, so a movement cannot be written out of its fields:
///
/// ```compile_fail,E0451
/// fn forge(m: portfolio::CashMovement) -> portfolio::CashMovement {
///     portfolio::CashMovement { kind: portfolio::MovementKind::Deposit, ..m }
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashMovement {
    scope: Scope,
    id: MovementId,
    kind: MovementKind,
    amount: Balance,
    effective_at: Timestamp,
    evidence: EvidenceId,
}

impl CashMovement {
    /// `amount` is the exact signed change of cash. A zero amount, or a sign the kind does not
    /// allow, is refused with [`ApplyError::InvalidCashMovement`].
    pub fn new(
        scope: Scope,
        id: MovementId,
        kind: MovementKind,
        amount: Balance,
        effective_at: Timestamp,
        evidence: EvidenceId,
    ) -> Result<Self, ApplyError> {
        let value = amount.amount();
        let fits = match kind {
            MovementKind::Deposit | MovementKind::Dividend => value.is_sign_positive() && !value.is_zero(),
            MovementKind::Withdrawal | MovementKind::Charge => value.is_sign_negative() && !value.is_zero(),
            MovementKind::Interest => !value.is_zero(),
        };
        if !fits {
            return Err(ApplyError::InvalidCashMovement);
        }
        Ok(Self {
            scope,
            id,
            kind,
            amount,
            effective_at,
            evidence,
        })
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn id(&self) -> MovementId {
        self.id
    }
    pub fn kind(&self) -> MovementKind {
        self.kind
    }
    /// Signed: the change of cash.
    pub fn amount(&self) -> Balance {
        self.amount
    }
    pub fn effective_at(&self) -> Timestamp {
        self.effective_at
    }
    pub fn evidence(&self) -> EvidenceId {
        self.evidence
    }
}

/// What happened to a movement that reached [`crate::Book::admit_movement`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovementDisposition {
    /// Cash and the category total changed.
    Applied,
    /// The same movement was already admitted. Nothing changed.
    Duplicate,
}

/// The applied movements of one currency, by category. Deposits, withdrawals, dividends and
/// charges are nonnegative totals of magnitudes; interest is signed, and so is what conversions
/// added or took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovementTotals {
    currency: Currency,
    deposits: Decimal,
    withdrawals: Decimal,
    interest: Decimal,
    dividends: Decimal,
    charges: Decimal,
    conversions: Decimal,
}

impl MovementTotals {
    /// Saved totals, for [`crate::Book::restore`], which checks them.
    pub fn restored(
        currency: Currency,
        deposits: Decimal,
        withdrawals: Decimal,
        interest: Decimal,
        dividends: Decimal,
        charges: Decimal,
        conversions: Decimal,
    ) -> Self {
        Self {
            currency,
            deposits,
            withdrawals,
            interest,
            dividends,
            charges,
            conversions,
        }
    }

    pub(crate) fn empty(currency: Currency) -> Self {
        Self {
            currency,
            deposits: Decimal::ZERO,
            withdrawals: Decimal::ZERO,
            interest: Decimal::ZERO,
            dividends: Decimal::ZERO,
            charges: Decimal::ZERO,
            conversions: Decimal::ZERO,
        }
    }

    /// Adds `movement`, whose currency is this one, in its category.
    pub(crate) fn add(&mut self, movement: &CashMovement) -> Result<(), ApplyError> {
        let value = movement.amount().amount();
        let (slot, delta) = match movement.kind() {
            MovementKind::Deposit => (&mut self.deposits, value),
            MovementKind::Withdrawal => (&mut self.withdrawals, -value),
            MovementKind::Interest => (&mut self.interest, value),
            MovementKind::Dividend => (&mut self.dividends, value),
            MovementKind::Charge => (&mut self.charges, -value),
        };
        *slot = money::arithmetic::exact_add(*slot, delta)?;
        Ok(())
    }

    /// Adds one leg of a conversion, signed, whose currency is this one.
    pub(crate) fn add_conversion(&mut self, amount: Decimal) -> Result<(), ApplyError> {
        self.conversions = money::arithmetic::exact_add(self.conversions, amount)?;
        Ok(())
    }

    /// Sets the two signed totals, each summed from all its terms at once.
    pub(crate) fn set_signed(&mut self, interest: Decimal, conversions: Decimal) {
        self.interest = interest;
        self.conversions = conversions;
    }

    pub fn currency(&self) -> Currency {
        self.currency
    }
    pub fn deposits(&self) -> Decimal {
        self.deposits
    }
    pub fn withdrawals(&self) -> Decimal {
        self.withdrawals
    }
    /// Signed.
    pub fn interest(&self) -> Decimal {
        self.interest
    }
    pub fn dividends(&self) -> Decimal {
        self.dividends
    }
    pub fn charges(&self) -> Decimal {
        self.charges
    }
    /// Signed: what conversions added to this currency, less what they took.
    pub fn conversions(&self) -> Decimal {
        self.conversions
    }

    /// `deposits - withdrawals + interest + dividends - charges + conversions`: the change of
    /// cash that movements and conversions account for.
    ///
    /// Terms of opposite sign are added alternately, so a partial sum only leaves the range of
    /// `Decimal` when the exact net does.
    pub fn net(&self) -> Result<Decimal, ApplyError> {
        let mut terms = [
            Some(self.deposits),
            Some(-self.withdrawals),
            Some(self.interest),
            Some(self.dividends),
            Some(-self.charges),
            Some(self.conversions),
        ];
        let mut sum = Decimal::ZERO;
        loop {
            // The next unused term that pulls `sum` toward zero, else any unused one.
            let toward_zero = terms
                .iter_mut()
                .find(|t| t.is_some_and(|v| v.is_sign_negative() != sum.is_sign_negative()));
            let next = match toward_zero {
                Some(slot) => slot,
                None => match terms.iter_mut().find(|t| t.is_some()) {
                    Some(slot) => slot,
                    None => break,
                },
            };
            if let Some(term) = next.take() {
                sum = money::arithmetic::exact_add(sum, term)?;
            }
        }
        Ok(sum)
    }
}
