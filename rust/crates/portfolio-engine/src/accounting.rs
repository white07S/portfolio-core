//! Fees and cash movements: admission through the book, the fee grace timer and the accounting
//! facts. Every balance is the book's; nothing is calculated a second time.

use std::time::Duration;

use clock::Timestamp;
use ids::{EvidenceId, ExecutionId, FeeId, MovementId};
use market_data::SourceTag;
use money::Currency;
use orders::{ExecutionLedger, Scope};
use portfolio::{
    ApplyError, Balance, Book, CashMovement, ExecutionConfirmation, ExecutionFee, FeeDisposition, FeeStatus,
    MovementDisposition, MovementKind, MovementTotals,
};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::fill::Output;
use crate::state::{Held, PortfolioState};

/// A fee or cash movement that arrived on a port. Its values are checked by the constructors
/// of [`ExecutionFee`] and [`CashMovement`]; whether its source may report it is checked here,
/// against `portfolio.books[].accounting_sources`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountingInput {
    Fee(ExecutionFee),
    Movement(CashMovement),
}

impl AccountingInput {
    #[must_use]
    pub fn scope(&self) -> &Scope {
        match self {
            Self::Fee(fee) => fee.scope(),
            Self::Movement(movement) => movement.scope(),
        }
    }

    #[must_use]
    pub fn id(&self) -> AccountingId {
        match self {
            Self::Fee(fee) => AccountingId::Fee(fee.id()),
            Self::Movement(movement) => AccountingId::Movement(movement.id()),
        }
    }

    #[must_use]
    pub fn evidence(&self) -> EvidenceId {
        match self {
            Self::Fee(fee) => fee.evidence(),
            Self::Movement(movement) => movement.evidence(),
        }
    }

    #[must_use]
    pub fn kind(&self) -> AccountingKind {
        match self {
            Self::Fee(_) => AccountingKind::Fee,
            Self::Movement(movement) => match movement.kind() {
                MovementKind::Deposit => AccountingKind::Deposit,
                MovementKind::Withdrawal => AccountingKind::Withdrawal,
                MovementKind::Interest => AccountingKind::Interest,
                MovementKind::Dividend => AccountingKind::Dividend,
                MovementKind::Charge => AccountingKind::Charge,
            },
        }
    }
}

/// What a source may be bound to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AccountingKind {
    Fee,
    Deposit,
    Withdrawal,
    Interest,
    Dividend,
    Charge,
}

impl AccountingKind {
    pub(crate) const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// A fee or movement id. The two are separate identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountingId {
    Fee(FeeId),
    Movement(MovementId),
}

/// Why an input changed nothing. A committed, ordinary outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountingRefusal {
    /// No book is configured for the input's venue and account.
    UnknownBook,
    /// The source is not bound to this book for this kind.
    EvidenceMissing,
    /// Dated after the turn's time. Submit it again once it is effective.
    NotEffective,
    /// The id is retained with other contents. The original stands; the account is halted.
    Conflict,
    /// The identical input was already admitted. No deadline restarts.
    Duplicate,
}

/// An input that changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub scope: Scope,
    pub id: AccountingId,
    pub evidence: EvidenceId,
    pub reason: AccountingRefusal,
}

/// Where a fee stands after a change. The totals are the book's, in the fee's currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeChange {
    pub scope: Scope,
    pub id: FeeId,
    /// The execution the fee is for; booked only when `status` is [`FeeStatus::Applied`].
    pub execution: ExecutionId,
    pub evidence: EvidenceId,
    pub amount: Balance,
    pub status: FeeStatus,
    /// Set while the fee waits for its execution.
    pub deadline: Option<Timestamp>,
    /// What this change posted to cash: minus the amount when applied, else zero.
    pub cash_delta: Decimal,
    pub cash: Decimal,
    /// [`Book::applied_fees`].
    pub applied_fees: Decimal,
    /// [`Book::waiting_amount`].
    pub waiting: Decimal,
    /// [`Book::net_income`].
    pub net_income: Decimal,
    pub revision: u64,
}

/// An applied cash movement. The totals are the book's, in the movement's currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovementChange {
    pub scope: Scope,
    pub id: MovementId,
    pub kind: MovementKind,
    pub evidence: EvidenceId,
    /// Signed: the change of cash.
    pub amount: Balance,
    pub cash: Decimal,
    pub totals: MovementTotals,
    pub net_income: Decimal,
    pub revision: u64,
}

/// Why an account has to be halted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alert {
    /// An id was reused with other contents.
    Conflict,
    /// The grace of a waiting fee passed with no booked execution.
    FeeOverdue,
}

/// Why an accounting turn failed. Discard the whole turn.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountingError<E: std::error::Error> {
    /// The book refused: it is full, the arithmetic failed or its state is broken.
    #[error(transparent)]
    Book(#[from] ApplyError),
    #[error("the book's revision cannot go higher")]
    RevisionExhausted,
    #[error("an accounting fact or request was refused: {0}")]
    Output(E),
}

/// Admit `input`, which arrived from `source`, at `now`. A fee is applied at once when
/// `ledger` has recorded its execution in the same scope, and waits for it otherwise.
pub fn accounting<O: Output>(
    state: &mut PortfolioState,
    input: &AccountingInput,
    source: SourceTag,
    now: Timestamp,
    ledger: &ExecutionLedger,
    out: &mut O,
) -> Result<(), AccountingError<O::Error>> {
    let refused = |reason| Refused {
        scope: *input.scope(),
        id: input.id(),
        evidence: input.evidence(),
        reason,
    };
    let grace = state.grace;
    let Some((index, held)) = state.find_held(input.scope()) else {
        return out
            .refused(refused(AccountingRefusal::UnknownBook))
            .map_err(AccountingError::Output);
    };
    if !held.reports(source, input.kind()) {
        return out
            .refused(refused(AccountingRefusal::EvidenceMissing))
            .map_err(AccountingError::Output);
    }
    // Checked before the book changes.
    let revision = held
        .revision
        .checked_add(1)
        .ok_or(AccountingError::RevisionExhausted)?;
    let before = held.book.next_fee_deadline();
    let admitted = match input {
        AccountingInput::Fee(fee) => {
            let confirmed = ExecutionConfirmation::from_ledger(ledger, fee.scope(), &fee.execution());
            held.book
                .admit_fee(*fee, now, grace, confirmed.as_ref())
                .map(|disposition| disposition != FeeDisposition::Duplicate)
        }
        AccountingInput::Movement(movement) => held
            .book
            .admit_movement(*movement, now)
            .map(|disposition| disposition != MovementDisposition::Duplicate),
    };
    let reason = match admitted {
        Ok(true) => None,
        Ok(false) => Some(AccountingRefusal::Duplicate),
        Err(ApplyError::NotEffective) => Some(AccountingRefusal::NotEffective),
        Err(ApplyError::AccountingConflict) => Some(AccountingRefusal::Conflict),
        Err(error) => return Err(error.into()),
    };
    if let Some(reason) = reason {
        out.refused(refused(reason)).map_err(AccountingError::Output)?;
        if reason == AccountingRefusal::Conflict {
            out.alert(*input.scope(), Alert::Conflict)
                .map_err(AccountingError::Output)?;
        }
        return Ok(());
    }
    held.revision = revision;
    match input {
        AccountingInput::Fee(fee) => {
            let change = fee_change(&held.book, fee.id(), true, revision)?;
            out.fee(change).map_err(AccountingError::Output)?;
        }
        AccountingInput::Movement(movement) => {
            let change = movement_change(&held.book, movement, revision)?;
            out.movement(change).map_err(AccountingError::Output)?;
        }
    }
    rearm(index, before, held.book.next_fee_deadline(), now, out).map_err(AccountingError::Output)
}

/// The grace timer of the book at `book`, the number [`Output::fee_timer`] named, fired at
/// `now`. Every fee whose deadline has passed becomes overdue, once, in deadline then fee-id
/// order, and the account is asked to halt. The fees stay deducted and waiting.
pub fn fee_timer<O: Output>(
    state: &mut PortfolioState,
    book: u32,
    now: Timestamp,
    out: &mut O,
) -> Result<(), AccountingError<O::Error>> {
    let (held, expired) = state
        .held_and_scratch(book)
        .ok_or(AccountingError::Book(ApplyError::BrokenState))?;
    expired.clear();
    // The scratch has room for every waiting fee.
    held.book.expire_fees(now, |fee| expired.push(fee.id()));
    if !expired.is_empty() {
        held.revision = held
            .revision
            .checked_add(1)
            .ok_or(AccountingError::RevisionExhausted)?;
    }
    for id in expired.iter() {
        let change = fee_change(&held.book, *id, false, held.revision)?;
        out.fee(change).map_err(AccountingError::Output)?;
    }
    if !expired.is_empty() {
        out.alert(*held.book.scope(), Alert::FeeOverdue)
            .map_err(AccountingError::Output)?;
    }
    expired.clear();
    // The firing consumed the timer.
    rearm(book, None, held.book.next_fee_deadline(), now, out).map_err(AccountingError::Output)
}

/// Move or cancel a book's timer when its earliest waiting deadline changed from `before`.
pub(crate) fn rearm<O: Output>(
    book: u32,
    before: Option<Timestamp>,
    after: Option<Timestamp>,
    now: Timestamp,
    out: &mut O,
) -> Result<(), O::Error> {
    if before == after {
        return Ok(());
    }
    // A deadline already reached still needs a firing, and a timer cannot be armed for it.
    let deadline = after.map(|deadline| deadline.max(now.plus(Duration::from_nanos(1))));
    out.fee_timer(book, deadline)
}

/// The fact of one retained fee; `posted` says whether this change posted it if it is applied.
pub(crate) fn fee_change(
    book: &Book,
    id: FeeId,
    posted: bool,
    revision: u64,
) -> Result<FeeChange, ApplyError> {
    let (fee, status) = book.fee(&id).ok_or(ApplyError::BrokenState)?;
    let amount = fee.amount();
    let currency = amount.currency();
    let deadline = book
        .waiting_fees()
        .find(|waiting| waiting.fee.id() == id)
        .map(|waiting| waiting.deadline);
    Ok(FeeChange {
        scope: *fee.scope(),
        id,
        execution: fee.execution(),
        evidence: fee.evidence(),
        amount,
        status,
        deadline,
        cash_delta: if posted && status == FeeStatus::Applied {
            -amount.amount()
        } else {
            Decimal::ZERO
        },
        cash: of(book.cash(), currency),
        applied_fees: of(book.applied_fees(), currency),
        waiting: book.waiting_amount(currency)?.amount(),
        net_income: book.net_income(currency)?.amount(),
        revision,
    })
}

fn movement_change(
    book: &Book,
    movement: &CashMovement,
    revision: u64,
) -> Result<MovementChange, ApplyError> {
    let amount = movement.amount();
    let currency = amount.currency();
    let totals = book
        .movement_totals()
        .iter()
        .find(|totals| totals.currency() == currency)
        .ok_or(ApplyError::BrokenState)?;
    Ok(MovementChange {
        scope: *movement.scope(),
        id: movement.id(),
        kind: movement.kind(),
        evidence: movement.evidence(),
        amount,
        cash: of(book.cash(), currency),
        totals: *totals,
        net_income: book.net_income(currency)?.amount(),
        revision,
    })
}

/// The balance of `currency`, zero when the book has none.
fn of(balances: &[Balance], currency: Currency) -> Decimal {
    balances
        .iter()
        .find(|balance| balance.currency() == currency)
        .map_or(Decimal::ZERO, |balance| balance.amount())
}

impl Held {
    fn reports(&self, source: SourceTag, kind: AccountingKind) -> bool {
        self.sources
            .iter()
            .any(|(bound, kinds)| *bound == source && kinds & kind.bit() != 0)
    }
}
