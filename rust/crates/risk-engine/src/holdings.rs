//! What is held and working in a scope, read from the books, the marks and the reservations.
//! Admission asks it with the new order counted; the breach evaluation asks it without one.

use ids::InstrumentId;
use money::arithmetic::exact_mul;
use money::{Currency, Notional, Price, Size};
use orders::Scope as AccountScope;
use portfolio::Book;
use rust_decimal::Decimal;
use strategy_engine::Proposal;

use crate::check::Mark;
use crate::refusal::Refusal;
use crate::reservation::{Owner, RiskScope};
use crate::state::{Outstanding, RiskState};

/// An order that is not reserved yet, counted on top of what is.
pub(crate) type Order<'a> = (&'a Owner, &'a Proposal);

pub(crate) fn add(a: Decimal, b: Decimal) -> Result<Decimal, Refusal> {
    a.checked_add(b).ok_or(Refusal::Arithmetic)
}
pub(crate) fn sub(a: Decimal, b: Decimal) -> Result<Decimal, Refusal> {
    a.checked_sub(b).ok_or(Refusal::Arithmetic)
}

/// The positions an instrument can end up in: `[position - sells, position + buys]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reach {
    pub(crate) low: Decimal,
    pub(crate) high: Decimal,
}

impl Reach {
    pub(crate) fn worst(self) -> Decimal {
        self.low.abs().max(self.high.abs())
    }
}

/// The value in one currency of what is held or working in a scope.
pub(crate) struct Valued {
    /// The sum over the instruments that have a reference: all of it unless `unknown`.
    pub(crate) known: Notional,
    /// An instrument has no eligible reference, so the total is not known.
    pub(crate) unknown: bool,
    /// The first instrument whose missing reference is a defect; none when every gap is a
    /// closed stream.
    pub(crate) defect: Option<InstrumentId>,
}

/// One account's cash in one currency.
pub(crate) struct Cash {
    pub(crate) booked: Decimal,
    /// Fees that are known but not booked yet.
    pub(crate) waiting: Decimal,
    /// The worst-case debits of the reservations.
    pub(crate) reserved: Decimal,
}

#[derive(Clone, Copy)]
pub(crate) struct Holdings<'a> {
    pub(crate) state: &'a RiskState,
    pub(crate) marks: &'a [Mark],
    pub(crate) books: &'a [&'a Book],
}

impl<'a> Holdings<'a> {
    pub(crate) fn mark(&self, instrument: &InstrumentId) -> Option<&'a Mark> {
        self.marks.iter().find(|mark| mark.instrument == *instrument)
    }

    pub(crate) fn reference(&self, instrument: &InstrumentId) -> Option<Price> {
        self.mark(instrument).and_then(|mark| mark.reference)
    }

    pub(crate) fn book(&self, account: AccountScope) -> Result<&'a Book, Refusal> {
        self.books
            .iter()
            .copied()
            .find(|book| *book.scope() == account)
            .ok_or(Refusal::UnknownBook)
    }

    /// The booked position of `instrument` as `scope` sees it. A strategy sees only what its own
    /// accepted fills and the adoptions that name it owner added up to; holdings nobody claimed are not its headroom.
    pub(crate) fn position(&self, scope: RiskScope, instrument: &InstrumentId) -> Result<Decimal, Refusal> {
        match scope {
            RiskScope::Account(account) => Ok(self
                .book(account)?
                .position(instrument)
                .map_or(Decimal::ZERO, portfolio::Position::quantity)),
            // An instrument's scope holds that instrument only.
            RiskScope::Instrument(own) if own != *instrument => Ok(Decimal::ZERO),
            RiskScope::Node | RiskScope::Instrument(_) => {
                let mut total = Decimal::ZERO;
                for book in self.books {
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

    /// The reservations' outstanding quantity, with `order`'s added when it counts in `scope`.
    pub(crate) fn outstanding(
        &self,
        scope: RiskScope,
        instrument: &InstrumentId,
        order: Option<Order<'_>>,
    ) -> Result<Outstanding, Refusal> {
        let mut out = self.state.outstanding(scope, instrument)?;
        if let Some((owner, proposal)) = order
            && *instrument == owner.instrument
            && owner.is_in(scope)
        {
            let own = Size::from_decimal(proposal.quantity.to_decimal())?;
            match proposal.side {
                contracts::OrderSide::Buy => out.buy = out.buy.checked_add(own)?,
                contracts::OrderSide::Sell => out.sell = out.sell.checked_add(own)?,
            }
        }
        Ok(out)
    }

    pub(crate) fn reach(
        &self,
        scope: RiskScope,
        instrument: &InstrumentId,
        order: Option<Order<'_>>,
    ) -> Result<Reach, Refusal> {
        let position = self.position(scope, instrument)?;
        let out = self.outstanding(scope, instrument, order)?;
        Ok(Reach {
            low: sub(position, out.sell.to_decimal())?,
            high: add(position, out.buy.to_decimal())?,
        })
    }

    /// The value the worst case of one instrument counts at: its larger absolute position
    /// endpoint times the largest absolute of its reference and every limit price outstanding.
    pub(crate) fn contribution(
        &self,
        scope: RiskScope,
        instrument: &InstrumentId,
        reference: Price,
        order: Option<Order<'_>>,
    ) -> Result<Notional, Refusal> {
        let mut price = reference.to_decimal().abs();
        for held in self.state.reservations() {
            if held.owner().instrument == *instrument && held.owner().is_in(scope) {
                price = price.max(held.worst_limit());
            }
        }
        if let Some((owner, proposal)) = order
            && *instrument == owner.instrument
            && owner.is_in(scope)
        {
            price = price.max(proposal.limit.to_decimal().abs());
        }
        let quantity = self.reach(scope, instrument, order)?.worst();
        Ok(Notional::from_decimal(exact_mul(quantity, price)?)?)
    }

    /// Whether anything is held or working in `instrument` within `scope`.
    pub(crate) fn involved(&self, scope: RiskScope, instrument: &InstrumentId) -> Result<bool, Refusal> {
        let out = self.outstanding(scope, instrument, None)?;
        Ok(!self.position(scope, instrument)?.is_zero() || out.buy > Size::ZERO || out.sell > Size::ZERO)
    }

    /// The first instrument held or working in `scope` that has no mark at all.
    pub(crate) fn first_without_mark(&self, scope: RiskScope) -> Option<InstrumentId> {
        self.unmarked(scope).next()
    }

    /// Every instrument held or working in `scope` that has no mark at all. One that is held or
    /// working in several places comes more than once.
    pub(crate) fn unmarked(&self, scope: RiskScope) -> impl Iterator<Item = InstrumentId> + '_ {
        let unmarked = |instrument: &InstrumentId| self.mark(instrument).is_none();
        let held = self
            .state
            .reservations()
            .filter(move |held| held.owner().is_in(scope))
            .map(|held| held.owner().instrument);
        let booked = self.state.positions().filter_map(move |held| {
            matches!(scope, RiskScope::Strategy(tag) if tag == held.strategy).then_some(held.instrument)
        });
        let in_books = self.books.iter().flat_map(move |book| {
            let wanted = match scope {
                RiskScope::Account(account) => *book.scope() == account,
                RiskScope::Node | RiskScope::Instrument(_) => true,
                RiskScope::Strategy(_) => false,
            };
            book.positions()
                .filter(move |(instrument, _)| {
                    wanted && !matches!(scope, RiskScope::Instrument(own) if own != *instrument)
                })
                .map(|(instrument, _)| instrument)
        });
        held.chain(booked).chain(in_books).filter(unmarked)
    }

    /// The value in `currency` of everything held or working in `scope`, but for `except`.
    pub(crate) fn valued(
        &self,
        scope: RiskScope,
        currency: Currency,
        except: Option<InstrumentId>,
    ) -> Result<Valued, Refusal> {
        let mut known = Notional::ZERO;
        let mut defect = self.first_without_mark(scope);
        let mut unknown = defect.is_some();
        for mark in self.marks {
            if mark.currency != currency
                || except == Some(mark.instrument)
                || !self.involved(scope, &mark.instrument)?
            {
                continue;
            }
            match mark.reference {
                Some(price) => {
                    known = known.checked_add(self.contribution(scope, &mark.instrument, price, None)?)?;
                }
                None => {
                    unknown = true;
                    if !mark.closed && defect.is_none() {
                        defect = Some(mark.instrument);
                    }
                }
            }
        }
        Ok(Valued {
            known,
            unknown,
            defect,
        })
    }

    pub(crate) fn cash(&self, account: AccountScope, currency: Currency) -> Result<Cash, Refusal> {
        let book = self.book(account)?;
        let booked = book
            .cash()
            .iter()
            .find(|balance| balance.currency() == currency)
            .map_or(Decimal::ZERO, |balance| balance.amount());
        let waiting = book
            .waiting_amount(currency)
            .map_err(|_| Refusal::Arithmetic)?
            .amount();
        let reserved = self
            .state
            .reserved_cash(RiskScope::Account(account), currency)?
            .to_decimal()?;
        Ok(Cash {
            booked,
            waiting,
            reserved,
        })
    }
}
