//! The limits that are already broken, judged without an order: after a mark, a fill, a fee or a
//! cash movement, positions and reservations that were admitted can be past a cap.

use ids::InstrumentId;
use money::{Currency, Notional, Price};
use portfolio::Book;
use rust_decimal::Decimal;

use crate::check::Mark;
use crate::holdings::{Holdings, Valued, add};
use crate::policy::{Policies, Policy, PositionRule, RuleId};
use crate::refusal::Refusal;
use crate::reservation::RiskScope;
use crate::state::RiskState;

/// What was measured: one of the measures admission checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    /// The short quantity a long-only rule's instrument can end up with; the cap is zero.
    ShortPosition,
    /// The worst absolute position of an instrument against `max_position`.
    Position,
    /// The same quantity against `max_exposure.quantity`.
    ExposureQuantity,
    /// The gross value in one currency against `max_exposure.notional`.
    ExposureNotional,
    /// Waiting fees and reserved debits against the booked cash of an account.
    Cash,
}

/// The unit of a measured value and of its cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Quantity,
    Money(Currency),
    /// A distance between prices, in the currency of the instrument.
    Price(Currency),
    /// A number of admissions.
    Count,
}

/// The reference price an instrument's measure was judged beside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference {
    pub price: Price,
    /// The revision of the instrument definition it was taken under.
    pub revision: u32,
}

/// One measure that is above its cap. A value at its cap is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Breach {
    /// The rule whose cap it is; none for cash, which no rule sets.
    pub rule: Option<RuleId>,
    pub scope: RiskScope,
    /// The instrument of a quantity; none for a total in a currency.
    pub instrument: Option<InstrumentId>,
    pub measure: Measure,
    pub measured: Decimal,
    /// Whether `measured` is only the known part of a gross value: an instrument has no
    /// reference, so the total cannot be known and is at least this.
    pub partial: bool,
    pub cap: Decimal,
    pub unit: Unit,
    /// None for a total, and for an instrument without an eligible reference.
    pub reference: Option<Reference>,
}

/// What [`RiskState::breaches`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Excess {
    Breach(Breach),
    /// A rule's gross value cannot be known, because a held or working instrument has a
    /// defective or missing reference. A closed stream is no defect and gives none of these.
    Unvalued {
        rule: RuleId,
        scope: RiskScope,
        instrument: InstrumentId,
    },
}

impl Excess {
    /// Whether this is what a hold of `rule` at `scope` was placed for: a broken cap of the
    /// rule at its scope, or a value of the rule that cannot be known, at the rule's scope or
    /// at the instrument without a reference.
    fn concerns(&self, rule: Option<RuleId>, scope: RiskScope) -> bool {
        match self {
            Self::Breach(breach) => breach.rule == rule && breach.scope == scope,
            Self::Unvalued {
                rule: unvalued,
                scope: own,
                instrument,
            } => Some(*unvalued) == rule && (*own == scope || RiskScope::Instrument(*instrument) == scope),
        }
    }
}

impl RiskState {
    /// Whether a limit of `rule` (none for cash) still stands in the way of lifting a
    /// restriction at `scope`: an excess of [`Self::breaches`], or a gross value of the rule
    /// that cannot be known, also because its stream is closed. A value that cannot be known is
    /// not shown to be under its cap.
    ///
    /// # Errors
    /// As [`Self::breaches`], and cash asked of an account that has no book. Keep the
    /// restriction then.
    pub fn stands(
        &self,
        policies: &Policies,
        marks: &[Mark],
        books: &[&Book],
        rule: Option<RuleId>,
        scope: RiskScope,
    ) -> Result<bool, Refusal> {
        let holdings = Holdings {
            state: self,
            marks,
            books,
        };
        if rule.is_none()
            && let RiskScope::Account(account) = scope
        {
            holdings.book(account)?;
        }
        let mut stands = false;
        self.breaches(policies, marks, books, |excess| {
            stands |= excess.concerns(rule, scope);
        })?;
        for policy in policies.rules().filter(|policy| Some(policy.rule) == rule) {
            let mut unpriced = |instrument: InstrumentId| -> Result<(), Refusal> {
                let asked = scope == policy.scope || scope == RiskScope::Instrument(instrument);
                if asked && holdings.involved(policy.scope, &instrument)? {
                    stands = true;
                }
                Ok(())
            };
            for instrument in holdings.unmarked(policy.scope) {
                unpriced(instrument)?;
            }
            for mark in holdings.marks.iter().filter(|mark| mark.reference.is_none()) {
                unpriced(mark.instrument)?;
            }
        }
        Ok(stands)
    }

    /// Every measure that is broken as things stand, given to `found`: the position and
    /// exposure caps of every rule at its scope, in the order the rules apply, then the cash of
    /// every account in `books`. Admission refuses what would cross these; this finds what has
    /// already crossed them. Cash is judged as at admission: the book's cash less the waiting
    /// fees, then less the reservations.
    ///
    /// `marks` and `books` are as in [`crate::View`]; give the books of every account. Nothing
    /// is changed and nothing is allocated.
    ///
    /// # Errors
    /// An amount that does not fit, or a rule of an account that has no book. What `found` was
    /// given before is not the whole picture then: fail closed.
    pub fn breaches(
        &self,
        policies: &Policies,
        marks: &[Mark],
        books: &[&Book],
        mut found: impl FnMut(Excess),
    ) -> Result<(), Refusal> {
        let holdings = Holdings {
            state: self,
            marks,
            books,
        };
        for policy in policies.rules() {
            quantities(holdings, policy, &mut found)?;
            gross(holdings, policy, &mut found)?;
        }
        for book in books {
            cash(holdings, book, &mut found)?;
        }
        Ok(())
    }
}

fn quantities(
    holdings: Holdings<'_>,
    policy: &Policy,
    found: &mut impl FnMut(Excess),
) -> Result<(), Refusal> {
    for instrument in &policy.instruments {
        if matches!(policy.scope, RiskScope::Instrument(own) if own != *instrument) {
            continue;
        }
        let reach = holdings.reach(policy.scope, instrument, None)?;
        let reference = holdings.mark(instrument).and_then(|mark| {
            mark.reference.map(|price| Reference {
                price,
                revision: mark.revision,
            })
        });
        let mut judge = |measure, measured: Decimal, cap: Decimal| {
            if measured > cap {
                found(Excess::Breach(Breach {
                    rule: Some(policy.rule),
                    scope: policy.scope,
                    instrument: Some(*instrument),
                    measure,
                    measured,
                    partial: false,
                    cap,
                    unit: Unit::Quantity,
                    reference,
                }));
            }
        };
        if policy.position_rule == PositionRule::LongOnly {
            judge(Measure::ShortPosition, -reach.low, Decimal::ZERO);
        }
        judge(Measure::Position, reach.worst(), policy.max_position.to_decimal());
        judge(
            Measure::ExposureQuantity,
            reach.worst(),
            policy.max_exposure.quantity.to_decimal(),
        );
    }
    Ok(())
}

fn gross(holdings: Holdings<'_>, policy: &Policy, found: &mut impl FnMut(Excess)) -> Result<(), Refusal> {
    let mut unvalued = |instrument| {
        found(Excess::Unvalued {
            rule: policy.rule,
            scope: policy.scope,
            instrument,
        });
    };
    // The instruments that have no mark at all, each once, then those whose mark is defective.
    for (at, instrument) in holdings.unmarked(policy.scope).enumerate() {
        if holdings
            .unmarked(policy.scope)
            .take(at)
            .all(|earlier| earlier != instrument)
            && holdings.involved(policy.scope, &instrument)?
        {
            unvalued(instrument);
        }
    }
    for mark in holdings.marks {
        if mark.reference.is_none() && !mark.closed && holdings.involved(policy.scope, &mark.instrument)? {
            unvalued(mark.instrument);
        }
    }
    for (at, mark) in holdings.marks.iter().enumerate() {
        let currency = mark.currency;
        if holdings
            .marks
            .iter()
            .take(at)
            .any(|earlier| earlier.currency == currency)
        {
            continue;
        }
        // A currency that is not listed has no capacity, as at admission.
        let cap = policy
            .max_exposure
            .notional
            .get(currency)
            .unwrap_or(Notional::ZERO);
        let Valued { known, unknown, .. } = holdings.valued(policy.scope, currency, None)?;
        if known > cap {
            found(Excess::Breach(Breach {
                rule: Some(policy.rule),
                scope: policy.scope,
                instrument: None,
                measure: Measure::ExposureNotional,
                measured: known.to_decimal()?,
                partial: unknown,
                cap: cap.to_decimal()?,
                unit: Unit::Money(currency),
                reference: None,
            }));
        }
    }
    Ok(())
}

/// The cash of one account, in every currency it holds, owes a fee in or has reserved.
fn cash(holdings: Holdings<'_>, book: &Book, found: &mut impl FnMut(Excess)) -> Result<(), Refusal> {
    let account = *book.scope();
    let scope = RiskScope::Account(account);
    let currencies = || {
        let booked = book.cash().iter().map(|balance| balance.currency());
        let waiting = book.waiting_fees().map(|waiting| waiting.fee.amount().currency());
        let reserved = holdings
            .state
            .reservations()
            .filter(|held| held.owner().is_in(scope))
            .map(|held| held.currency());
        booked.chain(waiting).chain(reserved)
    };
    for (at, currency) in currencies().enumerate() {
        if currencies().take(at).any(|earlier| earlier == currency) {
            continue;
        }
        let cash = holdings.cash(account, currency)?;
        let committed = add(cash.waiting, cash.reserved)?;
        if committed > cash.booked {
            found(Excess::Breach(Breach {
                rule: None,
                scope,
                instrument: None,
                measure: Measure::Cash,
                measured: committed,
                partial: false,
                cap: cash.booked,
                unit: Unit::Money(currency),
                reference: None,
            }));
        }
    }
    Ok(())
}
