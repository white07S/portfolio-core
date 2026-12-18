//! The ordered checks of one new order, and the single step that reserves it.

#![expect(
    clippy::result_large_err,
    reason = "a refusal names its limit by value: boxing it would allocate in the turn"
)]

use clock::Timestamp;
use ids::{InstrumentId, StrategyTag};
use instruments::InstrumentSpec;
use money::{Currency, Notional, Price, Size};
use portfolio::Book;
use rust_decimal::Decimal;
use strategy_engine::Proposal;

use crate::breach::Unit;
use crate::holdings::{Holdings, Order, Reach, add, sub};
use crate::passed::{Decision, PassedOrder};
use crate::policy::{OrderKind, Policies, Policy, PositionRule, RuleId};
use crate::refusal::Refusal;
use crate::reservation::{NewReservation, Owner, RiskScope};
use crate::state::RiskState;

/// A reference price for one instrument, as data judged it. Give one for every instrument that
/// is held or working in an account, and no more than one for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub instrument: InstrumentId,
    /// What the instrument settles in; its exposure counts in this currency.
    pub currency: Currency,
    /// The revision of the instrument definition the reference was taken under.
    pub revision: u32,
    /// `None` when data has no eligible reference: absent, defective, stale or not exact. Never
    /// substitute zero or an old price.
    pub reference: Option<Price>,
    /// Set with `reference: None` when the stream is closed: that is no defect, so it asks for no
    /// halt. A closed stream still leaves the aggregate unknown.
    pub closed: bool,
}

/// What risk reads for one decision. Nothing in it can be changed by the check.
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    /// The turn's time.
    pub now: Timestamp,
    /// The order's instrument.
    pub spec: InstrumentSpec,
    /// The revision of the definition `spec` is of.
    pub spec_revision: u32,
    pub marks: &'a [Mark],
    /// The books of every account, so that node-wide and instrument-wide positions are known.
    /// The order's account must be among them.
    pub books: &'a [&'a Book],
}

/// A check, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Check {
    InstrumentNotAllowed,
    OrderTypeNotAllowed,
    PhaseNotAllowed,
    InstrumentRule,
    PositionRule,
    CashLimit,
    OrderSize,
    PeriodSize,
    ReferenceUnavailable,
    PriceCollar,
    OrderRate,
    ExposureLimit,
}

impl Check {
    /// A name that stays the same across releases.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::InstrumentNotAllowed => "instrument_not_allowed",
            Self::OrderTypeNotAllowed => "order_type_not_allowed",
            Self::PhaseNotAllowed => "phase_not_allowed",
            Self::InstrumentRule => "instrument_rule",
            Self::PositionRule => "position_rule",
            Self::CashLimit => "cash_limit",
            Self::OrderSize => "order_size",
            Self::PeriodSize => "period_size",
            Self::ReferenceUnavailable => "reference_unavailable",
            Self::PriceCollar => "price_collar",
            Self::OrderRate => "order_rate",
            Self::ExposureLimit => "exposure_limit",
        }
    }
}

/// A value a rule judged, and the cap it is past.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    /// What the order would have made of the measure.
    pub measured: Decimal,
    /// Whether `measured` is only the known part of a gross value: an instrument has no
    /// reference, so the total is at least this.
    pub partial: bool,
    pub cap: Decimal,
    pub unit: Unit,
}

/// The first check an order failed. Nothing was reserved or counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleRefusal {
    pub check: Check,
    /// The rule whose limit it broke; none when no rule covers the order or the check is not
    /// a rule's (cash, the reference price).
    pub rule: Option<RuleId>,
    /// The scope of that rule, or the account whose cash was short.
    pub scope: Option<RiskScope>,
    /// The value past its cap; none for a check that measures nothing.
    pub measurement: Option<Measurement>,
    /// An instrument without an eligible reference that made an aggregate unknown. The caller
    /// halts it and requests reduce-only for the affected scopes.
    pub unmarked: Option<InstrumentId>,
}

/// Why [`RiskState::admit`] gave no proof. Either way nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Denial {
    #[error("refused by check {}", .0.check.code())]
    Rule(RuleRefusal),
    /// The partition or an amount could not do it: a full table, an overflow. Fail closed.
    #[error(transparent)]
    State(#[from] Refusal),
}

impl From<money::MoneyError> for Denial {
    fn from(error: money::MoneyError) -> Self {
        Self::State(error.into())
    }
}

/// A refusal by a check that measures nothing.
fn refuse<T>(check: Check, policy: Option<&Policy>) -> Result<T, Denial> {
    Err(Denial::Rule(RuleRefusal {
        check,
        rule: policy.map(|policy| policy.rule),
        scope: policy.map(|policy| policy.scope),
        measurement: None,
        unmarked: None,
    }))
}

/// A refusal by a cap of `policy`.
fn over<T>(check: Check, policy: &Policy, measured: Decimal, cap: Decimal, unit: Unit) -> Result<T, Denial> {
    Err(Denial::Rule(RuleRefusal {
        check,
        rule: Some(policy.rule),
        scope: Some(policy.scope),
        measurement: Some(Measurement {
            measured,
            partial: false,
            cap,
            unit,
        }),
        unmarked: None,
    }))
}

/// Whether a measure is within its cap. A measure already above the cap may still pass when the
/// order is a proven reduction that does not make it worse.
fn within<T: PartialOrd>(after: T, before: T, cap: T, reduces: bool) -> bool {
    after <= cap || (reduces && before > cap && after <= before)
}

/// What a gross exposure came to.
enum Gross {
    Known {
        before: Notional,
        after: Notional,
    },
    /// Another instrument has no eligible reference. The order's own contribution is known.
    Unknown {
        /// The first instrument whose missing reference is a defect; none when every gap is a
        /// closed stream.
        unmarked: Option<InstrumentId>,
        /// The known part of the total with the order.
        known_after: Notional,
        own_before: Notional,
        own_after: Notional,
    },
}

struct Scene<'a> {
    holdings: Holdings<'a>,
    view: &'a View<'a>,
    owner: Owner,
    proposal: &'a Proposal,
    currency: Currency,
}

impl Scene<'_> {
    /// The order being decided, when its quantity is to be counted.
    fn order(&self, counted: bool) -> Option<Order<'_>> {
        counted.then_some((&self.owner, self.proposal))
    }

    fn reach(&self, scope: RiskScope, with_order: bool) -> Result<Reach, Refusal> {
        self.holdings
            .reach(scope, &self.owner.instrument, self.order(with_order))
    }

    /// The value of the order's own instrument within `scope`.
    fn contribution(
        &self,
        scope: RiskScope,
        reference: Price,
        with_order: bool,
    ) -> Result<Notional, Refusal> {
        self.holdings
            .contribution(scope, &self.owner.instrument, reference, self.order(with_order))
    }

    fn own_reference(&self) -> Option<Price> {
        self.holdings.reference(&self.owner.instrument)
    }

    /// The gross value in the order's currency within `scope`, before and after the order.
    fn gross(&self, scope: RiskScope, reference: Price) -> Result<Gross, Refusal> {
        let own_before = self.contribution(scope, reference, false)?;
        let own_after = self.contribution(scope, reference, true)?;
        let others = self
            .holdings
            .valued(scope, self.currency, Some(self.owner.instrument))?;
        Ok(if others.unknown {
            Gross::Unknown {
                unmarked: others.defect,
                known_after: others.known.checked_add(own_after)?,
                own_before,
                own_after,
            }
        } else {
            Gross::Known {
                before: others.known.checked_add(own_before)?,
                after: others.known.checked_add(own_after)?,
            }
        })
    }

    /// Whether the order is proved to only reduce exposure. See the crate documentation. Anything
    /// unknown or ambiguous is false.
    fn reduces(&self, policies: &Policies) -> Result<bool, Refusal> {
        let Some(reference) = self.own_reference() else {
            return Ok(false);
        };
        let instrument = self.owner.instrument;
        for scope in [
            RiskScope::Account(self.owner.account),
            RiskScope::Strategy(self.owner.strategy),
        ] {
            let position = self.holdings.position(scope, &instrument)?;
            let others = self.holdings.outstanding(scope, &instrument, None)?;
            let quantity = self.proposal.quantity.to_decimal();
            let proven = match self.proposal.side {
                contracts::OrderSide::Sell => {
                    let lowest = sub(position, others.sell.to_decimal())?;
                    position > Decimal::ZERO && lowest > Decimal::ZERO && quantity <= lowest
                }
                contracts::OrderSide::Buy => {
                    let highest = add(position, others.buy.to_decimal())?;
                    position < Decimal::ZERO && highest < Decimal::ZERO && quantity <= highest.abs()
                }
            };
            if !proven {
                return Ok(false);
            }
        }
        for policy in policies.covering(&self.owner) {
            let before = self.reach(policy.scope, false)?.worst();
            let after = self.reach(policy.scope, true)?.worst();
            let value_before = self.contribution(policy.scope, reference, false)?;
            let value_after = self.contribution(policy.scope, reference, true)?;
            if after > before || value_after > value_before {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// All checks, in order. Returns whether the order reduces exposure and any instrument whose
    /// missing reference a passing reduction went around.
    fn run(&self, policies: &Policies, charged: bool) -> Result<(bool, Option<InstrumentId>), Denial> {
        let proposal = self.proposal;
        let covering = || policies.covering(&self.owner);
        if !policies.has_baseline(self.owner.account, &self.owner.instrument) {
            return refuse(Check::InstrumentNotAllowed, None);
        }
        if let Some(policy) = covering().find(|policy| !policy.order_kinds.contains(&OrderKind::Limit)) {
            return refuse(Check::OrderTypeNotAllowed, Some(policy));
        }
        if let Some(policy) = covering().find(|policy| !policy.phases.contains(&proposal.phase.phase)) {
            return refuse(Check::PhaseNotAllowed, Some(policy));
        }
        let revision_matches = self
            .holdings
            .mark(&self.owner.instrument)
            .is_none_or(|mark| mark.revision == self.view.spec_revision);
        if !revision_matches
            || self
                .view
                .spec
                .check_order(proposal.limit, proposal.quantity)
                .is_err()
        {
            return refuse(Check::InstrumentRule, None);
        }
        let reduces = self.reduces(policies)?;
        self.positions(policies, reduces)?;
        self.cash()?;
        self.sizes(policies)?;
        // An order whose admission is already counted is not counted against its windows again.
        if !charged {
            self.periods(policies)?;
        }
        self.collar(policies)?;
        if !charged {
            self.rates(policies)?;
        }
        let unmarked = self.exposure(policies, reduces)?;
        Ok((reduces, unmarked))
    }

    fn positions(&self, policies: &Policies, reduces: bool) -> Result<(), Denial> {
        for policy in policies.covering(&self.owner) {
            let before = self.reach(policy.scope, false)?;
            let after = self.reach(policy.scope, true)?;
            let long_only_broken =
                policy.position_rule == PositionRule::LongOnly && after.low < Decimal::ZERO;
            if long_only_broken {
                let short = -after.low;
                return over(Check::PositionRule, policy, short, Decimal::ZERO, Unit::Quantity);
            }
            let cap = policy.max_position.to_decimal();
            if !within(after.worst(), before.worst(), cap, reduces) {
                return over(Check::PositionRule, policy, after.worst(), cap, Unit::Quantity);
            }
        }
        Ok(())
    }

    /// Cash must cover the debit after waiting fees and the debits already reserved.
    /// The proceeds of each sell fill count from the turn that books it, and those of
    /// the part still working never count. The node does not enforce venue restrictions
    /// on spending unsettled proceeds. See “When sale proceeds may be spent” in
    /// `docs/architecture.md`.
    fn cash(&self) -> Result<(), Denial> {
        let debit = match self.proposal.side {
            contracts::OrderSide::Buy => {
                let signed = money::notional(self.proposal.limit, self.proposal.quantity);
                signed.max(Notional::ZERO).to_decimal()?
            }
            // A sell at a negative limit pays to sell: a full fill debits the magnitude.
            contracts::OrderSide::Sell => {
                let signed = money::notional(self.proposal.limit, self.proposal.quantity);
                if signed < Notional::ZERO {
                    Notional::ZERO.checked_sub(signed)?.to_decimal()?
                } else {
                    Decimal::ZERO
                }
            }
        };
        let cash = self.holdings.cash(self.owner.account, self.currency)?;
        let available = sub(sub(cash.booked, cash.waiting)?, cash.reserved)?;
        if debit > available {
            return Err(Denial::Rule(RuleRefusal {
                check: Check::CashLimit,
                rule: None,
                scope: Some(RiskScope::Account(self.owner.account)),
                measurement: Some(Measurement {
                    measured: add(add(cash.waiting, cash.reserved)?, debit)?,
                    partial: false,
                    cap: cash.booked,
                    unit: Unit::Money(self.currency),
                }),
                unmarked: None,
            }));
        }
        Ok(())
    }

    fn sizes(&self, policies: &Policies) -> Result<(), Denial> {
        let value = self.order_value()?;
        let quantity = self.proposal.quantity.to_decimal();
        for policy in policies.covering(&self.owner) {
            let max = policy.max_order_quantity.to_decimal();
            if quantity > max {
                return over(Check::OrderSize, policy, quantity, max, Unit::Quantity);
            }
            // A currency that is not listed has no capacity.
            let cap = policy.max_order_notional.get(self.currency);
            if cap.is_none_or(|cap| value > cap) {
                let cap = cap.unwrap_or(Notional::ZERO).to_decimal()?;
                let unit = Unit::Money(self.currency);
                return over(Check::OrderSize, policy, value.to_decimal()?, cap, unit);
            }
        }
        Ok(())
    }

    /// `|limit price × quantity|`.
    fn order_value(&self) -> Result<Notional, Refusal> {
        let signed = money::notional(self.proposal.limit, self.proposal.quantity);
        if signed < Notional::ZERO {
            Ok(Notional::ZERO.checked_sub(signed)?)
        } else {
            Ok(signed)
        }
    }

    fn periods(&self, policies: &Policies) -> Result<(), Denial> {
        let value = self.order_value()?;
        for policy in policies.covering(&self.owner) {
            let used = self.holdings.state.usage(
                policy.scope,
                self.view.now,
                policy.period.window,
                &self.owner.instrument,
                self.currency,
            )?;
            let quantity = used
                .quantity
                .checked_add(Size::from_decimal(self.proposal.quantity.to_decimal())?)?;
            let notional = used.notional.checked_add(value)?;
            if quantity > policy.period.quantity {
                let max = policy.period.quantity.to_decimal();
                return over(
                    Check::PeriodSize,
                    policy,
                    quantity.to_decimal(),
                    max,
                    Unit::Quantity,
                );
            }
            let cap = policy.period.notional.get(self.currency);
            if cap.is_none_or(|cap| notional > cap) {
                let cap = cap.unwrap_or(Notional::ZERO).to_decimal()?;
                let unit = Unit::Money(self.currency);
                return over(Check::PeriodSize, policy, notional.to_decimal()?, cap, unit);
            }
        }
        Ok(())
    }

    fn collar(&self, policies: &Policies) -> Result<(), Denial> {
        let Some(reference) = self.own_reference() else {
            return refuse(Check::ReferenceUnavailable, None);
        };
        let distance = self.proposal.limit.checked_sub(reference)?.to_decimal().abs();
        match policies
            .covering(&self.owner)
            .find(|policy| distance > policy.collar_distance.to_decimal())
        {
            Some(policy) => over(
                Check::PriceCollar,
                policy,
                distance,
                policy.collar_distance.to_decimal(),
                Unit::Price(self.currency),
            ),
            None => Ok(()),
        }
    }

    fn rates(&self, policies: &Policies) -> Result<(), Denial> {
        for policy in policies.covering(&self.owner) {
            let used = self.holdings.state.usage(
                policy.scope,
                self.view.now,
                policy.rate.window,
                &self.owner.instrument,
                self.currency,
            )?;
            if used.admissions >= usize::try_from(policy.rate.max).map_err(|_| Refusal::Arithmetic)? {
                let with_this = used.admissions.checked_add(1).ok_or(Refusal::Arithmetic)?;
                let measured = u64::try_from(with_this).map_err(|_| Refusal::Arithmetic)?;
                return over(
                    Check::OrderRate,
                    policy,
                    measured.into(),
                    policy.rate.max.into(),
                    Unit::Count,
                );
            }
        }
        Ok(())
    }

    /// Returns the instrument a passed reduction left unmarked, for the caller to halt.
    fn exposure(&self, policies: &Policies, reduces: bool) -> Result<Option<InstrumentId>, Denial> {
        let mut passed_unmarked = None;
        let Some(reference) = self.own_reference() else {
            return refuse(Check::ReferenceUnavailable, None);
        };
        for policy in policies.covering(&self.owner) {
            let before = self.reach(policy.scope, false)?.worst();
            let after = self.reach(policy.scope, true)?.worst();
            let cap = policy.max_exposure.quantity.to_decimal();
            if !within(after, before, cap, reduces) {
                return over(Check::ExposureLimit, policy, after, cap, Unit::Quantity);
            }
            let unit = Unit::Money(self.currency);
            let gross = self.gross(policy.scope, reference)?;
            let Some(cap) = policy.max_exposure.notional.get(self.currency) else {
                // No capacity in this currency, whatever the total comes to.
                let (known, partial) = match gross {
                    Gross::Known { after, .. } => (after, false),
                    Gross::Unknown { known_after, .. } => (known_after, true),
                };
                return Err(Denial::Rule(RuleRefusal {
                    check: Check::ExposureLimit,
                    rule: Some(policy.rule),
                    scope: Some(policy.scope),
                    measurement: Some(Measurement {
                        measured: known.to_decimal()?,
                        partial,
                        cap: Decimal::ZERO,
                        unit,
                    }),
                    unmarked: None,
                }));
            };
            match gross {
                Gross::Known { before, after } => {
                    if !within(after, before, cap, reduces) {
                        let (after, cap) = (after.to_decimal()?, cap.to_decimal()?);
                        return over(Check::ExposureLimit, policy, after, cap, unit);
                    }
                }
                Gross::Unknown {
                    unmarked,
                    own_before,
                    own_after,
                    ..
                } => {
                    // The total cannot be known, so only a proven non-increase may pass: the
                    // unknown contributions are untouched because they are other instruments.
                    if !(reduces && own_after <= own_before) {
                        return Err(Denial::Rule(RuleRefusal {
                            check: Check::ReferenceUnavailable,
                            rule: Some(policy.rule),
                            scope: Some(policy.scope),
                            measurement: None,
                            unmarked,
                        }));
                    }
                    passed_unmarked = passed_unmarked.or(unmarked);
                }
            }
        }
        Ok(passed_unmarked)
    }
}

impl RiskState {
    /// Check one new order against `policies`, in the order of [`Check`], and if it passes
    /// reserve its worst case and charge its admission to the usage windows, in one step.
    /// The first failing check is returned; a refusal leaves the partition exactly as it was.
    ///
    /// `strategy` is the registered owner, not a value the strategy supplied. The order's
    /// reservation is keyed by its client order id.
    pub fn admit(
        &mut self,
        policies: &Policies,
        view: &View<'_>,
        strategy: StrategyTag,
        proposal: &Proposal,
    ) -> Result<PassedOrder, Denial> {
        let decision = self.decide(policies, view, strategy, proposal, false)?;
        let generation = self.commit(
            &NewReservation {
                order: proposal.client_order_id,
                owner: Owner {
                    account: proposal.account,
                    strategy,
                    instrument: proposal.instrument,
                },
                side: proposal.side,
                currency: view.spec.settlement(),
                quantity: proposal.quantity,
                limit_price: proposal.limit,
            },
            view.now,
        )?;
        Ok(PassedOrder::new(
            *proposal,
            strategy,
            Decision {
                generation,
                ..decision
            },
        ))
    }

    /// Check an order that is already reserved, such as one that waited for approval, against
    /// the current state: its own reservation does not count against it, and its admission,
    /// already in the usage windows, is neither charged nor judged again. The new proof names
    /// the same reservation, which is unchanged either way.
    ///
    /// # Errors
    /// As [`Self::admit`], and [`Refusal::UnknownReservation`] when no reservation of
    /// `generation` holds exactly this order.
    pub fn recheck(
        &mut self,
        policies: &Policies,
        view: &View<'_>,
        strategy: StrategyTag,
        proposal: &Proposal,
        generation: u64,
    ) -> Result<PassedOrder, Denial> {
        let owner = Owner {
            account: proposal.account,
            strategy,
            instrument: proposal.instrument,
        };
        let at = self
            .reservations
            .iter()
            .position(|held| {
                held.order() == proposal.client_order_id
                    && held.generation() == generation
                    && *held.owner() == owner
                    && held.side() == proposal.side
                    && held.held_for(proposal.quantity, proposal.limit)
            })
            .ok_or(Refusal::UnknownReservation)?;
        // Taken out for the checks and put back where it was: no allocation.
        let held = self.reservations.remove(at);
        let decision = self.decide(policies, view, strategy, proposal, true);
        self.reservations.insert(at, held);
        Ok(PassedOrder::new(
            *proposal,
            strategy,
            Decision {
                generation,
                ..decision?
            },
        ))
    }

    /// Every check, and the decision it makes, without a reservation generation.
    fn decide(
        &self,
        policies: &Policies,
        view: &View<'_>,
        strategy: StrategyTag,
        proposal: &Proposal,
        charged: bool,
    ) -> Result<Decision, Denial> {
        let scene = Scene {
            holdings: Holdings {
                state: self,
                marks: view.marks,
                books: view.books,
            },
            view,
            owner: Owner {
                account: proposal.account,
                strategy,
                instrument: proposal.instrument,
            },
            proposal,
            currency: view.spec.settlement(),
        };
        let (reduces, unmarked) = scene.run(policies, charged)?;
        let reference_revision = scene
            .holdings
            .mark(&proposal.instrument)
            .map_or(view.spec_revision, |mark| mark.revision);
        Ok(Decision {
            generation: 0,
            rule_version: policies.version(),
            reference_revision,
            decided_at: view.now,
            reduces_exposure: reduces,
            unmarked,
        })
    }
}
