//! Data, risk, execution and portfolio in the production chain.

use bus::QueueFull;
use cache::Write;
use data_engine::DataState;
use execution_engine::{ExecutionState, ReportEnd, Tracked};
use orders::Status;
use portfolio_engine::PortfolioState;
use risk_engine::{Denial, Owner, Refusal, RiskState, View};
use strategy_engine::{Intent, Proposal};

use super::{Cleared, Passed, Production, ProductionChain, definition, failed, with_books};
use crate::{
    AccountingInput, AdoptionTerms, ApprovalFact, Code, Correlation, DataEmitter, DataFact, Event,
    ExecutionEmitter, Fact, Input, LifecycleInput, MarketData, OperatorCommand, PortfolioEmitter,
    PortfolioViews, Reason, ReceivedInput, Restriction, RiskEmitter, RiskViews, Scope, TurnError, VenueFact,
    account_end, account_row, data_timer, execution_code, killed_scope, portfolio_timer_book, report_row,
    report_timer_book, requested_report,
};

pub(super) fn full(_: QueueFull) -> TurnError {
    failed(Code::CapacityReached)
}

/// The code of an operation risk could not do: a full table, an amount that does not fit, or a
/// state that contradicts the rest of the node.
pub(super) fn risk_code(refusal: Refusal) -> Code {
    match refusal {
        Refusal::ReservationsFull
        | Refusal::PositionsFull
        | Refusal::UsageFull
        | Refusal::GenerationExhausted => Code::CapacityReached,
        Refusal::Arithmetic => Code::ArithmeticOverflow,
        Refusal::DuplicateReservation
        | Refusal::UnknownReservation
        | Refusal::ModifyPending
        | Refusal::NoModifyPending
        | Refusal::TimeRegression
        | Refusal::UnknownWindow
        | Refusal::WindowTooLong
        | Refusal::UnknownBook => Code::RiskState,
    }
}

pub(super) fn data(
    received: &ReceivedInput,
    event: Event<'_>,
    state: Write<'_, DataState>,
    mut out: DataEmitter<'_, ProductionChain>,
) -> Result<(), TurnError> {
    let (source, now) = (received.source, received.now);
    let input = match event {
        Event::Input(input) => input,
        Event::Fact(Fact::TimerRearmed(armed)) if armed.timer_id == data_timer(0) => {
            data_engine::timer_rearmed(state, armed.scheduled_at);
            return Ok(());
        }
        Event::Fact(_) => return Ok(()),
    };
    match input {
        Input::Market(MarketData::Observation(observation)) => {
            data_engine::admit(state, source, now, observation, &mut out)
        }
        Input::Market(MarketData::Recovery(baseline)) => {
            data_engine::recover(state, source, now, baseline, &mut out)
        }
        Input::Market(MarketData::InstrumentRevision { instrument, revision }) => {
            data_engine::select_revision(state, source, *instrument, *revision, &mut out)
        }
        // A bare value has no stream: the data engine admits only observations.
        Input::Market(MarketData::Bar(_) | MarketData::Quote(_) | MarketData::Trade(_)) => {
            out.data(DataFact::Rejected(failed(Code::InvalidInput)))
        }
        Input::Timer(fired) if fired.timer_id == data_timer(0) => data_engine::check(state, now, &mut out),
        Input::Lifecycle(LifecycleInput::Start) => data_engine::check(state, now, &mut out),
        Input::Venue(_)
        | Input::Timer(_)
        | Input::Operator(_)
        | Input::Approval(_)
        | Input::Lifecycle(_)
        | Input::Accounting(_) => Ok(()),
    }
    .map_err(full)
}

impl<S> Production<S> {
    /// Risk's side of what became of an order: its fills, its end and its approval.
    pub(super) fn follow_orders(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, RiskState>,
        views: &RiskViews<'_, ProductionChain>,
        mut out: RiskEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError>
    where
        S: strategy_engine::Strategy,
    {
        let state = state.get_mut();
        let Event::Fact(fact) = event else {
            return Ok(());
        };
        let refused = |error: Refusal| failed(risk_code(error));
        match fact {
            Fact::Portfolio(change) => {
                let outcome = state
                    .apply_fill(change.client_order_id, change.filled)
                    .map_err(refused)?;
                // A late fill, of an order whose reservation was released.
                if outcome == risk_engine::FillOutcome::Unreserved
                    && let Some(tracked) = views.execution.get().order(&change.client_order_id)
                {
                    let owner = Owner {
                        account: change.scope,
                        strategy: tracked.clearance().strategy,
                        instrument: change.instrument,
                    };
                    state
                        .book_unreserved_fill(&owner, change.side, change.filled)
                        .map_err(refused)?;
                }
            }
            Fact::Adoption(change) => {
                if let Some(owner) = change.owner {
                    state
                        .adopt(owner, change.instrument, change.added)
                        .map_err(refused)?;
                }
            }
            Fact::Order(change) => {
                let terminal = matches!(
                    change.status,
                    Status::Filled | Status::Cancelled | Status::Rejected | Status::NeverSent
                );
                // A command of unknown outcome may still reach the venue.
                let resolved = views
                    .execution
                    .get()
                    .order(&change.client_order_id)
                    .is_none_or(Tracked::is_resolved);
                if terminal && resolved {
                    state.release(change.client_order_id).map_err(refused)?;
                }
            }
            Fact::Unplaced { client_order_id } => {
                state.release(*client_order_id).map_err(refused)?;
            }
            Fact::Approval(ApprovalFact {
                status: controls_engine::ApprovalStatus::Approved,
                order: Some(terms),
                ..
            }) => {
                let waiting = views
                    .controls
                    .get()
                    .approval_of(terms.client_order_id)
                    .map(|entry| entry.subject);
                if let Some(controls_engine::ApprovalSubject::Order {
                    proposal,
                    strategy,
                    generation,
                }) = waiting
                {
                    match self.judge(received, state, views, strategy, &proposal, Some(generation))? {
                        Ok(passed) => out.passed(Passed::Order(passed)),
                        Err(Denial::Rule(rule)) => out
                            .recheck_failed(proposal.client_order_id)
                            .and_then(|()| out.risk_refused(strategy, proposal.client_order_id, rule)),
                        // Risk could not judge it: nothing of this turn is kept.
                        Err(Denial::State(error)) => return Err(refused(error)),
                    }
                    .map_err(full)?;
                }
            }
            Fact::Data(_)
            | Fact::Rejected(_)
            | Fact::RiskRefused { .. }
            | Fact::Breach { .. }
            | Fact::Fee(_)
            | Fact::Movement(_)
            | Fact::Conversion(_)
            | Fact::AccountingRefused(_)
            | Fact::BookReport(_)
            | Fact::BookDifference(_)
            | Fact::TimerScheduled(_)
            | Fact::TimerCancelled(_)
            | Fact::TimerRearmed(_)
            | Fact::Hold(_)
            | Fact::Command { .. }
            | Fact::Reconciliation { .. }
            | Fact::Finding(_)
            | Fact::Evidence(_)
            | Fact::Approval(_)
            | Fact::ApprovalRecheckFailed { .. }
            | Fact::VenueQuery(_)
            | Fact::ReportPending { .. }
            | Fact::Sweep { .. }
            | Fact::OperatorRefused { .. } => {}
        }
        Ok(())
    }

    /// Risk's check of `proposal` on the state as it stands: a new admission, or with
    /// `reserved` the recheck of the reservation of that generation.
    fn judge(
        &mut self,
        received: &ReceivedInput,
        state: &mut RiskState,
        views: &RiskViews<'_, ProductionChain>,
        strategy: ids::StrategyTag,
        proposal: &Proposal,
        reserved: Option<u64>,
    ) -> Result<Result<risk_engine::PassedOrder, Denial>, TurnError>
    where
        S: strategy_engine::Strategy,
    {
        let data = views.data.get();
        self.mark(data, received.now);
        let definition = data.revision(&proposal.instrument).and_then(|revision| {
            let spec = definition(&self.revisions, revision, &proposal.instrument)?;
            Some((spec, revision))
        });
        let Some((spec, spec_revision)) = definition else {
            return Err(failed(Code::UnknownInstrument));
        };
        Ok(with_books(views.portfolio.get(), |books| {
            let view = View {
                now: received.now,
                spec,
                spec_revision,
                marks: &self.marks,
                books,
            };
            match reserved {
                Some(generation) => state.recheck(&self.policies, &view, strategy, proposal, generation),
                None => state.admit(&self.policies, &view, strategy, proposal),
            }
        }))
    }

    pub(super) fn admit(
        &mut self,
        received: &ReceivedInput,
        intent: Intent,
        mut state: Write<'_, RiskState>,
        views: &RiskViews<'_, ProductionChain>,
        mut out: RiskEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError>
    where
        S: strategy_engine::Strategy,
    {
        let refusal = |code, strategy, client_order_id| TurnError {
            code,
            scope: Scope::Strategy(strategy),
            correlation: Correlation {
                client_order_id: Some(client_order_id),
                ..Correlation::default()
            },
        };
        match intent {
            Intent::Place { strategy, proposal } => {
                let id = proposal.client_order_id;
                if views.data.get().revision(&proposal.instrument).is_none() {
                    return out
                        .rejected(refusal(Code::UnknownInstrument, strategy, id))
                        .map_err(full);
                }
                match self.judge(received, state.get_mut(), views, strategy, &proposal, None)? {
                    Ok(passed) => {
                        if let Some(instrument) = passed.unmarked() {
                            halt_unmarked(&mut out, instrument)?;
                        }
                        out.passed(Passed::Order(passed))
                    }
                    Err(Denial::Rule(rule)) => {
                        if let Some(instrument) = rule.unmarked {
                            halt_unmarked(&mut out, instrument)?;
                        }
                        out.rejected(refusal(Code::RiskRefused, strategy, id))
                            .and_then(|()| out.risk_refused(strategy, id, rule))
                    }
                    // The id is of an order that is still open.
                    Err(Denial::State(Refusal::DuplicateReservation)) => {
                        out.rejected(refusal(Code::OrderContradiction, strategy, id))
                    }
                    Err(Denial::State(error)) => return Err(failed(risk_code(error))),
                }
            }
            // Execution replaces no order yet.
            Intent::Modify {
                strategy,
                client_order_id,
                ..
            } => out.rejected(refusal(Code::UnsupportedIntent, strategy, client_order_id)),
            Intent::Cancel {
                strategy,
                client_order_id,
            } => out.passed(Passed::Cancel {
                strategy,
                client_order_id,
            }),
        }
        .map_err(full)
    }
}

fn halt_unmarked(
    out: &mut RiskEmitter<'_, ProductionChain>,
    instrument: ids::InstrumentId,
) -> Result<(), TurnError> {
    out.request_hold(
        Scope::Instrument(instrument),
        Reason::Fault(Code::StaleData),
        Restriction::Halt,
    )
    .map_err(full)
}

pub(super) fn place(
    received: &ReceivedInput,
    order: Cleared,
    mut state: Write<'_, ExecutionState>,
    portfolio: &PortfolioState,
    mut out: ExecutionEmitter<'_, ProductionChain>,
) -> Result<(), TurnError> {
    let state = state.get_mut();
    let now = received.now;
    match order {
        Cleared::Order(submitted) => {
            let proposal = match &submitted {
                controls_engine::Submitted::Cleared(cleared) => cleared.proposal(),
                controls_engine::Submitted::Awaiting(awaiting) => awaiting.proposal(),
            };
            let (id, scope) = (proposal.client_order_id, proposal.account);
            let held = state.order(&id).map(|tracked| tracked.order().status());
            match submitted {
                controls_engine::Submitted::Cleared(cleared) => {
                    // A waiting order is the one this clearance approves.
                    let refused = held.is_some_and(|status| status != Status::WaitingForApproval);
                    state.place(cleared, now, &mut out).map(|()| refused)
                }
                controls_engine::Submitted::Awaiting(awaiting) => state
                    .await_approval(awaiting, now, &mut out)
                    .map(|()| held.is_some()),
            }
            .map_err(|error| failed(execution_code(&error)))
            .and_then(|refused| {
                if refused {
                    out.unplaced(id).map_err(full)
                } else {
                    // Read after every booking of this turn, as the clearance was.
                    state.record_book_revision(id, portfolio.revision(&scope).unwrap_or_default());
                    Ok(())
                }
            })
        }
        Cleared::Cancel {
            strategy,
            client_order_id,
        } => state
            .cancel(client_order_id, Some(strategy), now, &mut out)
            .map_err(|error| failed(execution_code(&error))),
    }
}

pub(super) fn execution(
    received: &ReceivedInput,
    event: Event<'_>,
    mut state: Write<'_, ExecutionState>,
    controls: &controls_engine::ControlsState,
    mut out: ExecutionEmitter<'_, ProductionChain>,
) -> Result<(), TurnError> {
    let (state, now) = (state.get_mut(), received.now);
    match event {
        Event::Input(Input::Operator(input)) => match input.command {
            // Controls has journalled the refusal.
            _ if !controls.command_carried(u64::from(received.turn.seq()), input.command_id) => Ok(()),
            OperatorCommand::Cancel { client_order_id } => state.cancel(client_order_id, None, now, &mut out),
            OperatorCommand::Reconcile { scope } => state.reconcile(input.command_id, scope, now, &mut out),
            OperatorCommand::Halt { .. }
            | OperatorCommand::Kill { .. }
            | OperatorCommand::ReleaseHold { .. } => Ok(()),
        },
        Event::Input(Input::Venue(fact)) => match fact {
            VenueFact::Order {
                scope,
                client_order_id,
                event,
            } => state.venue_event(*scope, *client_order_id, event, now, &mut out),
            VenueFact::CommandDelivery {
                command_id,
                client_order_id,
                outcome,
            } => state.delivery(*command_id, *client_order_id, outcome, now, &mut out),
            VenueFact::CommandNotFound {
                scope,
                command_id,
                client_order_id,
                observed_at,
            } => state
                .not_found(*scope, *command_id, *client_order_id, *observed_at, now, &mut out)
                .and_then(|_| {
                    state.absent(*scope, *command_id, *client_order_id, *observed_at, now, &mut out)
                }),
            VenueFact::ReconciliationRow {
                request_id,
                scope,
                row,
            } => {
                state.report_row(*request_id, *scope, report_row(row), now);
                Ok(())
            }
            VenueFact::ReconciliationEnd {
                request_id,
                scope,
                rows,
                cutoff,
                complete,
            } => {
                let end = ReportEnd {
                    rows: *rows,
                    complete: complete.orders && complete.executions,
                    cutoff: *cutoff,
                };
                state.report_end(*request_id, *scope, end, &mut out)
            }
            // Fills are booked by the fill call; the session is controls'.
            VenueFact::Execution(_) | VenueFact::SessionStatus { .. } => Ok(()),
        },
        // Only the dispatcher makes this input, for a command certainly not sent: one the guard held
        // before the port, or one a shadow run's port withheld.
        Event::Input(Input::Lifecycle(LifecycleInput::DeliveryCheck {
            command_id,
            client_order_id,
            code,
            ..
        })) => {
            let scope = state
                .order(client_order_id)
                .map_or(Scope::Node, |tracked| Scope::Account(tracked.order().scope()));
            // What was held, and why: a held cancel changes no order that would say it.
            out.rejected(TurnError {
                code: *code,
                scope,
                correlation: Correlation {
                    command_id: Some(*command_id),
                    client_order_id: Some(*client_order_id),
                    execution_id: None,
                },
            })
            .map_err(full)?;
            state.command_refused(*command_id, now, &mut out)
        }
        Event::Input(Input::Lifecycle(LifecycleInput::DeliveryFailed {
            command_id,
            client_order_id,
            ..
        })) => state.undelivered(*command_id, *client_order_id, now, &mut out),
        Event::Input(Input::Lifecycle(LifecycleInput::SweepContinue)) => state.sweep(now, &mut out),
        Event::Input(Input::Lifecycle(LifecycleInput::ReportContinue { request_id, scope })) => {
            state.report_continue(*request_id, *scope, &mut out)
        }
        Event::Fact(Fact::Approval(ApprovalFact {
            status:
                controls_engine::ApprovalStatus::Denied
                | controls_engine::ApprovalStatus::Expired
                | controls_engine::ApprovalStatus::Withdrawn,
            order: Some(terms),
            ..
        })) => state.approval_ended(terms.client_order_id, now, &mut out),
        Event::Fact(Fact::Hold(change)) => match killed_scope(change) {
            Some(scope) => state.kill(scope, &mut out),
            None => Ok(()),
        },
        Event::Fact(Fact::Command {
            command_id,
            result: crate::CommandResult::Refused(_),
        }) => state.command_refused(*command_id, now, &mut out),
        Event::Input(_) | Event::Fact(_) => Ok(()),
    }
    .map_err(|error| failed(execution_code(&error)))
}

pub(super) fn portfolio<S: strategy_engine::Strategy>(
    received: &ReceivedInput,
    event: Event<'_>,
    mut state: Write<'_, PortfolioState>,
    views: &PortfolioViews<'_, ProductionChain>,
    production: &Production<S>,
    mut out: PortfolioEmitter<'_, ProductionChain>,
) -> Result<(), TurnError> {
    let (state, now) = (state.get_mut(), received.now);
    let execution = views.execution.get();
    match event {
        Event::Input(Input::Accounting(input)) => {
            let terms = adoption_terms(input, views, &production.revisions);
            portfolio_engine::accounting(
                state,
                input,
                received.source,
                now,
                execution.ledger(),
                terms,
                &mut out,
            )
            .map_err(|error| accounting_failure(input, error))
        }
        Event::Input(Input::Timer(fired)) => {
            let fired = fired.timer_id;
            if let Some(book) = portfolio_timer_book(fired) {
                portfolio_engine::fee_timer(state, book, now, &mut out)
                    .map_err(|_| failed(Code::InvariantViolation))
            } else if let Some(book) = report_timer_book(fired) {
                portfolio_engine::report_timer(state, book, now, &mut out).map_err(full)
            } else {
                Ok(())
            }
        }
        Event::Input(Input::Venue(VenueFact::ReconciliationRow {
            request_id,
            scope,
            row,
        })) => {
            portfolio_engine::report_row(state, *request_id, *scope, account_row(row), &mut out).map_err(full)
        }
        Event::Input(Input::Venue(VenueFact::ReconciliationEnd {
            request_id,
            scope,
            rows,
            cutoff,
            complete,
        })) => {
            let key = production.account_finding(*scope, Code::LeftOutTraded);
            let held = views.controls.get().holds().any(|hold| hold.key == key);
            portfolio_engine::report_end_with_trade_hold(
                state,
                (*request_id, *scope),
                account_end(*rows, *cutoff, *complete),
                held,
                now,
                execution.ledger(),
                &mut out,
            )
            .map_err(full)
        }
        Event::Input(Input::Lifecycle(LifecycleInput::ReportContinue { request_id, scope })) => {
            portfolio_engine::report_continue(state, *request_id, *scope, now, execution.ledger(), &mut out)
                .map_err(full)
        }
        Event::Fact(Fact::VenueQuery(query)) => match requested_report(query) {
            Some((request_id, scope)) => {
                portfolio_engine::report_begin(state, request_id, scope, now, &mut out).map_err(full)
            }
            None => Ok(()),
        },
        Event::Input(_) | Event::Fact(_) => Ok(()),
    }
}

/// A kill's sweep with cancels due, then a report whose comparison has more to do.
pub(super) fn continuation(execution: &ExecutionState, portfolio: &PortfolioState) -> Option<LifecycleInput> {
    if execution.sweep_progress().due > 0 {
        return Some(LifecycleInput::SweepContinue);
    }
    let orders = execution
        .report()
        .filter(|report| report.comparison.is_some())
        .map(|report| (report.request_id, report.scope));
    let books = || {
        portfolio.books().find_map(|book| {
            let report = portfolio.report(book.scope())?;
            report.view?;
            Some((report.session?.request_id, *book.scope()))
        })
    };
    orders
        .or_else(books)
        .map(|(request_id, scope)| LifecycleInput::ReportContinue { request_id, scope })
}

/// What an adoption needs of the other partitions: whether the stream is in its opening, the
/// rules of the instrument in the revision data has selected, and whether its owner is a strategy
/// registered for the account and instrument. Nothing for any other input.
fn adoption_terms<'a>(
    input: &AccountingInput,
    views: &PortfolioViews<'_, ProductionChain>,
    revisions: &'a [data_engine::Revision],
) -> AdoptionTerms<'a> {
    let AccountingInput::Adoption(adoption) = input else {
        return AdoptionTerms::default();
    };
    let spec = views
        .data
        .get()
        .revision(&adoption.instrument())
        .and_then(|revision| revisions.iter().find(|loaded| loaded.revision == revision))
        .and_then(|loaded| loaded.instruments.get(&adoption.instrument()))
        .map(|instrument| &instrument.spec);
    AdoptionTerms {
        opening: !views.controls.get().startup_released(),
        spec,
        owner_registered: adoption.owner().is_some_and(|owner| {
            views
                .strategy
                .get()
                .registered(owner, adoption.scope(), &adoption.instrument())
        }),
    }
}

/// The code a turn fails with when the books cannot take an accounting input. A full book is
/// `capacity_reached` for an adoption only; every other accounting input reports any failure as
/// `invariant_violation`, as it always has.
fn accounting_failure<E: std::error::Error>(
    input: &AccountingInput,
    error: portfolio_engine::AccountingError<E>,
) -> TurnError {
    match error {
        portfolio_engine::AccountingError::Book(portfolio::ApplyError::CapacityReached(_))
            if matches!(input, AccountingInput::Adoption(_)) =>
        {
            failed(Code::CapacityReached)
        }
        portfolio_engine::AccountingError::Book(_)
        | portfolio_engine::AccountingError::RevisionExhausted
        | portfolio_engine::AccountingError::EvidenceFull
        | portfolio_engine::AccountingError::Output(_) => failed(Code::InvariantViolation),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_risk_failure_is_capacity_only_when_something_is_full() {
        for (refusal, code) in [
            (Refusal::ReservationsFull, Code::CapacityReached),
            (Refusal::UsageFull, Code::CapacityReached),
            (Refusal::Arithmetic, Code::ArithmeticOverflow),
            (Refusal::UnknownReservation, Code::RiskState),
            (Refusal::UnknownBook, Code::RiskState),
            (Refusal::UnknownWindow, Code::RiskState),
        ] {
            assert_eq!(risk_code(refusal), code, "{refusal:?}");
        }
    }

    #[test]
    fn a_full_book_is_capacity_reached_for_an_adoption_only() {
        use ids::{EvidenceId, InstrumentId};
        use money::Price;
        use portfolio::{AdoptedLot, Adoption, ApplyError, Capacity, CashMovement, MovementKind};
        use rust_decimal::Decimal;

        let scope = orders::Scope::new("V1", "A1").unwrap();
        let lot = AdoptedLot {
            quantity: Decimal::ONE,
            cost: Price::from_decimal(Decimal::TEN).unwrap(),
            opened_at: None,
        };
        let adoption = AccountingInput::Adoption(
            Adoption::new(
                scope,
                InstrumentId::new("ACME").unwrap(),
                EvidenceId::new("holding-1").unwrap(),
                None,
                &[lot],
            )
            .unwrap(),
        );
        let movement = AccountingInput::Movement(
            CashMovement::new(
                scope,
                ids::MovementId::new("move-1").unwrap(),
                MovementKind::Deposit,
                portfolio::Balance::new(Decimal::TEN, money::Currency::new("USD", 2).unwrap()),
                clock::Timestamp::from_unix_nanos(0),
                EvidenceId::new("statement-1").unwrap(),
            )
            .unwrap(),
        );
        type Failure = portfolio_engine::AccountingError<std::convert::Infallible>;
        let full = || Failure::Book(ApplyError::CapacityReached(Capacity::Lots));
        assert_eq!(accounting_failure(&adoption, full()).code, Code::CapacityReached);
        assert_eq!(
            accounting_failure(&movement, full()).code,
            Code::InvariantViolation
        );
        let other = || Failure::Book(ApplyError::BrokenState);
        assert_eq!(
            accounting_failure(&adoption, other()).code,
            Code::InvariantViolation
        );
    }
}
