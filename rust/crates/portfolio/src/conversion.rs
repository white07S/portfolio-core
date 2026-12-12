use clock::Timestamp;
use ids::{EvidenceId, MovementId};
use orders::Scope;

use crate::{ApplyError, Balance};

/// Cash of one currency turned into cash of another: one fact with two legs, which the book
/// applies together or not at all. It is neither a withdrawal and a deposit nor profit, and it
/// never touches positions or lots. Its id is one of the book's movement ids, so a movement and
/// a conversion cannot share one.
///
/// Built only by [`CashConversion::new`]:
///
/// ```compile_fail,E0451
/// fn forge(c: portfolio::CashConversion) -> portfolio::CashConversion {
///     portfolio::CashConversion { sold: c.bought(), ..c }
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashConversion {
    scope: Scope,
    id: MovementId,
    sold: Balance,
    bought: Balance,
    effective_at: Timestamp,
    evidence: EvidenceId,
}

impl CashConversion {
    /// `sold` is the exact negative change of cash in one currency, `bought` the exact positive
    /// change in another. A zero amount, another sign or one currency for both is refused with
    /// [`ApplyError::InvalidConversion`]. The amounts are kept normalized.
    pub fn new(
        scope: Scope,
        id: MovementId,
        sold: Balance,
        bought: Balance,
        effective_at: Timestamp,
        evidence: EvidenceId,
    ) -> Result<Self, ApplyError> {
        let fits = |leg: Balance, negative: bool| {
            !leg.amount().is_zero() && leg.amount().is_sign_negative() == negative
        };
        if !fits(sold, true) || !fits(bought, false) || sold.currency().code() == bought.currency().code() {
            return Err(ApplyError::InvalidConversion);
        }
        let normalized = |leg: Balance| Balance::new(leg.amount().normalize(), leg.currency());
        Ok(Self {
            scope,
            id,
            sold: normalized(sold),
            bought: normalized(bought),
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
    /// Negative: what left one currency.
    pub fn sold(&self) -> Balance {
        self.sold
    }
    /// Positive: what arrived in the other.
    pub fn bought(&self) -> Balance {
        self.bought
    }
    pub fn effective_at(&self) -> Timestamp {
        self.effective_at
    }
    pub fn evidence(&self) -> EvidenceId {
        self.evidence
    }
}
