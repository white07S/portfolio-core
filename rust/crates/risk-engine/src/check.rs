//! The ordered checks of one new order, and the single step that reserves it.

use clock::Timestamp;
use ids::{InstrumentId, StrategyTag};
use instruments::InstrumentSpec;
use money::arithmetic::exact_mul;
use money::{Currency, Notional, Price, Size};
use orders::Scope as AccountScope;
use portfolio::Book;
use rust_decimal::Decimal;
use strategy_engine::Proposal;

use crate::passed::{Decision, PassedOrder};
use crate::policy::{OrderKind, Policies, Policy, PositionRule, RuleId};
use crate::refusal::Refusal;
use crate::reservation::{NewReservation, Owner, RiskScope};
use crate::state::{Outstanding, RiskState};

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

/// The first check an order failed. Nothing was reserved or counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleRefusal {
    pub check: Check,
    /// The rule whose limit it broke; none when no rule covers the order or the check is not
    /// a rule's (cash, the reference price).
    pub rule: Option<RuleId>,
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

fn refuse<T>(check: Check, policy: Option<&Policy>) -> Result<T, Denial> {
    Err(Denial::Rule(RuleRefusal {
        check,
        rule: policy.map(|policy| policy.rule),
        unmarked: None,
    }))
}

fn add(a: Decimal, b: Decimal) -> Result<Decimal, Refusal> {
    a.checked_add(b).ok_or(Refusal::Arithmetic)
}
fn sub(a: Decimal, b: Decimal) -> Result<Decimal, Refusal> {
    a.checked_sub(b).ok_or(Refusal::Arithmetic)
}

/// Whether a measure is within its cap. A measure already above the cap may still pass when the
/// order is a proven reduction that does not make it worse.
fn within<T: PartialOrd>(after: T, before: T, cap: T, reduces: bool) -> bool {
    after <= cap || (reduces && before > cap && after <= before)
}

/// The positions an instrument can end up in: `[position - sells, position + buys]`.
#[derive(Debug, Clone, Copy)]
struct Reach {
    low: Decimal,
    high: Decimal,
}

impl Reach {
    fn worst(self) -> Decimal {
        self.low.abs().max(self.high.abs())
    }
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
        own_before: Notional,
        own_after: Notional,
    },
}

struct Scene<'a> {
    state: &'a RiskState,
    view: &'a View<'a>,
    owner: Owner,
    proposal: &'a Proposal,
    currency: Currency,
}

impl Scene<'_> {
    fn mark(&self, instrument: &InstrumentId) -> Option<&Mark> {
        self.view.marks.iter().find(|mark| mark.instrument == *instrument)
    }

    fn own_reference(&self) -> Option<Price> {
        self.mark(&self.owner.instrument).and_then(|mark| mark.reference)
    }

    fn book(&self, account: AccountScope) -> Result<&Book, Refusal> {
        self.view
            .books
            .iter()
            .copied()
            .find(|book| *book.scope() == account)
            .ok_or(Refusal::UnknownBook)
    }

    /// The booked position of `instrument` as `scope` sees it. A strategy sees only what its own
    /// accepted fills added up to; holdings nobody claimed are not its headroom.
    fn position(&self, scope: RiskScope, instrument: &InstrumentId) -> Result<Decimal, Refusal> {
        match scope {
            RiskScope::Account(account) => Ok(self
                .book(account)?
                .position(instrument)
                .map_or(Decimal::ZERO, portfolio::Position::quantity)),
            RiskScope::Node | RiskScope::Instrument(_) => {
                let mut total = Decimal::ZERO;
                for book in self.view.books {
                    if let Some(position) = book.position(instrument) {
                        total = add(total, position.quantity())?;
                    }
                }
                Ok(total)
            }
            RiskScope::Strategy(tag) => Ok(match self.state.position(tag, instrument) {
                Some(held) => sub(held.bought.to_decimal(), held.sold.to_decimal())?,
                None => Decimal::ZERO,
            }),
        }
    }

    /// The order's side and quantity added to `outstanding`, when `with_order` is set.
    fn outstanding(
        &self,
        scope: RiskScope,
        instrument: &InstrumentId,
        with_order: bool,
    ) -> Result<Outstanding, Refusal> {
        let mut out = self.state.outstanding(scope, instrument)?;
        if with_order && *instrument == self.owner.instrument && self.owner.is_in(scope) {
            let own = Size::from_decimal(self.proposal.quantity.to_decimal())?;
            match self.proposal.side {
                contracts::OrderSide::Buy => out.buy = out.buy.checked_add(own)?,
                contracts::OrderSide::Sell => out.sell = out.sell.checked_add(own)?,
            }
        }
        Ok(out)
    }

    fn reach(&self, scope: RiskScope, instrument: &InstrumentId, with_order: bool) -> Result<Reach, Refusal> {
        let position = self.position(scope, instrument)?;
        let out = self.outstanding(scope, instrument, with_order)?;
        Ok(Reach {
            low: sub(position, out.sell.to_decimal())?,
            high: add(position, out.buy.to_decimal())?,
        })
    }

    /// The value the worst case of one instrument counts at: its larger absolute position
    /// endpoint times the largest absolute of its reference and every limit price outstanding.
    fn contribution(
        &self,
        scope: RiskScope,
        instrument: &InstrumentId,
        reference: Price,
        with_order: bool,
    ) -> Result<Notional, Refusal> {
        let mut price = reference.to_decimal().abs();
        for held in self.state.reservations() {
            if held.owner().instrument == *instrument && held.owner().is_in(scope) {
                price = price.max(held.worst_limit());
            }
        }
        if with_order && *instrument == self.owner.instrument && self.owner.is_in(scope) {
            price = price.max(self.proposal.limit.to_decimal().abs());
        }
        let quantity = self.reach(scope, instrument, with_order)?.worst();
        Ok(Notional::from_decimal(exact_mul(quantity, price)?)?)
    }

    /// Whether anything is held or working in `instrument` within `scope`.
    fn involved(&self, scope: RiskScope, instrument: &InstrumentId) -> Result<bool, Refusal> {
        let out = self.outstanding(scope, instrument, false)?;
        Ok(!self.position(scope, instrument)?.is_zero() || out.buy > Size::ZERO || out.sell > Size::ZERO)
    }

    /// The first instrument held or working in `scope` that has no mark at all.
    fn first_without_mark(&self, scope: RiskScope) -> Option<InstrumentId> {
        let unmarked = |instrument: &InstrumentId| self.mark(instrument).is_none();
        let held = self
            .state
            .reservations()
            .filter(|held| held.owner().is_in(scope))
            .map(|held| held.owner().instrument);
        let booked = self.state.positions().filter_map(|held| {
            matches!(scope, RiskScope::Strategy(tag) if tag == held.strategy).then_some(held.instrument)
        });
        let in_books = self.view.books.iter().flat_map(|book| {
            let wanted = match scope {
                RiskScope::Account(account) => *book.scope() == account,
                RiskScope::Node | RiskScope::Instrument(_) => true,
                RiskScope::Strategy(_) => false,
            };
            book.positions()
                .filter(move |_| wanted)
                .map(|(instrument, _)| instrument)
        });
        held.chain(booked).chain(in_books).find(unmarked)
    }

    /// The gross value in the order's currency within `scope`, before and after the order.
    fn gross(&self, scope: RiskScope, reference: Price) -> Result<Gross, Refusal> {
        let own = self.owner.instrument;
        let own_before = self.contribution(scope, &own, reference, false)?;
        let own_after = self.contribution(scope, &own, reference, true)?;
        let mut others = Notional::ZERO;
        let mut defect = self.first_without_mark(scope);
        let mut unknown = defect.is_some();
        for mark in self.view.marks {
            if mark.currency != self.currency
                || mark.instrument == own
                || !self.involved(scope, &mark.instrument)?
            {
                continue;
            }
            match mark.reference {
                Some(price) => {
                    others =
                        others.checked_add(self.contribution(scope, &mark.instrument, price, false)?)?;
                }
                None => {
                    unknown = true;
                    if !mark.closed && defect.is_none() {
                        defect = Some(mark.instrument);
                    }
                }
            }
        }
        Ok(if unknown {
            Gross::Unknown {
                unmarked: defect,
                own_before,
                own_after,
            }
        } else {
            Gross::Known {
                before: others.checked_add(own_before)?,
                after: others.checked_add(own_after)?,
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
            let position = self.position(scope, &instrument)?;
            let others = self.outstanding(scope, &instrument, false)?;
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
            let before = self.reach(policy.scope, &instrument, false)?.worst();
            let after = self.reach(policy.scope, &instrument, true)?.worst();
            let value_before = self.contribution(policy.scope, &instrument, reference, false)?;
            let value_after = self.contribution(policy.scope, &instrument, reference, true)?;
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
        if covering().next().is_none() {
            return refuse(Check::InstrumentNotAllowed, None);
        }
        if let Some(policy) = covering().find(|policy| !policy.order_kinds.contains(&OrderKind::Limit)) {
            return refuse(Check::OrderTypeNotAllowed, Some(policy));
        }
        if let Some(policy) = covering().find(|policy| !policy.phases.contains(&proposal.phase.phase)) {
            return refuse(Check::PhaseNotAllowed, Some(policy));
        }
        let revision_matches = self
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
        let instrument = self.owner.instrument;
        for policy in policies.covering(&self.owner) {
            let before = self.reach(policy.scope, &instrument, false)?;
            let after = self.reach(policy.scope, &instrument, true)?;
            let long_only_broken =
                policy.position_rule == PositionRule::LongOnly && after.low < Decimal::ZERO;
            if long_only_broken
                || !within(
                    after.worst(),
                    before.worst(),
                    policy.max_position.to_decimal(),
                    reduces,
                )
            {
                return refuse(Check::PositionRule, Some(policy));
            }
        }
        Ok(())
    }

    /// Cash must cover the debit after waiting fees and the debits already reserved. Proceeds
    /// of another working order are not credited.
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
        let book = self.book(self.owner.account)?;
        let booked = book
            .cash()
            .iter()
            .find(|balance| balance.currency() == self.currency)
            .map_or(Decimal::ZERO, |balance| balance.amount());
        let waiting = book
            .waiting_amount(self.currency)
            .map_err(|_| Refusal::Arithmetic)?
            .amount();
        let reserved = self
            .state
            .reserved_cash(RiskScope::Account(self.owner.account), self.currency)?
            .to_decimal()?;
        let available = sub(sub(booked, waiting)?, reserved)?;
        if debit > available {
            return refuse(Check::CashLimit, None);
        }
        Ok(())
    }

    fn sizes(&self, policies: &Policies) -> Result<(), Denial> {
        let value = self.order_value()?;
        for policy in policies.covering(&self.owner) {
            let over_quantity = self.proposal.quantity.to_decimal() > policy.max_order_quantity.to_decimal();
            let over_value = policy
                .max_order_notional
                .get(self.currency)
                .is_none_or(|cap| value > cap);
            if over_quantity || over_value {
                return refuse(Check::OrderSize, Some(policy));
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
            let used = self.state.usage(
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
            let over_value = policy
                .period
                .notional
                .get(self.currency)
                .is_none_or(|cap| notional > cap);
            if quantity > policy.period.quantity || over_value {
                return refuse(Check::PeriodSize, Some(policy));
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
            Some(policy) => refuse(Check::PriceCollar, Some(policy)),
            None => Ok(()),
        }
    }

    fn rates(&self, policies: &Policies) -> Result<(), Denial> {
        for policy in policies.covering(&self.owner) {
            let used = self.state.usage(
                policy.scope,
                self.view.now,
                policy.rate.window,
                &self.owner.instrument,
                self.currency,
            )?;
            if used.admissions >= usize::try_from(policy.rate.max).map_err(|_| Refusal::Arithmetic)? {
                return refuse(Check::OrderRate, Some(policy));
            }
        }
        Ok(())
    }

    /// Returns the instrument a passed reduction left unmarked, for the caller to halt.
    fn exposure(&self, policies: &Policies, reduces: bool) -> Result<Option<InstrumentId>, Denial> {
        let mut passed_unmarked = None;
        let instrument = self.owner.instrument;
        let Some(reference) = self.own_reference() else {
            return refuse(Check::ReferenceUnavailable, None);
        };
        for policy in policies.covering(&self.owner) {
            let before = self.reach(policy.scope, &instrument, false)?.worst();
            let after = self.reach(policy.scope, &instrument, true)?.worst();
            if !within(after, before, policy.max_exposure.quantity.to_decimal(), reduces) {
                return refuse(Check::ExposureLimit, Some(policy));
            }
            let Some(cap) = policy.max_exposure.notional.get(self.currency) else {
                return refuse(Check::ExposureLimit, Some(policy));
            };
            match self.gross(policy.scope, reference)? {
                Gross::Known { before, after } => {
                    if !within(after, before, cap, reduces) {
                        return refuse(Check::ExposureLimit, Some(policy));
                    }
                }
                Gross::Unknown {
                    unmarked,
                    own_before,
                    own_after,
                } => {
                    // The total cannot be known, so only a proven non-increase may pass: the
                    // unknown contributions are untouched because they are other instruments.
                    if !(reduces && own_after <= own_before) {
                        return Err(Denial::Rule(RuleRefusal {
                            check: Check::ReferenceUnavailable,
                            rule: Some(policy.rule),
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
            state: self,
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
