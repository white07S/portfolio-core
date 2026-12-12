//! Fees, cash movements and conversions: admission through the book, the fee grace timer and the accounting
//! facts. Every balance is the book's; nothing is calculated a second time.

use std::time::Duration;

use clock::Timestamp;
use ids::{ClientOrderId, EvidenceId, ExecutionId, FeeId, InstrumentId, MovementId, StrategyTag};
use instruments::InstrumentSpec;
use market_data::SourceTag;
use money::Currency;
use orders::{ExecutionLedger, Scope};
use portfolio::{
    Adoption, AdoptionDisposition, ApplyError, Balance, Book, CashConversion, CashMovement, ConversionChange,
    ConversionLeg, ExecutionConfirmation, ExecutionFee, FeeChange, FeeDisposition, FeeStatus, MovementChange,
    MovementDisposition, MovementKind,
};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::fill::Output;
use crate::report::{Classification, ReportFault};
use crate::state::{Held, PortfolioState};

/// A fee, a cash movement, a conversion, an adoption or an execution confirmation that arrived on
/// a port. The values of a fee, a movement and a conversion are checked by the constructors of
/// [`ExecutionFee`], [`CashMovement`] and [`CashConversion`], those of an adoption by [`Book::adopt`]; whether the source may report the input is checked here, against
/// `portfolio.books[].accounting_sources`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountingInput {
    Fee(ExecutionFee),
    Movement(CashMovement),
    /// Cash of one currency turned into cash of another. See [`CashConversion`].
    Conversion(CashConversion),
    Confirmation(Confirmation),
    /// Evidence about an execution a report lists and the ledger does not know.
    Classification(Classification),
    /// The positions an account already holds in one instrument, taken at the opening of a
    /// stream. See [`Adoption`] and [`AdoptionTerms`].
    Adoption(Adoption),
}

/// Retained evidence that an execution was booked earlier, for fees that arrive after the
/// execution ledger dropped it. It books no fill: it applies the fees waiting for the
/// execution, as [`Book::confirm_execution`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirmation {
    pub scope: Scope,
    pub execution: ExecutionId,
    pub order: ClientOrderId,
    /// The record that shows the execution was booked.
    pub evidence: EvidenceId,
}

impl AccountingInput {
    #[must_use]
    pub fn scope(&self) -> &Scope {
        match self {
            Self::Fee(fee) => fee.scope(),
            Self::Movement(movement) => movement.scope(),
            Self::Conversion(conversion) => conversion.scope(),
            Self::Confirmation(confirmation) => &confirmation.scope,
            Self::Classification(classification) => &classification.scope,
            Self::Adoption(adoption) => adoption.scope(),
        }
    }

    #[must_use]
    pub fn id(&self) -> AccountingId {
        match self {
            Self::Fee(fee) => AccountingId::Fee(fee.id()),
            Self::Movement(movement) => AccountingId::Movement(movement.id()),
            Self::Conversion(conversion) => AccountingId::Movement(conversion.id()),
            Self::Confirmation(confirmation) => AccountingId::Confirmation(confirmation.execution),
            Self::Classification(classification) => AccountingId::Classification(classification.execution),
            Self::Adoption(adoption) => AccountingId::Adoption(adoption.evidence()),
        }
    }

    #[must_use]
    pub fn evidence(&self) -> EvidenceId {
        match self {
            Self::Fee(fee) => fee.evidence(),
            Self::Movement(movement) => movement.evidence(),
            Self::Conversion(conversion) => conversion.evidence(),
            Self::Confirmation(confirmation) => confirmation.evidence,
            Self::Classification(classification) => classification.evidence,
            Self::Adoption(adoption) => adoption.evidence(),
        }
    }

    #[must_use]
    pub fn kind(&self) -> AccountingKind {
        match self {
            Self::Fee(_) => AccountingKind::Fee,
            Self::Conversion(_) => AccountingKind::Conversion,
            Self::Confirmation(_) => AccountingKind::Confirmation,
            Self::Classification(_) => AccountingKind::ForeignEvidence,
            Self::Adoption(_) => AccountingKind::Adoption,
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
    Confirmation,
    ForeignEvidence,
    Adoption,
    Conversion,
}

impl AccountingKind {
    pub(crate) const fn bit(self) -> u16 {
        1 << self as u16
    }
}

/// A fee or movement id, which are separate identities, or the execution a confirmation names. A
/// conversion's id is a movement id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountingId {
    Fee(FeeId),
    Movement(MovementId),
    Confirmation(ExecutionId),
    Classification(ExecutionId),
    /// The record that shows an adoption's holding.
    Adoption(EvidenceId),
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
    /// A confirmation of an execution no fee is waiting for. It is not remembered.
    NothingWaiting,
    /// An adoption after the start-up hold was released in this stream. Only the opening takes one.
    OutsideOpening,
    /// An adoption of an instrument the book's set does not have.
    UnknownInstrument,
    /// An adoption names an owner that is not a strategy registered for the account and
    /// instrument.
    UnknownOwner,
    /// An adoption whose lots are none, zero, of both signs or off the lot grid.
    InvalidAdoption,
    /// An adoption of an instrument whose position adoptions alone did not make: a fill was
    /// booked on it. An adoption of another sign or owner than the earlier ones is
    /// [`Self::InvalidAdoption`].
    PositionHeld,
    /// A conversion of a currency the book holds no cash balance of.
    CurrencyNotHeld,
}

/// What an adoption needs besides the input and the book, which only the composition knows. The
/// default has no instrument and is not the opening: it refuses any adoption.
#[derive(Debug, Clone, Copy, Default)]
pub struct AdoptionTerms<'a> {
    /// The stream is in its opening: its start-up hold has never been released.
    pub opening: bool,
    /// The rules of the adopted instrument, `None` when the book's set does not have it.
    pub spec: Option<&'a InstrumentSpec>,
    /// A named owner is a strategy registered for the account and the instrument. Ignored when
    /// the adoption names none.
    pub owner_registered: bool,
}

/// What an accepted adoption left in the book, bounded: not the lots, which the book keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptionChange {
    pub scope: Scope,
    pub instrument: InstrumentId,
    pub evidence: EvidenceId,
    pub owner: Option<StrategyTag>,
    /// The signed quantity this adoption added to the position.
    pub added: Decimal,
    /// The signed position after the adoption.
    pub quantity: Decimal,
    /// Its open lots.
    pub lots: usize,
    pub cost_basis: Balance,
    /// The book's revision.
    pub revision: u64,
}

/// An input that changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub scope: Scope,
    pub id: AccountingId,
    pub evidence: EvidenceId,
    pub reason: AccountingRefusal,
}

/// Why an account has to be halted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alert {
    /// An id was reused with other contents.
    Conflict,
    /// The grace of a waiting fee passed with no booked execution.
    FeeOverdue,
    /// A report did not agree with the book, was defective, or the last agreement expired.
    Report(ReportFault),
}

/// Why an accounting turn failed. Discard the whole turn.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountingError<E: std::error::Error> {
    /// The book refused: it is full, the arithmetic failed or its state is broken.
    #[error(transparent)]
    Book(#[from] ApplyError),
    #[error("the book's revision cannot go higher")]
    RevisionExhausted,
    #[error("no room is left for foreign evidence")]
    EvidenceFull,
    #[error("an accounting fact or request was refused: {0}")]
    Output(E),
}

/// Admit `input`, which arrived from `source`, at `now`. A fee is applied at once when
/// `ledger` has recorded its execution in the same scope, and waits for it otherwise. A
/// confirmation applies the fees waiting for its execution, in fee-id order. An adoption takes
/// the positions the account already holds, and only in the opening of the stream: see
/// [`AdoptionTerms`] and [`Book::adopt`].
pub fn accounting<O: Output>(
    state: &mut PortfolioState,
    input: &AccountingInput,
    source: SourceTag,
    now: Timestamp,
    ledger: &ExecutionLedger,
    adoption: AdoptionTerms<'_>,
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
    if let AccountingInput::Classification(classification) = input {
        return classify(held, classification, refused, out);
    }
    if let AccountingInput::Adoption(adopted) = input {
        return adopt(held, adopted, adoption, refused, out);
    }
    // Checked before the book changes.
    let revision = held
        .revision
        .checked_add(1)
        .ok_or(AccountingError::RevisionExhausted)?;
    let before = held.book.next_fee_deadline();
    let mut order = None;
    let admitted = match input {
        // Returned above.
        AccountingInput::Classification(_) | AccountingInput::Adoption(_) => return Ok(()),
        AccountingInput::Confirmation(confirmation) => {
            let applied = confirm(state, index, confirmation, revision)?;
            if applied == 0 {
                return out
                    .refused(refused(AccountingRefusal::NothingWaiting))
                    .map_err(AccountingError::Output);
            }
            return publish_confirmed(state, index, confirmation.order, before, now, out);
        }
        AccountingInput::Fee(fee) => {
            let confirmed = ExecutionConfirmation::from_ledger(ledger, fee.scope(), &fee.execution());
            order = confirmed.as_ref().map(ExecutionConfirmation::order);
            held.book
                .admit_fee(*fee, now, grace, confirmed.as_ref())
                .map(|disposition| disposition != FeeDisposition::Duplicate)
        }
        AccountingInput::Movement(movement) => held
            .book
            .admit_movement(*movement, now)
            .map(|disposition| disposition != MovementDisposition::Duplicate),
        AccountingInput::Conversion(conversion) => held
            .book
            .admit_conversion(*conversion, now)
            .map(|disposition| disposition != MovementDisposition::Duplicate),
    };
    let reason = match admitted {
        Ok(true) => None,
        Ok(false) => Some(AccountingRefusal::Duplicate),
        Err(ApplyError::NotEffective) => Some(AccountingRefusal::NotEffective),
        Err(ApplyError::AccountingConflict) => Some(AccountingRefusal::Conflict),
        Err(ApplyError::CurrencyNotHeld) => Some(AccountingRefusal::CurrencyNotHeld),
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
        AccountingInput::Fee(fee) => match held.book.fee(&fee.id()) {
            Some((_, FeeStatus::Applied)) => held.reports.posted(fee.effective_at()),
            _ => held.reports.admitted(fee.effective_at()),
        },
        AccountingInput::Movement(movement) => held.reports.posted(movement.effective_at()),
        AccountingInput::Conversion(conversion) => held.reports.posted(conversion.effective_at()),
        AccountingInput::Confirmation(_)
        | AccountingInput::Classification(_)
        | AccountingInput::Adoption(_) => {}
    }
    match input {
        // Returned above.
        AccountingInput::Confirmation(_)
        | AccountingInput::Classification(_)
        | AccountingInput::Adoption(_) => {}
        AccountingInput::Fee(fee) => {
            let change = fee_change(&held.book, fee.id(), order, true, revision)?;
            out.fee(change).map_err(AccountingError::Output)?;
        }
        AccountingInput::Movement(movement) => {
            let change = movement_change(&held.book, movement, revision)?;
            out.movement(change).map_err(AccountingError::Output)?;
        }
        AccountingInput::Conversion(conversion) => {
            let change = conversion_change(&held.book, conversion, revision)?;
            out.conversion(change).map_err(AccountingError::Output)?;
        }
    }
    rearm(index, before, held.book.next_fee_deadline(), now, out).map_err(AccountingError::Output)
}

/// Record the evidence about one execution. It changes no balance, so no revision.
fn classify<O: Output>(
    held: &mut Held,
    classification: &Classification,
    refused: impl Fn(AccountingRefusal) -> Refused,
    out: &mut O,
) -> Result<(), AccountingError<O::Error>> {
    match held.reports.classification(&classification.execution) {
        Ok(at) => {
            let same = held.reports.classifications.get(at) == Some(classification);
            let reason = if same {
                AccountingRefusal::Duplicate
            } else {
                AccountingRefusal::Conflict
            };
            out.refused(refused(reason)).map_err(AccountingError::Output)?;
            if !same {
                out.alert(classification.scope, Alert::Conflict)
                    .map_err(AccountingError::Output)?;
            }
        }
        Err(at) => {
            let table = &mut held.reports.classifications;
            if table.len() >= table.capacity() {
                return Err(AccountingError::EvidenceFull);
            }
            table.insert(at, *classification);
        }
    }
    Ok(())
}

/// Take an adoption into the book, or say why not. A refusal changes nothing; a conflict also
/// asks for a halt.
fn adopt<O: Output>(
    held: &mut Held,
    adoption: &Adoption,
    terms: AdoptionTerms<'_>,
    refused: impl Fn(AccountingRefusal) -> Refused,
    out: &mut O,
) -> Result<(), AccountingError<O::Error>> {
    let refuse = |reason, out: &mut O| out.refused(refused(reason)).map_err(AccountingError::Output);
    if !terms.opening {
        return refuse(AccountingRefusal::OutsideOpening, out);
    }
    if adoption.owner().is_some() && !terms.owner_registered {
        return refuse(AccountingRefusal::UnknownOwner, out);
    }
    let Some(spec) = terms.spec else {
        return refuse(AccountingRefusal::UnknownInstrument, out);
    };
    // Checked before the book changes.
    let revision = held
        .revision
        .checked_add(1)
        .ok_or(AccountingError::RevisionExhausted)?;
    let before = held
        .book
        .position(&adoption.instrument())
        .map_or(Decimal::ZERO, portfolio::Position::quantity);
    match held.book.adopt(adoption, spec) {
        Ok(AdoptionDisposition::Applied) => {}
        Ok(AdoptionDisposition::Duplicate) => return refuse(AccountingRefusal::Duplicate, out),
        Err(ApplyError::AccountingConflict) => {
            refuse(AccountingRefusal::Conflict, out)?;
            return out
                .alert(*adoption.scope(), Alert::Conflict)
                .map_err(AccountingError::Output);
        }
        Err(ApplyError::InvalidAdoption) => return refuse(AccountingRefusal::InvalidAdoption, out),
        Err(ApplyError::PositionHeld) => return refuse(AccountingRefusal::PositionHeld, out),
        Err(error) => return Err(error.into()),
    }
    held.revision = revision;
    // The holding is as of the start: a report concluded or begun before it no longer holds.
    held.reports.posted(Timestamp::from_unix_nanos(i64::MIN));
    let position = held
        .book
        .position(&adoption.instrument())
        .ok_or(ApplyError::BrokenState)?;
    let added = position
        .quantity()
        .checked_sub(before)
        .ok_or(ApplyError::BrokenState)?;
    out.adopted(AdoptionChange {
        scope: *adoption.scope(),
        instrument: adoption.instrument(),
        evidence: adoption.evidence(),
        owner: adoption.owner(),
        added,
        quantity: position.quantity(),
        lots: position.open_lots(),
        cost_basis: position.cost_basis(),
        revision,
    })
    .map_err(AccountingError::Output)
}

/// Apply the fees waiting for the confirmed execution and note their ids in the scratch list.
/// Returns how many; with none nothing changes.
fn confirm(
    state: &mut PortfolioState,
    index: u32,
    confirmation: &Confirmation,
    revision: u64,
) -> Result<usize, ApplyError> {
    let (held, applied) = state.held_and_scratch(index).ok_or(ApplyError::BrokenState)?;
    applied.clear();
    applied.extend(
        held.book
            .waiting_for(&confirmation.execution)
            .map(ExecutionFee::id),
    );
    if applied.is_empty() {
        return Ok(0);
    }
    // Noted before the book forgets that they wait.
    for fee in held.book.waiting_for(&confirmation.execution) {
        held.reports.posted(fee.effective_at());
    }
    let count = held
        .book
        .confirm_execution(&ExecutionConfirmation::from_evidence(
            confirmation.scope,
            confirmation.execution,
            confirmation.order,
            confirmation.evidence,
        ))?;
    held.revision = revision;
    Ok(count)
}

/// The facts of the fees a confirmation applied, and the timer they leave behind.
fn publish_confirmed<O: Output>(
    state: &mut PortfolioState,
    index: u32,
    order: ClientOrderId,
    before: Option<Timestamp>,
    now: Timestamp,
    out: &mut O,
) -> Result<(), AccountingError<O::Error>> {
    let (held, applied) = state
        .held_and_scratch(index)
        .ok_or(AccountingError::Book(ApplyError::BrokenState))?;
    for id in applied.iter() {
        let change = fee_change(&held.book, *id, Some(order), true, held.revision)?;
        out.fee(change).map_err(AccountingError::Output)?;
    }
    applied.clear();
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
        let change = fee_change(&held.book, *id, None, false, held.revision)?;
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

/// The fact of one retained fee; `order` is the order of the execution that applied it, `posted` says whether this change posted it if it is applied.
pub(crate) fn fee_change(
    book: &Book,
    id: FeeId,
    order: Option<ClientOrderId>,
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
        order,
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

fn conversion_change(
    book: &Book,
    conversion: &CashConversion,
    revision: u64,
) -> Result<ConversionChange, ApplyError> {
    let leg = |amount: Balance| {
        let currency = amount.currency();
        let totals = book
            .movement_totals()
            .iter()
            .find(|totals| totals.currency() == currency)
            .ok_or(ApplyError::BrokenState)?;
        Ok::<_, ApplyError>(ConversionLeg {
            amount,
            cash: of(book.cash(), currency),
            converted: totals.conversions(),
        })
    };
    Ok(ConversionChange {
        scope: *conversion.scope(),
        id: conversion.id(),
        evidence: conversion.evidence(),
        sold: leg(conversion.sold())?,
        bought: leg(conversion.bought())?,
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
