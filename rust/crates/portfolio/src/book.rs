use std::collections::VecDeque;
use std::time::Duration;

use clock::Timestamp;
use contracts::OrderSide;
use money::{Currency, MoneyError, Price, arithmetic::exact_add, notional};
use rust_decimal::Decimal;

use ids::{ExecutionId, FeeId, InstrumentId, MovementId};
use instruments::InstrumentSpec;

use orders::{Booking, FillBook, Scope};

use crate::fee::{Waiting, post};
use crate::position::Lot;
use crate::{Adoption, AdoptionDisposition, AdoptionRecord, adoption::MAX_ADOPTED_LOTS};
use crate::{ApplyError, Balance, Capacity, Position};
use crate::{
    CashConversion, CashMovement, ExecutionConfirmation, ExecutionFee, FeeDisposition, FeeStatus,
    MovementDisposition, MovementKind, MovementTotals, WaitingFee,
};

/// The most a [`Book`] holds, set when it is built. Every limit is required and above zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Instruments with a position. A position that returns to flat keeps its place, because
    /// it holds the realized profit.
    pub positions: usize,
    /// Open FIFO lots in each position.
    pub lots_per_position: usize,
    /// Cash currencies, those of the opening cash included.
    pub currencies: usize,
    /// Fees, cash movements and conversions the book remembers, together; a fee may be waiting.
    /// None is ever forgotten, so that an old redelivery cannot be applied twice; when the tables
    /// are full a new one is refused.
    pub accounting_identities: usize,
    /// Fees waiting for their execution, overdue ones included. At most `accounting_identities`.
    pub waiting_fees: usize,
}

/// A position as [`Book::restore`] takes it, read earlier from a [`Position`].
#[derive(Debug, Clone)]
pub struct RestoredPosition<L> {
    pub instrument: InstrumentId,
    /// Signed.
    pub quantity: Decimal,
    /// Its currency is the position's.
    pub realized: Balance,
    /// [`Position::filled`].
    pub filled: bool,
    /// [`Position::lots`], oldest first. The cost basis follows from them.
    pub lots: L,
}

/// A saved fee, and where it waits if it has not been applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoredFee {
    pub fee: ExecutionFee,
    pub waiting: Option<RestoredWaiting>,
}

/// When a saved fee that still waits was admitted, and its grace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoredWaiting {
    /// When the fee was first admitted.
    pub admitted_at: Timestamp,
    /// The deadline set then; restoring never restarts it.
    pub deadline: Timestamp,
    pub overdue: bool,
}

/// What a saved book holds beyond its fills, as [`Book::restore`] takes it.
#[derive(Debug, Clone)]
pub struct RestoredAccounting<F, M, V, FT, MT, A> {
    /// Every admitted fee, in fee-id order.
    pub fees: F,
    /// Every admitted cash movement, in movement-id order.
    pub movements: M,
    /// Every admitted conversion, in movement-id order.
    pub conversions: V,
    /// [`Book::applied_fees`].
    pub fee_totals: FT,
    /// [`Book::movement_totals`].
    pub movement_totals: MT,
    /// [`Book::adoptions`], in evidence-id order.
    pub adoptions: A,
}

/// One venue/account book. Its state must be reconstructed by replay, or with
/// [`Book::restore`], before accepting new events after a restart. It keeps no execution ids:
/// `orders::ExecutionLedger` does.
///
/// All its storage is reserved when it is built, so booking a fill and [`Book::copy_from`] do
/// not allocate. A clone reserves the same storage again.
#[derive(Debug)]
pub struct Book {
    pub(crate) scope: Scope,
    limits: Limits,
    /// Sorted by instrument.
    positions: Vec<(InstrumentId, Position)>,
    /// Lot storage for the positions not yet opened.
    spare: Vec<VecDeque<Lot>>,
    pub(crate) cash: Vec<Balance>,
    /// Applied fee totals, one balance per currency that has had a fee applied.
    fee_totals: Vec<Balance>,
    /// Every admitted fee, sorted by fee id.
    fees: Vec<ExecutionFee>,
    /// Every admitted cash movement, sorted by movement id. Shares `accounting_identities`
    /// with `fees`.
    movements: Vec<CashMovement>,
    /// Every admitted conversion, sorted by id; no id is also a movement's. Shares
    /// `accounting_identities` too.
    conversions: Vec<CashConversion>,
    /// Applied movement and conversion totals, one entry per currency that has had either.
    movement_totals: Vec<MovementTotals>,
    /// Fees not yet applied, sorted by fee id.
    waiting: Vec<Waiting>,
    /// Every adoption's record, sorted by evidence id; at most one per lot a book can hold.
    adoptions: Vec<AdoptionRecord>,
    /// Scratch copies of `cash` and `fee_totals`: an update is made here and swapped in once
    /// every check has passed. Not part of the book's state.
    stage_cash: Vec<Balance>,
    stage_fees: Vec<Balance>,
    stage_movements: Vec<MovementTotals>,
}

impl Book {
    /// Start flat with explicit opening cash, reserving room for `limits`. An empty list means
    /// zero cash. Positions an account already holds are taken with [`Book::adopt`]: their
    /// lots, with no cash and no fill.
    pub fn new(scope: Scope, limits: Limits, opening_cash: Vec<Balance>) -> Result<Self, ApplyError> {
        for (index, balance) in opening_cash.iter().enumerate() {
            if opening_cash
                .iter()
                .take(index)
                .any(|b| b.currency().code() == balance.currency().code())
            {
                return Err(ApplyError::DuplicateCurrency);
            }
        }
        let mut book = Self::reserve(scope, limits)?;
        if opening_cash.len() > limits.currencies {
            return Err(ApplyError::CapacityReached(Capacity::Currencies));
        }
        book.cash.extend(opening_cash);
        Ok(book)
    }

    /// An empty book with all its storage.
    fn reserve(scope: Scope, limits: Limits) -> Result<Self, ApplyError> {
        let Limits {
            positions,
            lots_per_position,
            currencies,
            accounting_identities,
            waiting_fees,
        } = limits;
        if positions == 0
            || lots_per_position == 0
            || currencies == 0
            || accounting_identities == 0
            || waiting_fees == 0
        {
            return Err(ApplyError::ZeroCapacity);
        }
        if waiting_fees > accounting_identities {
            return Err(ApplyError::WaitingFeesExceedIdentities);
        }
        // Refuse a total no address space holds before reserving it piece by piece.
        positions
            .checked_mul(lots_per_position)
            .and_then(|lots| lots.checked_mul(size_of::<Lot>()))
            .filter(|bytes| isize::try_from(*bytes).is_ok())
            .ok_or(ApplyError::CapacityTooLarge)?;
        let mut book = Self {
            scope,
            limits,
            positions: Vec::new(),
            spare: Vec::new(),
            cash: Vec::new(),
            fee_totals: Vec::new(),
            fees: Vec::new(),
            movements: Vec::new(),
            conversions: Vec::new(),
            movement_totals: Vec::new(),
            waiting: Vec::new(),
            adoptions: Vec::new(),
            stage_cash: Vec::new(),
            stage_fees: Vec::new(),
            stage_movements: Vec::new(),
        };
        let too_large = |_| ApplyError::CapacityTooLarge;
        book.positions.try_reserve_exact(positions).map_err(too_large)?;
        book.spare.try_reserve_exact(positions).map_err(too_large)?;
        book.cash.try_reserve_exact(currencies).map_err(too_large)?;
        book.fee_totals.try_reserve_exact(currencies).map_err(too_large)?;
        book.stage_cash.try_reserve_exact(currencies).map_err(too_large)?;
        book.stage_fees.try_reserve_exact(currencies).map_err(too_large)?;
        book.stage_movements
            .try_reserve_exact(currencies)
            .map_err(too_large)?;
        book.movement_totals
            .try_reserve_exact(currencies)
            .map_err(too_large)?;
        book.fees
            .try_reserve_exact(accounting_identities)
            .map_err(too_large)?;
        book.movements
            .try_reserve_exact(accounting_identities)
            .map_err(too_large)?;
        book.conversions
            .try_reserve_exact(accounting_identities)
            .map_err(too_large)?;
        book.waiting.try_reserve_exact(waiting_fees).map_err(too_large)?;
        book.adoptions
            .try_reserve_exact(positions.saturating_mul(lots_per_position))
            .map_err(too_large)?;
        for _ in 0..positions {
            let mut lots = VecDeque::new();
            lots.try_reserve_exact(lots_per_position).map_err(too_large)?;
            book.spare.push(lots);
        }
        Ok(book)
    }

    /// Replace this state with `source`, which must have been built with the same limits.
    /// Does not allocate.
    pub fn copy_from(&mut self, source: &Self) {
        debug_assert_eq!(self.limits, source.limits);
        self.scope = source.scope;
        self.spare
            .extend(self.positions.drain(..).map(|(_, position)| position.into_lots()));
        for (instrument, position) in &source.positions {
            // Equal limits leave a spare for every position of the source.
            let lots = self.spare.pop().unwrap_or_default();
            let mut copy = Position::flat(position.cost_basis().currency(), lots);
            copy.copy_from(position);
            self.positions.push((*instrument, copy));
        }
        self.cash.clear();
        self.cash.extend_from_slice(&source.cash);
        self.fee_totals.clear();
        self.fee_totals.extend_from_slice(&source.fee_totals);
        self.fees.clear();
        self.fees.extend_from_slice(&source.fees);
        self.movements.clear();
        self.movements.extend_from_slice(&source.movements);
        self.conversions.clear();
        self.conversions.extend_from_slice(&source.conversions);
        self.movement_totals.clear();
        self.movement_totals.extend_from_slice(&source.movement_totals);
        self.waiting.clear();
        self.waiting.extend_from_slice(&source.waiting);
        self.adoptions.clear();
        self.adoptions.extend_from_slice(&source.adoptions);
    }

    /// Replace the whole state with saved state: cash, positions, the remembered fees,
    /// movements and conversions, their totals and the waiting fees with their original deadlines. Every rule
    /// and limit is checked first, so a refusal changes nothing. Does not allocate.
    ///
    /// Cash and realized profit are taken as saved; they are not derived again. The totals must
    /// be what the saved movements and conversions, and the saved fees that are not waiting, add
    /// up to.
    pub fn restore<C, P, L, F, M, V, FT, MT, A>(
        &mut self,
        cash: C,
        positions: P,
        accounting: RestoredAccounting<F, M, V, FT, MT, A>,
    ) -> Result<(), ApplyError>
    where
        C: IntoIterator<Item = Balance> + Clone,
        P: IntoIterator<Item = RestoredPosition<L>> + Clone,
        L: IntoIterator<Item = (Decimal, Price, Option<Timestamp>)> + Clone,
        F: IntoIterator<Item = RestoredFee> + Clone,
        M: IntoIterator<Item = CashMovement> + Clone,
        V: IntoIterator<Item = CashConversion> + Clone,
        FT: IntoIterator<Item = Balance> + Clone,
        MT: IntoIterator<Item = MovementTotals> + Clone,
        A: IntoIterator<Item = AdoptionRecord> + Clone,
    {
        let RestoredAccounting {
            fees,
            movements,
            conversions,
            fee_totals,
            movement_totals,
            adoptions,
        } = accounting;
        for (index, balance) in cash.clone().into_iter().enumerate() {
            if index >= self.limits.currencies {
                return Err(ApplyError::CapacityReached(Capacity::Currencies));
            }
            let code = balance.currency();
            if cash
                .clone()
                .into_iter()
                .take(index)
                .any(|other| other.currency().code() == code.code())
            {
                return Err(ApplyError::DuplicateCurrency);
            }
        }
        let mut last = None;
        for (index, position) in positions.clone().into_iter().enumerate() {
            if index >= self.limits.positions {
                return Err(ApplyError::CapacityReached(Capacity::Positions));
            }
            // In instrument order, each once, in a currency the book has cash in.
            let currency = position.realized.currency();
            if last.is_some_and(|last| last >= position.instrument)
                || !cash.clone().into_iter().any(|held| held.currency() == currency)
            {
                return Err(ApplyError::BrokenState);
            }
            last = Some(position.instrument);
            Position::basis_of(position.quantity, position.lots, self.limits.lots_per_position)?;
        }
        self.check_accounting(
            &cash,
            &fees,
            &movements,
            &conversions,
            &fee_totals,
            &movement_totals,
        )?;
        let mut previous = None;
        for (index, record) in adoptions.clone().into_iter().enumerate() {
            // In evidence order, each once, for an instrument the book holds, with lots inside
            // the position's limit that no other adoption of the instrument claims.
            let end = record.first.checked_add(record.count);
            if index
                >= self
                    .limits
                    .positions
                    .saturating_mul(self.limits.lots_per_position)
                || previous.is_some_and(|previous| previous >= record.evidence)
                || record.count == 0
                || record.count > MAX_ADOPTED_LOTS
                || end.is_none_or(|end| end > self.limits.lots_per_position)
                // Records of an instrument run from its first lot without a gap: each starts at
                // lot 0 or where another record of the instrument ends. Evidence order need not
                // be the order the adoptions were applied in.
                || (record.first != 0
                    && !adoptions.clone().into_iter().any(|other| {
                        other.instrument == record.instrument
                            && other.first.checked_add(other.count) == Some(record.first)
                    }))
                || !positions
                    .clone()
                    .into_iter()
                    .any(|held| held.instrument == record.instrument)
                || adoptions.clone().into_iter().any(|other| {
                    other.evidence != record.evidence
                        && other.instrument == record.instrument
                        && (other.owner != record.owner
                            || (other.first < record.first.saturating_add(record.count)
                                && record.first < other.first.saturating_add(other.count)))
                })
            {
                return Err(ApplyError::BrokenState);
            }
            previous = Some(record.evidence);
        }

        self.spare
            .extend(self.positions.drain(..).map(|(_, position)| position.into_lots()));
        self.cash.clear();
        self.cash.extend(cash);
        self.fee_totals.clear();
        self.fee_totals.extend(fee_totals);
        self.movements.clear();
        self.movements.extend(movements);
        self.conversions.clear();
        self.conversions.extend(conversions);
        self.movement_totals.clear();
        self.movement_totals.extend(movement_totals);
        self.adoptions.clear();
        self.adoptions.extend(adoptions);
        self.fees.clear();
        self.waiting.clear();
        for RestoredFee { fee, waiting } in fees {
            self.fees.push(fee);
            if let Some(waiting) = waiting {
                self.waiting.push(Waiting {
                    fee: fee.id(),
                    execution: fee.execution(),
                    admitted_at: waiting.admitted_at,
                    deadline: waiting.deadline,
                    overdue: waiting.overdue,
                });
            }
        }
        for saved in positions {
            let currency = saved.realized.currency();
            let basis =
                Position::basis_of(saved.quantity, saved.lots.clone(), self.limits.lots_per_position)?;
            let lots = self
                .spare
                .pop()
                .ok_or(ApplyError::CapacityReached(Capacity::Positions))?;
            let mut position = Position::flat(currency, lots);
            position.restore(
                saved.quantity,
                Balance::new(basis, currency),
                saved.realized,
                saved.filled,
                saved.lots,
            );
            self.positions.push((saved.instrument, position));
        }
        Ok(())
    }

    /// The rules and limits of the saved fees, movements, conversions and totals.
    fn check_accounting<C, F, M, V, FT, MT>(
        &self,
        cash: &C,
        fees: &F,
        movements: &M,
        conversions: &V,
        fee_totals: &FT,
        movement_totals: &MT,
    ) -> Result<(), ApplyError>
    where
        C: IntoIterator<Item = Balance> + Clone,
        F: IntoIterator<Item = RestoredFee> + Clone,
        M: IntoIterator<Item = CashMovement> + Clone,
        V: IntoIterator<Item = CashConversion> + Clone,
        FT: IntoIterator<Item = Balance> + Clone,
        MT: IntoIterator<Item = MovementTotals> + Clone,
    {
        let held = |currency: Currency| cash.clone().into_iter().any(|b| b.currency() == currency);
        for (index, total) in fee_totals.clone().into_iter().enumerate() {
            let currency = total.currency();
            if index >= self.limits.currencies
                || !held(currency)
                || total.amount() < Decimal::ZERO
                || fee_totals
                    .clone()
                    .into_iter()
                    .take(index)
                    .any(|other| other.currency().code() == currency.code())
            {
                return Err(ApplyError::BrokenState);
            }
        }
        for (index, total) in movement_totals.clone().into_iter().enumerate() {
            let currency = total.currency();
            let magnitudes = [
                total.deposits(),
                total.withdrawals(),
                total.dividends(),
                total.charges(),
            ];
            if index >= self.limits.currencies
                || !held(currency)
                || magnitudes.iter().any(|value| *value < Decimal::ZERO)
                || movement_totals
                    .clone()
                    .into_iter()
                    .take(index)
                    .any(|other| other.currency().code() == currency.code())
            {
                return Err(ApplyError::BrokenState);
            }
        }
        let (mut identities, mut waiting_fees) = (0_usize, 0_usize);
        let mut last = None;
        for RestoredFee { fee, waiting } in fees.clone() {
            identities = identities.saturating_add(1);
            if *fee.scope() != self.scope {
                return Err(ApplyError::ScopeMismatch);
            }
            if last.is_some_and(|last| last >= fee.id()) {
                return Err(ApplyError::BrokenState);
            }
            last = Some(fee.id());
            match waiting {
                Some(waiting) => {
                    waiting_fees = waiting_fees.saturating_add(1);
                    if waiting.deadline < waiting.admitted_at {
                        return Err(ApplyError::BrokenState);
                    }
                }
                None => {
                    if !fee_totals
                        .clone()
                        .into_iter()
                        .any(|total| total.currency() == fee.amount().currency())
                    {
                        return Err(ApplyError::BrokenState);
                    }
                }
            }
        }
        let mut last = None;
        for movement in movements.clone() {
            identities = identities.saturating_add(1);
            if *movement.scope() != self.scope {
                return Err(ApplyError::ScopeMismatch);
            }
            if last.is_some_and(|last| last >= movement.id())
                || !movement_totals
                    .clone()
                    .into_iter()
                    .any(|total| total.currency() == movement.amount().currency())
            {
                return Err(ApplyError::BrokenState);
            }
            last = Some(movement.id());
        }
        let totalled = |currency: Currency| {
            movement_totals
                .clone()
                .into_iter()
                .any(|total| total.currency() == currency)
        };
        let mut last = None;
        for conversion in conversions.clone() {
            identities = identities.saturating_add(1);
            if *conversion.scope() != self.scope {
                return Err(ApplyError::ScopeMismatch);
            }
            if last.is_some_and(|last| last >= conversion.id())
                || movements
                    .clone()
                    .into_iter()
                    .any(|movement| movement.id() == conversion.id())
                || !totalled(conversion.sold().currency())
                || !totalled(conversion.bought().currency())
            {
                return Err(ApplyError::BrokenState);
            }
            last = Some(conversion.id());
        }
        for total in fee_totals.clone() {
            let mut applied = Decimal::ZERO;
            for RestoredFee { fee, waiting } in fees.clone() {
                if waiting.is_none() && fee.amount().currency() == total.currency() {
                    applied = exact_add(applied, fee.amount().amount())?;
                }
            }
            if applied != total.amount() {
                return Err(ApplyError::BrokenState);
            }
        }
        for total in movement_totals.clone() {
            if movements_total(movements, conversions, total.currency())? != total {
                return Err(ApplyError::BrokenState);
            }
        }
        if identities > self.limits.accounting_identities {
            return Err(ApplyError::CapacityReached(Capacity::AccountingIdentities));
        }
        if waiting_fees > self.limits.waiting_fees {
            return Err(ApplyError::CapacityReached(Capacity::WaitingFees));
        }
        Ok(())
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn limits(&self) -> Limits {
        self.limits
    }
    /// Every position, in instrument order.
    pub fn positions(&self) -> impl ExactSizeIterator<Item = (InstrumentId, &Position)> {
        self.positions
            .iter()
            .map(|(instrument, position)| (*instrument, position))
    }
    pub fn position(&self, instrument: &InstrumentId) -> Option<&Position> {
        let index = self.find(instrument).ok()?;
        self.positions.get(index).map(|(_, position)| position)
    }
    pub fn cash(&self) -> &[Balance] {
        &self.cash
    }
    /// Fees applied so far, one balance per currency; waiting fees are not in it. Together with
    /// the book's realized profit and cost basis and [`Book::movement_totals`], this closes the
    /// cash identity: `cash - opening cash = realized profit - signed open cost basis +
    /// adopted cost basis - applied fees + net movements`. The book keeps no figure for the
    /// adopted cost basis: that term is the cost basis of the lots the adoptions brought in,
    /// which a caller takes from the adoptions it delivered (each has its lots and prices), not
    /// from the book; it has no cash.
    pub fn applied_fees(&self) -> &[Balance] {
        &self.fee_totals
    }
    /// How many fees the book remembers; with [`Book::movement_count`] and
    /// [`Book::conversion_count`] it is bounded by [`Limits::accounting_identities`].
    pub fn fee_count(&self) -> usize {
        self.fees.len()
    }
    /// How many cash movements the book remembers.
    pub fn movement_count(&self) -> usize {
        self.movements.len()
    }
    /// An admitted cash movement.
    pub fn movement(&self, id: &MovementId) -> Option<&CashMovement> {
        let index = self.movements.binary_search_by(|held| held.id().cmp(id)).ok()?;
        self.movements.get(index)
    }
    /// How many conversions the book remembers.
    pub fn conversion_count(&self) -> usize {
        self.conversions.len()
    }
    /// An admitted conversion.
    pub fn conversion(&self, id: &MovementId) -> Option<&CashConversion> {
        let index = self.conversions.binary_search_by(|held| held.id().cmp(id)).ok()?;
        self.conversions.get(index)
    }
    /// Every admitted conversion, in movement-id order.
    pub fn conversions(&self) -> impl ExactSizeIterator<Item = &CashConversion> {
        self.conversions.iter()
    }
    /// Applied cash movements by category and what conversions added or took, one entry per
    /// currency that has had either.
    pub fn movement_totals(&self) -> &[MovementTotals] {
        &self.movement_totals
    }
    /// An admitted fee and where it stands.
    pub fn fee(&self, id: &FeeId) -> Option<(&ExecutionFee, FeeStatus)> {
        let index = self.fees.binary_search_by(|held| held.id().cmp(id)).ok()?;
        let fee = self.fees.get(index)?;
        let status = match self.waiting.iter().find(|w| w.fee == *id) {
            None => FeeStatus::Applied,
            Some(w) if w.overdue => FeeStatus::Overdue,
            Some(_) => FeeStatus::Waiting,
        };
        Some((fee, status))
    }
    /// Fees waiting for their execution, overdue ones included, in fee-id order.
    pub fn waiting_fees(&self) -> impl Iterator<Item = WaitingFee<'_>> {
        self.waiting.iter().filter_map(|w| {
            let fee = self.fee_record(&w.fee)?;
            Some(WaitingFee {
                fee,
                admitted_at: w.admitted_at,
                deadline: w.deadline,
                status: if w.overdue {
                    FeeStatus::Overdue
                } else {
                    FeeStatus::Waiting
                },
            })
        })
    }
    /// The fees waiting for `execution`, in fee-id order: the ones booking it applies.
    pub fn waiting_for<'a>(&'a self, execution: &'a ExecutionId) -> impl Iterator<Item = &'a ExecutionFee> {
        self.waiting
            .iter()
            .filter(move |w| w.execution == *execution)
            .filter_map(|w| self.fee_record(&w.fee))
    }
    /// The exact sum of the waiting fees in `currency`, overdue ones included. Risk deducts it
    /// from available cash; it is not a posting, and is gone once the fees are applied.
    pub fn waiting_amount(&self, currency: Currency) -> Result<Balance, ApplyError> {
        let mut total = Decimal::ZERO;
        for fee in self.waiting_fees().map(|w| w.fee.amount()) {
            if fee.currency().code() == currency.code() {
                fee.check_currency(currency)?;
                total = exact_add(total, fee.amount())?;
            }
        }
        Ok(Balance::new(total, currency))
    }
    /// Every admitted fee in fee-id order, as [`Book::restore`] takes them.
    pub fn saved_fees(&self) -> impl Iterator<Item = RestoredFee> + '_ {
        self.fees.iter().map(|fee| RestoredFee {
            fee: *fee,
            waiting: self
                .waiting
                .iter()
                .find(|w| w.fee == fee.id())
                .map(|w| RestoredWaiting {
                    admitted_at: w.admitted_at,
                    deadline: w.deadline,
                    overdue: w.overdue,
                }),
        })
    }
    /// Every admitted cash movement, in movement-id order.
    pub fn movements(&self) -> impl ExactSizeIterator<Item = &CashMovement> {
        self.movements.iter()
    }
    /// `realized profit - applied fees + interest + dividends - charges` in `currency`, exact.
    /// Deposits and withdrawals are capital and a conversion changes which cash is held: none of
    /// them is income. A waiting fee is not yet applied.
    pub fn net_income(&self, currency: Currency) -> Result<Balance, ApplyError> {
        let mut total = Decimal::ZERO;
        for (_, position) in &self.positions {
            let realized = position.realized_profit();
            if realized.currency().code() == currency.code() {
                realized.check_currency(currency)?;
                total = exact_add(total, realized.amount())?;
            }
        }
        for fees in &self.fee_totals {
            if fees.currency().code() == currency.code() {
                fees.check_currency(currency)?;
                total = exact_add(total, -fees.amount())?;
            }
        }
        for moved in &self.movement_totals {
            if moved.currency().code() == currency.code() {
                for term in [moved.interest(), moved.dividends(), -moved.charges()] {
                    total = exact_add(total, term)?;
                }
            }
        }
        Ok(Balance::new(total, currency))
    }
    /// The earliest deadline of a fee that is waiting and not yet overdue.
    pub fn next_fee_deadline(&self) -> Option<Timestamp> {
        self.waiting
            .iter()
            .filter(|w| !w.overdue)
            .map(|w| w.deadline)
            .min()
    }

    fn fee_record(&self, id: &FeeId) -> Option<&ExecutionFee> {
        let index = self.fees.binary_search_by(|held| held.id().cmp(id)).ok()?;
        self.fees.get(index)
    }

    /// Admit `fee` at `now`. A fee already admitted is a [`FeeDisposition::Duplicate`] when
    /// identical and an [`ApplyError::AccountingConflict`] otherwise, whatever the execution
    /// ledger still holds. A new fee whose execution `association` confirms is applied at
    /// once; without one it waits, and is overdue `grace` after `now`. Nothing changes on an
    /// error.
    pub fn admit_fee(
        &mut self,
        fee: ExecutionFee,
        now: Timestamp,
        grace: Duration,
        association: Option<&ExecutionConfirmation>,
    ) -> Result<FeeDisposition, ApplyError> {
        if *fee.scope() != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        let slot = match self.fees.binary_search_by(|held| held.id().cmp(&fee.id())) {
            Ok(index) => {
                return if self.fees.get(index) == Some(&fee) {
                    Ok(FeeDisposition::Duplicate)
                } else {
                    Err(ApplyError::AccountingConflict)
                };
            }
            Err(slot) => slot,
        };
        if fee.effective_at() > now {
            return Err(ApplyError::NotEffective);
        }
        if let Some(confirmation) = association
            && (*confirmation.scope() != self.scope || confirmation.execution() != fee.execution())
        {
            return Err(ApplyError::AssociationMismatch);
        }
        self.check_identity_room()?;
        if association.is_some() {
            self.reload_stage();
            self.post_fee(&fee)?;
            self.commit_stage(None);
            self.fees.insert(slot, fee);
            return Ok(FeeDisposition::Applied);
        }
        if self.waiting.len() >= self.limits.waiting_fees {
            return Err(ApplyError::CapacityReached(Capacity::WaitingFees));
        }
        let deadline = now.plus(grace);
        if deadline.since(now) != grace {
            return Err(MoneyError::Overflow.into());
        }
        let entry = Waiting {
            fee: fee.id(),
            execution: fee.execution(),
            admitted_at: now,
            deadline,
            overdue: false,
        };
        let at = self
            .waiting
            .binary_search_by(|w| w.fee.cmp(&entry.fee))
            .unwrap_or_else(|at| at);
        self.fees.insert(slot, fee);
        self.waiting.insert(at, entry);
        Ok(FeeDisposition::Waiting { deadline })
    }

    /// Apply every fee waiting for the confirmed execution, in fee-id order, through the same
    /// cash path a fill uses, and return how many. All or none: on an error nothing changes.
    /// Booking the execution does this already; call it for an execution booked earlier whose
    /// retained evidence confirms it.
    pub fn confirm_execution(&mut self, confirmation: &ExecutionConfirmation) -> Result<usize, ApplyError> {
        if *confirmation.scope() != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        self.reload_stage();
        let applied = self.post_waiting_for(&confirmation.execution())?;
        self.commit_stage(Some(&confirmation.execution()));
        Ok(applied)
    }

    /// Mark every waiting fee whose deadline is `now` or earlier overdue, once, and call
    /// `overdue` for each in deadline then fee-id order. The fees stay deducted and waiting
    /// for their execution.
    pub fn expire_fees(&mut self, now: Timestamp, mut overdue: impl FnMut(&ExecutionFee)) {
        while let Some(index) = self
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.overdue && w.deadline <= now)
            .min_by_key(|(_, w)| (w.deadline, w.fee))
            .map(|(index, _)| index)
        {
            let Some(entry) = self.waiting.get_mut(index) else {
                break;
            };
            entry.overdue = true;
            let id = entry.fee;
            if let Some(fee) = self.fee_record(&id) {
                overdue(fee);
            }
        }
    }

    /// Admit `movement` at `now` and apply it to cash and its category total, atomically. One
    /// already admitted is a [`MovementDisposition::Duplicate`] when identical and an
    /// [`ApplyError::AccountingConflict`] otherwise, so a deposit cannot become a withdrawal
    /// under the same id, nor a conversion a movement. Nothing changes on an error. Cash may go
    /// negative.
    pub fn admit_movement(
        &mut self,
        movement: CashMovement,
        now: Timestamp,
    ) -> Result<MovementDisposition, ApplyError> {
        if *movement.scope() != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        let slot = match self
            .movements
            .binary_search_by(|held| held.id().cmp(&movement.id()))
        {
            Ok(index) => {
                return if self.movements.get(index) == Some(&movement) {
                    Ok(MovementDisposition::Duplicate)
                } else {
                    Err(ApplyError::AccountingConflict)
                };
            }
            Err(slot) => slot,
        };
        if self.conversion(&movement.id()).is_some() {
            return Err(ApplyError::AccountingConflict);
        }
        if movement.effective_at() > now {
            return Err(ApplyError::NotEffective);
        }
        self.check_identity_room()?;
        self.reload_stage();
        self.stage_moved(movement.amount(), |totals| totals.add(&movement))?;
        self.commit_stage(None);
        std::mem::swap(&mut self.movement_totals, &mut self.stage_movements);
        self.movements.insert(slot, movement);
        Ok(MovementDisposition::Applied)
    }

    /// Admit `conversion` at `now` and apply both its legs to cash and the conversion totals, or
    /// neither. Both currencies must be ones the book holds a cash balance of, else
    /// [`ApplyError::CurrencyNotHeld`]. One already admitted is a
    /// [`MovementDisposition::Duplicate`] when identical and an [`ApplyError::AccountingConflict`]
    /// otherwise, a movement's id included. Nothing changes on an error. Cash may go negative.
    pub fn admit_conversion(
        &mut self,
        conversion: CashConversion,
        now: Timestamp,
    ) -> Result<MovementDisposition, ApplyError> {
        if *conversion.scope() != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        let slot = match self
            .conversions
            .binary_search_by(|held| held.id().cmp(&conversion.id()))
        {
            Ok(index) => {
                return if self.conversions.get(index) == Some(&conversion) {
                    Ok(MovementDisposition::Duplicate)
                } else {
                    Err(ApplyError::AccountingConflict)
                };
            }
            Err(slot) => slot,
        };
        if self.movement(&conversion.id()).is_some() {
            return Err(ApplyError::AccountingConflict);
        }
        if conversion.effective_at() > now {
            return Err(ApplyError::NotEffective);
        }
        let legs = [conversion.sold(), conversion.bought()];
        if legs
            .iter()
            .any(|leg| !self.cash.iter().any(|held| held.currency() == leg.currency()))
        {
            return Err(ApplyError::CurrencyNotHeld);
        }
        self.check_identity_room()?;
        self.reload_stage();
        for leg in legs {
            self.stage_moved(leg, |totals| totals.add_conversion(leg.amount()))?;
        }
        self.commit_stage(None);
        std::mem::swap(&mut self.movement_totals, &mut self.stage_movements);
        self.conversions.insert(slot, conversion);
        Ok(MovementDisposition::Applied)
    }

    /// Post `change` to the staged cash, and record it with `add` in the staged totals of its
    /// currency.
    fn stage_moved(
        &mut self,
        change: Balance,
        add: impl FnOnce(&mut MovementTotals) -> Result<(), ApplyError>,
    ) -> Result<(), ApplyError> {
        let currency = change.currency();
        post(
            &mut self.stage_cash,
            self.limits.currencies,
            currency,
            change.amount(),
        )?;
        let index = match self
            .stage_movements
            .iter()
            .position(|t| t.currency().code() == currency.code())
        {
            Some(index) => index,
            None => {
                if self.stage_movements.len() >= self.limits.currencies {
                    return Err(ApplyError::CapacityReached(Capacity::Currencies));
                }
                let index = self.stage_movements.len();
                self.stage_movements.push(MovementTotals::empty(currency));
                index
            }
        };
        let totals = self
            .stage_movements
            .get_mut(index)
            .ok_or(ApplyError::BrokenState)?;
        if totals.currency() != currency {
            return Err(MoneyError::CurrencyMismatch {
                left: totals.currency(),
                right: currency,
            }
            .into());
        }
        add(totals)
    }

    /// The adoptions applied, in evidence-id order.
    pub fn adoptions(&self) -> &[AdoptionRecord] {
        &self.adoptions
    }

    /// Take the lots a book already holds, outside its fill history, as the position of
    /// `adoption.instrument`, whose rules are `spec`. It changes the position and its lots only:
    /// no cash balance, no realized profit and no cost basis other than the lots'. A cash balance
    /// of the instrument's settlement currency is made if the book has none, with zero in it.
    ///
    /// Every quantity is on `spec`'s lot grid and not zero, and the lots are all long or all
    /// short. An instrument held in more lots than one adoption carries is adopted by several, each
    /// appending its lots after those already adopted, oldest first; all have one sign and one
    /// owner, and together at most [`Limits::lots_per_position`] lots. A book refuses an adoption
    /// ([`ApplyError::PositionHeld`]) for an instrument whose position was not made by adoptions
    /// alone, a position opened and closed again included. Otherwise nothing changes. Unit costs
    /// are checked against nothing but being prices. The same adoption again, while the position
    /// still holds its lots where they were put, is a [`AdoptionDisposition::Duplicate`]; the same
    /// evidence with other contents is an [`ApplyError::AccountingConflict`]. A wrong adoption is
    /// not corrected here: it takes a new book. Whether this is the opening of the account is for
    /// the caller to decide.
    pub fn adopt(
        &mut self,
        adoption: &Adoption,
        spec: &InstrumentSpec,
    ) -> Result<AdoptionDisposition, ApplyError> {
        if *adoption.scope() != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        let found = self.find(&adoption.instrument());
        let slot = match self
            .adoptions
            .binary_search_by(|held| held.evidence.cmp(&adoption.evidence()))
        {
            Ok(index) => {
                let same = self.adoptions.get(index).is_some_and(|record| {
                    record.instrument == adoption.instrument()
                        && record.owner == adoption.owner()
                        && record.count == adoption.lots().len()
                        && found
                            .ok()
                            .and_then(|i| self.positions.get(i))
                            .is_some_and(|(_, position)| position.holds(record.first, adoption.lots()))
                });
                return if same {
                    Ok(AdoptionDisposition::Duplicate)
                } else {
                    Err(ApplyError::AccountingConflict)
                };
            }
            Err(slot) => slot,
        };
        let currency = spec.settlement();
        let sign_negative = adoption
            .lots()
            .first()
            .map(|lot| lot.quantity.is_sign_negative())
            .ok_or(ApplyError::InvalidAdoption)?;
        let mut quantity = Decimal::ZERO;
        for lot in adoption.lots() {
            if lot.quantity.is_zero()
                || lot.quantity.is_sign_negative() != sign_negative
                || spec.quantity(lot.quantity.abs()).is_err()
            {
                return Err(ApplyError::InvalidAdoption);
            }
            quantity = exact_add(quantity, lot.quantity)?;
        }
        // A position that exists must be made by earlier adoptions of the instrument alone: its
        // lots are exactly theirs, and no fill has been booked on it.
        let before = match found {
            Ok(index) => {
                let (_, position) = self.positions.get(index).ok_or(ApplyError::BrokenState)?;
                let mut own = self
                    .adoptions
                    .iter()
                    .filter(|record| record.instrument == adoption.instrument());
                let owner = own.clone().next().map(|record| record.owner);
                let adopted: usize = own.clone().map(|record| record.count).sum();
                if own.next().is_none() || adopted != position.open_lots() || position.filled() {
                    return Err(ApplyError::PositionHeld);
                }
                if owner != Some(adoption.owner()) || position.quantity().is_sign_negative() != sign_negative
                {
                    return Err(ApplyError::InvalidAdoption);
                }
                position.cost_basis().check_currency(currency)?;
                Some((position.quantity(), position.cost_basis().amount, adopted))
            }
            Err(_) => None,
        };
        let held = adoption
            .lots()
            .iter()
            .map(|lot| (lot.quantity.abs(), lot.cost, None));
        let (first, total, basis) = match before {
            Some((have, basis, count)) => {
                if count.saturating_add(adoption.lots().len()) > self.limits.lots_per_position {
                    return Err(ApplyError::CapacityReached(Capacity::Lots));
                }
                let added = Position::basis_of(quantity, held.clone(), self.limits.lots_per_position)?;
                (count, exact_add(have, quantity)?, exact_add(basis, added)?)
            }
            None => (
                0,
                quantity,
                Position::basis_of(quantity, held.clone(), self.limits.lots_per_position)?,
            ),
        };
        if self.adoptions.len()
            >= self
                .limits
                .positions
                .saturating_mul(self.limits.lots_per_position)
        {
            return Err(ApplyError::CapacityReached(Capacity::Lots));
        }
        // Every check but the last two comes first; the position is made once they pass.
        self.reload_stage();
        post(
            &mut self.stage_cash,
            self.limits.currencies,
            currency,
            Decimal::ZERO,
        )?;
        let index = match found {
            Ok(index) => index,
            Err(index) => {
                let lots = self
                    .spare
                    .pop()
                    .ok_or(ApplyError::CapacityReached(Capacity::Positions))?;
                self.positions
                    .insert(index, (adoption.instrument(), Position::flat(currency, lots)));
                index
            }
        };
        if let Some((_, position)) = self.positions.get_mut(index) {
            position.append(total, Balance::new(basis, currency), held);
        }
        self.commit_stage(None);
        self.adoptions.insert(
            slot,
            AdoptionRecord {
                evidence: adoption.evidence(),
                instrument: adoption.instrument(),
                owner: adoption.owner(),
                first,
                count: adoption.lots().len(),
            },
        );
        Ok(AdoptionDisposition::Applied)
    }

    /// Fees, movements and conversions share one bounded identity table.
    fn check_identity_room(&self) -> Result<(), ApplyError> {
        let held = self
            .fees
            .len()
            .saturating_add(self.movements.len())
            .saturating_add(self.conversions.len());
        if held >= self.limits.accounting_identities {
            return Err(ApplyError::CapacityReached(Capacity::AccountingIdentities));
        }
        Ok(())
    }

    fn reload_stage(&mut self) {
        self.stage_cash.clear();
        self.stage_cash.extend_from_slice(&self.cash);
        self.stage_fees.clear();
        self.stage_fees.extend_from_slice(&self.fee_totals);
        self.stage_movements.clear();
        self.stage_movements.extend_from_slice(&self.movement_totals);
    }

    /// Debit `fee` in the staged cash and add it to the staged fee total.
    fn post_fee(&mut self, fee: &ExecutionFee) -> Result<(), ApplyError> {
        let amount = fee.amount();
        let limit = self.limits.currencies;
        post(&mut self.stage_cash, limit, amount.currency(), -amount.amount())?;
        post(&mut self.stage_fees, limit, amount.currency(), amount.amount())
    }

    /// Stage every waiting fee for `execution`, in fee-id order. Returns how many.
    fn post_waiting_for(&mut self, execution: &ExecutionId) -> Result<usize, ApplyError> {
        let limit = self.limits.currencies;
        let mut applied = 0_usize;
        for entry in self.waiting.iter().filter(|w| w.execution == *execution) {
            let index = self
                .fees
                .binary_search_by(|held| held.id().cmp(&entry.fee))
                .map_err(|_| ApplyError::BrokenState)?;
            let amount = self.fees.get(index).ok_or(ApplyError::BrokenState)?.amount();
            post(&mut self.stage_cash, limit, amount.currency(), -amount.amount())?;
            post(&mut self.stage_fees, limit, amount.currency(), amount.amount())?;
            applied = applied.saturating_add(1);
        }
        Ok(applied)
    }

    /// Make the staged cash and fee totals the book's, and drop the waiting entries of
    /// `applied`. Cannot fail: every check came before it.
    fn commit_stage(&mut self, applied: Option<&ExecutionId>) {
        std::mem::swap(&mut self.cash, &mut self.stage_cash);
        std::mem::swap(&mut self.fee_totals, &mut self.stage_fees);
        if let Some(execution) = applied {
            self.waiting.retain(|w| w.execution != *execution);
        }
    }

    /// Where `instrument` is, or where it would be inserted.
    fn find(&self, instrument: &InstrumentId) -> Result<usize, usize> {
        self.positions.binary_search_by(|(held, _)| held.cmp(instrument))
    }
}

/// What the movements and conversions of `currency` add up to.
fn movements_total<M, V>(
    movements: &M,
    conversions: &V,
    currency: Currency,
) -> Result<MovementTotals, ApplyError>
where
    M: IntoIterator<Item = CashMovement> + Clone,
    V: IntoIterator<Item = CashConversion> + Clone,
{
    let of_currency = || {
        movements
            .clone()
            .into_iter()
            .filter(move |movement| movement.amount().currency() == currency)
    };
    let mut totals = MovementTotals::empty(currency);
    for movement in of_currency().filter(|movement| movement.kind() != MovementKind::Interest) {
        totals.add(&movement)?;
    }
    let interest = || {
        of_currency()
            .filter(|movement| movement.kind() == MovementKind::Interest)
            .map(|movement| movement.amount().amount())
    };
    let legs = || {
        conversions
            .clone()
            .into_iter()
            .flat_map(|conversion| [conversion.sold(), conversion.bought()])
            .filter(move |leg| leg.currency() == currency)
            .map(Balance::amount)
    };
    totals.set_signed(signed_sum(interest)?, signed_sum(legs)?);
    Ok(totals)
}

/// The sum of the terms `terms` yields, which have both signs. The order they were admitted in is not saved, so
/// they are taken from whichever side pulls the sum toward zero: a partial sum then leaves the
/// range of `Decimal` only if the total does.
fn signed_sum<I: Iterator<Item = Decimal>>(terms: impl Fn() -> I) -> Result<Decimal, ApplyError> {
    let mut credits = terms().filter(|term| !term.is_sign_negative());
    let mut debits = terms().filter(Decimal::is_sign_negative);
    let mut sum = Decimal::ZERO;
    loop {
        let next = if sum.is_sign_negative() {
            credits.next().or_else(|| debits.next())
        } else {
            debits.next().or_else(|| credits.next())
        };
        let Some(term) = next else {
            return Ok(sum);
        };
        sum = exact_add(sum, term)?;
    }
}

impl Clone for Book {
    /// Reserves the full limits again; like other clones it aborts if memory runs out. To
    /// reuse a book's storage, call [`Book::copy_from`].
    fn clone(&self) -> Self {
        let mut spare = Vec::with_capacity(self.limits.positions);
        spare.resize_with(self.limits.positions, || {
            VecDeque::with_capacity(self.limits.lots_per_position)
        });
        let mut book = Self {
            scope: self.scope,
            limits: self.limits,
            positions: Vec::with_capacity(self.limits.positions),
            spare,
            cash: Vec::with_capacity(self.limits.currencies),
            fee_totals: Vec::with_capacity(self.limits.currencies),
            fees: Vec::with_capacity(self.limits.accounting_identities),
            movements: Vec::with_capacity(self.limits.accounting_identities),
            conversions: Vec::with_capacity(self.limits.accounting_identities),
            movement_totals: Vec::with_capacity(self.limits.currencies),
            waiting: Vec::with_capacity(self.limits.waiting_fees),
            adoptions: Vec::with_capacity(
                self.limits
                    .positions
                    .saturating_mul(self.limits.lots_per_position),
            ),
            stage_cash: Vec::with_capacity(self.limits.currencies),
            stage_fees: Vec::with_capacity(self.limits.currencies),
            stage_movements: Vec::with_capacity(self.limits.currencies),
        };
        book.copy_from(self);
        book
    }
}

/// Books are equal when their scope, limits and accounting state are.
impl PartialEq for Book {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.limits == other.limits
            && self.positions == other.positions
            && self.cash == other.cash
            && self.fee_totals == other.fee_totals
            && self.fees == other.fees
            && self.movements == other.movements
            && self.conversions == other.conversions
            && self.movement_totals == other.movement_totals
            && self.waiting == other.waiting
            && self.adoptions == other.adoptions
    }
}

impl Eq for Book {}

/// Every actual fill counts, including partial, late and overfills. Order quantity limits
/// belong to `orders`, not accounting.
impl FillBook for Book {
    type Error = ApplyError;

    /// All arithmetic, currency and capacity checks come before the first write, so a refusal
    /// changes nothing.
    fn book(&mut self, booking: Booking<'_>) -> Result<(), ApplyError> {
        let execution = booking.execution();
        if execution.scope != self.scope {
            return Err(ApplyError::ScopeMismatch);
        }
        let amount = notional(execution.fill.price, execution.fill.quantity).to_decimal()?;
        let delta = match execution.side {
            OrderSide::Buy => -amount,
            OrderSide::Sell => amount,
        };
        // Fill and waiting fees post to one staged copy, so they stand or fall together.
        self.reload_stage();
        post(
            &mut self.stage_cash,
            self.limits.currencies,
            execution.currency,
            delta,
        )?;
        self.post_waiting_for(&execution.fill.execution_id)?;
        let found = self.find(&execution.instrument);
        // `VecDeque::new` does not allocate: this stands in for a position not yet opened.
        let flat = Position::flat(execution.currency, VecDeque::new());
        let held = found.ok().and_then(|i| self.positions.get(i));
        let change = held.map_or(&flat, |(_, position)| position).plan(execution)?;
        if change.lots > self.limits.lots_per_position {
            return Err(ApplyError::CapacityReached(Capacity::Lots));
        }
        // Taking the spare is the last check and the first write.
        let index = match found {
            Ok(index) => index,
            Err(index) => {
                let lots = self
                    .spare
                    .pop()
                    .ok_or(ApplyError::CapacityReached(Capacity::Positions))?;
                let position = Position::flat(execution.currency, lots);
                self.positions.insert(index, (execution.instrument, position));
                index
            }
        };
        if let Some((_, position)) = self.positions.get_mut(index) {
            position.commit(change);
        }
        self.commit_stage(Some(&execution.fill.execution_id));
        Ok(())
    }
}
