//! Controls in the production chain: its inputs and facts, clearance, the holds the other engines
//! ask for, an operator's release and the final barrier.

use cache::{Read, Write};
use clock::Timestamp;
use contracts::ClientOrderId;
use controls_engine::{
    CommandAdmission, CommandContent, ControlsState, Emitter, Fact as Seen, Hold, HoldId, HoldKey, LastRun,
    Market, OrderFact, PlaceError, Reason as HoldReason, ReasonNumber, ReleaseDecision, ReleaseError,
    ReleaseRule, Restriction as HoldRestriction, RunResult, StartupPrerequisite, SubmitError, WatchError,
};
use data_engine::{Cause, DataState};
use execution_engine::{Command, ExecutionState, Issued, ReportAgreement, SendState, Tracked};
use ids::InstrumentId;
use journal::TurnId;
use orders::Status;
use portfolio_engine::PortfolioState;
use risk_engine::{Owner, RiskScope, RiskState};
use strategy_engine::Strategy;

use super::trading::full;
use super::{Cleared, Passed, Production, ProductionChain, command_ttl, failed, with_books};
use crate::controls::{change, evidence_fact, fault_number};
use crate::data::hold_code;
use crate::{
    AUDIT_LOG_VENUE, BookAccounting, Code, ControlsEmitter, ControlsViews, Correlation, DataFact, Engine,
    Event, Fact, HoldRequest, Input, LifecycleInput, OperatorCommand, OperatorInput, OperatorRefusal, Reason,
    ReceivedInput, RequiredRole, Restriction, Scope, StandingLimits, TurnError, VenueFact, Verdict,
    approval_decision, audit_log_health, breach_hold, controls_timer_owner, overdue_fee_account, risk_scope,
    submit_code,
};

type Out<'a> = ControlsEmitter<'a, ProductionChain>;

pub(super) fn watch_failure<E>(error: WatchError<E>) -> TurnError {
    failed(match error {
        WatchError::Output(_) | WatchError::Hold(_) | WatchError::Exhausted => Code::CapacityReached,
        WatchError::Fault(_)
        | WatchError::NotAllowed(_)
        | WatchError::Unregistered
        | WatchError::UnknownTimer => Code::InvariantViolation,
    })
}

fn submitting<E: std::error::Error>(error: SubmitError<E>) -> TurnError {
    failed(match error {
        SubmitError::Full | SubmitError::Output(_) => Code::CapacityReached,
        SubmitError::Refused(_) => Code::InvariantViolation,
    })
}

/// The reason under which the stale data hold is kept.
fn stale_reason() -> HoldReason {
    HoldReason::Finding(fault_number(hold_code(Cause::Stale)))
}

/// `hold` as the node's [`Fact::Hold`] names it.
fn published(hold: &Hold) -> HoldRequest {
    change(controls_engine::HoldChange {
        kind: controls_engine::ChangeKind::Placed,
        hold: *hold,
        state: controls_engine::TradingState::Halted,
    })
    .hold
}

fn released(decision: ReleaseDecision, out: &mut Out<'_>) -> Result<(), TurnError> {
    let cause = decision
        .result
        .ok()
        .map(|changed| out.publish_hold(changed))
        .transpose()
        .map_err(full)?;
    out.evidence(evidence_fact(decision.evidence, cause))
        .map_err(full)
}

/// Whether the venue may still be doing something about `tracked` that is not known here: a
/// place not yet answered, or a command of unknown outcome. A working order is not unknown.
fn outcome_unknown(tracked: &Tracked) -> bool {
    let unknown = |issued: Issued| matches!(issued.send, SendState::Unknown { .. });
    !tracked.is_resolved()
        && (tracked.order().status() == Status::PendingNew
            || tracked.order().unresolved().next().is_some()
            || [tracked.place(), tracked.cancel(), tracked.former_cancel()]
                .into_iter()
                .flatten()
                .any(unknown))
}

/// Whether, for every account, execution's own order report agrees, is the very report the books
/// last agreed with, and is late enough for `since_then`. Halves of two reports are no evidence.
fn orders_agree(
    portfolio: &PortfolioState,
    execution: &ExecutionState,
    since_then: impl Fn(ReportAgreement) -> bool,
) -> bool {
    portfolio.books().all(|book| {
        let books = portfolio.report(book.scope()).and_then(|report| report.agreement);
        execution.report_agreement(book.scope()).is_some_and(|orders| {
            books.is_some_and(|books| books.request_id == orders.request_id) && since_then(orders)
        })
    })
}

/// What a command of a kind that is remembered asks for, as controls compares it: a reconcile or a
/// release. Halts, kills and cancels are not remembered: repeating them is harmless, they are
/// carried out whenever they arrive and never refused for want of room.
fn taken_content(command: &OperatorCommand) -> Option<CommandContent> {
    match *command {
        OperatorCommand::Reconcile { scope } => Some(CommandContent::Reconcile { scope }),
        OperatorCommand::ReleaseHold {
            source,
            scope,
            reason,
        } => Some(CommandContent::ReleaseHold {
            source: source_number(source),
            scope: risk_scope(scope),
            reason: reason_number(reason),
        }),
        OperatorCommand::Halt { .. } | OperatorCommand::Kill { .. } | OperatorCommand::Cancel { .. } => None,
    }
}

/// A hold's source as the number the memory of taken commands saves. These numbers are saved: a
/// new source gets a new number, and no number is reused.
pub(crate) fn source_number(source: Engine) -> u8 {
    match source {
        Engine::Validators => 0,
        Engine::Data => 1,
        Engine::Strategy => 2,
        Engine::Risk => 3,
        Engine::Controls => 4,
        Engine::Execution => 5,
        Engine::Portfolio => 6,
        Engine::Kernel => 7,
    }
}

/// A reason as two numbers, equal for equal reasons and different for different ones. These
/// numbers are saved: a new kind gets a new number, and no number is reused. A fault's detail is
/// the number the controls partition records it under.
pub(crate) fn reason_number(reason: Reason) -> ReasonNumber {
    let number = |kind, detail| ReasonNumber { kind, detail };
    match reason {
        Reason::Fault(code) => number(1, u64::from(fault_number(code))),
        Reason::Strategy => number(2, 0),
        Reason::Startup => number(3, 0),
        Reason::Operator => number(4, 0),
        Reason::Shutdown => number(5, 0),
        Reason::Kill => number(6, 0),
        Reason::Finding {
            control,
            number: found,
        } => number(
            7,
            u64::from(control) << 17 | found.map_or(0, |found| u64::from(found) + 1),
        ),
        Reason::Breach { rule } => number(8, rule.map_or(0, |rule| u64::from(rule) + 1)),
        Reason::AuditLog => number(9, 0),
        Reason::SessionLost => number(10, 0),
        Reason::IngressGap => number(11, 0),
    }
}

/// What `input`'s command asks of its principal, if the principal does not have it in the
/// command's scope. A cancel's scope is its order's account, strategy or instrument; of an order
/// that is not known, only the node.
pub(super) fn missing_role(
    input: OperatorInput,
    controls: &controls_engine::ControlsState,
    execution: &ExecutionState,
) -> Option<RequiredRole> {
    let may = |required, scopes: &[RiskScope]| {
        (!controls.operator_may(input.principal, required, scopes)).then_some(required)
    };
    match input.command {
        OperatorCommand::Halt { scope } | OperatorCommand::Kill { scope } => {
            may(RequiredRole::HaltCancel, &[risk_scope(scope)])
        }
        OperatorCommand::ReleaseHold { scope, .. } => may(RequiredRole::ReleaseHold, &[risk_scope(scope)]),
        OperatorCommand::Reconcile { scope } => may(
            RequiredRole::ReleaseHoldOrHaltCancel,
            &[RiskScope::Account(scope)],
        ),
        OperatorCommand::Cancel { client_order_id } => match execution.order(&client_order_id) {
            Some(tracked) => may(
                RequiredRole::HaltCancel,
                &[
                    RiskScope::Account(tracked.order().scope()),
                    RiskScope::Strategy(tracked.clearance().strategy),
                    RiskScope::Instrument(tracked.order().instrument()),
                ],
            ),
            None => may(RequiredRole::HaltCancel, &[RiskScope::Node]),
        },
    }
}

/// Whether a reconciliation asked for after `since` has ended complete and agreeing: every
/// account's books and orders agree with such a report.
fn agreed_since(portfolio: &PortfolioState, execution: &ExecutionState, since: Timestamp) -> bool {
    portfolio
        .books()
        .all(|book| portfolio.reconciliation_started_since(book.scope(), since))
        && orders_agree(portfolio, execution, |agreement| agreement.requested_at > since)
}

/// Whether what a failed turn lost at `since` is made good: a reconciliation asked for after it
/// agrees, and no order's outcome is unknown.
fn inputs_resolved(portfolio: &PortfolioState, execution: &ExecutionState, since: Timestamp) -> bool {
    agreed_since(portfolio, execution, since) && !execution.orders().any(outcome_unknown)
}

/// Ask for the timers that failed turns suspended to be armed again, once a reconciliation asked
/// for after the latest failure agrees.
fn rearm_after_fault(
    state: &ControlsState,
    views: &ControlsViews<'_, ProductionChain>,
    out: &mut Out<'_>,
) -> Result<(), TurnError> {
    if !views.kernel.get().timers.iter().any(|entry| entry.suspended) {
        return Ok(());
    }
    // The fault hold stands while a timer is suspended, and each failure places it again.
    let failed_at = state
        .holds()
        .find(|hold| matches!(hold.key.reason(), HoldReason::Fault(_)))
        .map(|hold| hold.updated_at);
    let (portfolio, execution) = (views.portfolio.get(), views.execution.get());
    if failed_at.is_some_and(|since| agreed_since(portfolio, execution, since)) {
        out.rearm_suspended_timers().map_err(full)?;
    }
    Ok(())
}

/// Whether the node has reconciled since `since`: the books of every account agree with a
/// report with a later cutoff, still good, and no order's outcome is unknown.
fn reconciled(portfolio: &PortfolioState, execution: &ExecutionState, since: Timestamp) -> bool {
    portfolio
        .books()
        .all(|book| portfolio.reconciled_since(book.scope(), since))
        && !execution.orders().any(outcome_unknown)
}

impl<S: Strategy> Production<S> {
    /// Match the holds control as well as the number. Other controls can use
    /// the same finding numbers for unrelated conditions.
    pub(super) fn account_finding(&self, account: orders::Scope, code: Code) -> HoldKey {
        HoldKey::new(
            self.holds.source(),
            RiskScope::Account(account),
            HoldReason::Finding(fault_number(code)),
        )
    }

    pub(super) fn supervise(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, ControlsState>,
        views: &ControlsViews<'_, ProductionChain>,
        mut out: Out<'_>,
    ) -> Result<(), TurnError> {
        let (state, now) = (state.get_mut(), received.now);
        let data = views.data.get();
        match event {
            Event::Input(Input::Operator(input)) => {
                self.operator(*input, received.turn, now, state, views, &mut out)
            }
            Event::Input(Input::Approval(approval)) => state
                .decide_approval(&approval_decision(approval), now, &mut out)
                .map_err(watch_failure),
            Event::Input(Input::Venue(VenueFact::SessionStatus { venue, connected })) => {
                if venue.as_str() != AUDIT_LOG_VENUE {
                    // Another venue's session says nothing about this node's.
                    if self.venue != Some(*venue) {
                        return Ok(());
                    }
                    state.record_startup(StartupPrerequisite::SessionUsable, *connected);
                    if *connected {
                        state.record_session_restored(now);
                        return Ok(());
                    }
                    let placed = state
                        .apply_session_loss(now)
                        .map_err(|_| failed(Code::CapacityReached))?;
                    return out.publish_hold(placed).map(drop).map_err(full);
                }
                match self
                    .audit_monitor
                    .and_then(|monitor| audit_log_health(received, monitor))
                {
                    Some(healthy) => state.audit_log(healthy, now, &mut out).map_err(watch_failure),
                    None => Ok(()),
                }
            }
            Event::Input(Input::Lifecycle(LifecycleInput::Start)) => {
                // Unwatched until the monitor says otherwise.
                if self.audit_monitor.is_some() {
                    state.audit_log(false, now, &mut out).map_err(watch_failure)?;
                }
                state.restart_approvals(now, &mut out).map_err(full)?;
                state.sweep_approvals(now, &mut out).map_err(submitting)?;
                state.arm_detectors(data, now, &mut out).map_err(watch_failure)
            }
            Event::Input(Input::Timer(fired)) => match controls_timer_owner(fired.timer_id) {
                Some(control) if control == self.approval_control => state
                    .fire_approvals(fired.scheduled_at, now, &mut out)
                    .map_err(watch_failure),
                Some(control) => state
                    .fire_detector(control, fired.scheduled_at, data, now, &mut out)
                    .map_err(watch_failure),
                None => Ok(()),
            },
            Event::Fact(fact) => self.observe(fact, now, state, views, &mut out),
            Event::Input(_) => Ok(()),
        }
    }

    fn observe(
        &mut self,
        fact: &Fact,
        now: Timestamp,
        state: &mut ControlsState,
        views: &ControlsViews<'_, ProductionChain>,
        out: &mut Out<'_>,
    ) -> Result<(), TurnError> {
        let data = views.data.get();
        let see = |state: &mut ControlsState, seen: Seen<'_>, out: &mut Out<'_>| {
            state.observe(seen, data, now, out).map_err(watch_failure)
        };
        match fact {
            Fact::Data(DataFact::Admitted(admitted)) => {
                see(state, Seen::Data(admitted), out)?;
                let instrument = admitted.observation.value.header().instrument;
                self.clear_stale_hold(instrument, now, state, data, out)
            }
            Fact::Data(DataFact::Quality(quality)) => {
                see(state, Seen::Quality(quality), out)?;
                self.clear_stale_hold(quality.stream.instrument, now, state, data, out)
            }
            Fact::Portfolio(booked) => see(state, Seen::Accounting(booked), out),
            Fact::Order(changed) => {
                if changed.status == orders::Status::NeverSent {
                    state
                        .order_closed(changed.client_order_id, now, out)
                        .map_err(full)?;
                }
                let Some(tracked) = views.execution.get().order(&changed.client_order_id) else {
                    return Ok(());
                };
                let order = OrderFact {
                    owner: Owner {
                        account: tracked.order().scope(),
                        strategy: tracked.clearance().strategy,
                        instrument: tracked.order().instrument(),
                    },
                    client_order_id: changed.client_order_id,
                    status: changed.status,
                    filled: changed.filled,
                };
                see(state, Seen::Order(&order), out)
            }
            // A request opened for an order execution then refused.
            Fact::Unplaced { client_order_id } => {
                state.order_closed(*client_order_id, now, out).map_err(full)
            }
            Fact::ApprovalRecheckFailed { client_order_id } => {
                state.recheck_failed(*client_order_id, now, out).map_err(full)
            }
            Fact::Hold(changed) => {
                state.sweep_approvals(now, out).map_err(submitting)?;
                let hold = state
                    .holds()
                    .find(|hold| published(hold) == changed.hold)
                    .copied();
                match hold {
                    Some(hold) => see(state, Seen::Control(&hold), out),
                    None => Ok(()),
                }
            }
            // Either comparison can be the one that ends last.
            Fact::Reconciliation { .. } | Fact::BookReport(_) => rearm_after_fault(state, views, out),
            Fact::TimerRearmed(armed) => {
                if let Some(control) = controls_timer_owner(armed.timer_id) {
                    let approvals = control == self.approval_control;
                    state.timer_rearmed(control, approvals, armed.scheduled_at);
                }
                Ok(())
            }
            Fact::Data(_)
            | Fact::Rejected(_)
            | Fact::RiskRefused { .. }
            | Fact::Breach { .. }
            | Fact::Fee(_)
            | Fact::Movement(_)
            | Fact::Conversion(_)
            | Fact::Adoption(_)
            | Fact::AccountingRefused(_)
            | Fact::BookDifference(_)
            | Fact::TimerScheduled(_)
            | Fact::TimerCancelled(_)
            | Fact::Command { .. }
            | Fact::Finding(_)
            | Fact::Evidence(_)
            | Fact::Approval(_)
            | Fact::VenueQuery(_)
            | Fact::ReportPending { .. }
            | Fact::Sweep { .. }
            | Fact::OperatorRefused { .. } => Ok(()),
        }
    }

    /// Release the stale data hold of `instrument` if the data, as the turn has it, no longer
    /// shows a stale quote or trade: an eligible observation or a closed session ends it. The
    /// release is in the turn of the observation or reevaluation that caused it. A hold asked for
    /// at this very reading of the clock waits for a later one.
    fn clear_stale_hold(
        &self,
        instrument: InstrumentId,
        now: Timestamp,
        state: &mut ControlsState,
        data: &DataState,
        out: &mut Out<'_>,
    ) -> Result<(), TurnError> {
        let key = HoldKey::new(
            self.data_holds.source(),
            RiskScope::Instrument(instrument),
            stale_reason(),
        );
        let Some(id) = state
            .holds()
            .find(|hold| hold.key == key && hold.updated_at < now)
            .map(|hold| hold.id)
        else {
            return Ok(());
        };
        if !data.stale_cleared(&instrument, now) {
            return Ok(());
        }
        let run = LastRun {
            at: Some(now),
            result: Some(RunResult::Pass),
            finding: None,
        };
        if !state.record_run(&self.data_holds, run) {
            return Err(failed(Code::InvariantViolation));
        }
        released(state.release_condition(&self.data_holds, id, now), out)
    }

    fn operator(
        &mut self,
        input: OperatorInput,
        turn: TurnId,
        now: Timestamp,
        state: &mut ControlsState,
        views: &ControlsViews<'_, ProductionChain>,
        out: &mut Out<'_>,
    ) -> Result<(), TurnError> {
        let turn = u64::from(turn.seq());
        let reject = |code| TurnError {
            code,
            scope: match input.command {
                OperatorCommand::Reconcile { scope } => Scope::Account(scope),
                OperatorCommand::ReleaseHold { scope, .. } => scope,
                OperatorCommand::Halt { scope } | OperatorCommand::Kill { scope } => scope,
                OperatorCommand::Cancel { .. } => Scope::Node,
            },
            correlation: Correlation {
                command_id: Some(input.command_id),
                ..Correlation::default()
            },
        };
        let content = taken_content(&input.command);
        // Only a reconcile and a release are refused for their expiry: a halt, a kill and a
        // cancel only restrict, and the endpoint has already answered that they were published.
        // A late one that takes effect is seen and can be released; one dropped silently is not.
        if content.is_some() && now >= input.expires_at {
            state.set_command_verdict(turn, input.command_id, false);
            return out
                .operator_refused(input, OperatorRefusal::Expired)
                .map_err(full);
        }
        let missing = missing_role(input, state, views.execution.get());
        if let Some(missing) = missing {
            out.operator_refused(input, OperatorRefusal::MissingRole(missing))
                .map_err(full)?;
        }
        // Remembered when admitted, not when it has had an effect: a release that its own
        // conditions then refuse stays remembered, so a late copy cannot release at a time its
        // signer did not choose.
        let admission = match (missing, content) {
            (None, Some(content)) => state.admit_command(input.command_id, content, input.expires_at, now),
            _ => CommandAdmission::Taken,
        };
        state.set_command_verdict(
            turn,
            input.command_id,
            missing.is_none() && admission == CommandAdmission::Taken,
        );
        let (refusal, code) = match admission {
            CommandAdmission::Taken => (None, None),
            CommandAdmission::Duplicate => (Some(OperatorRefusal::Duplicate), None),
            CommandAdmission::Conflict => (Some(OperatorRefusal::Conflict), Some(Code::DuplicateConflict)),
            CommandAdmission::TooLong => (Some(OperatorRefusal::LifetimeTooLong), Some(Code::InvalidInput)),
            CommandAdmission::Full => (
                Some(OperatorRefusal::CapacityReached),
                Some(Code::CapacityReached),
            ),
        };
        if let Some(refusal) = refusal {
            out.operator_refused(input, refusal).map_err(full)?;
            return code.map_or(Ok(()), |code| out.rejected(reject(code)).map_err(full));
        }
        match input.command {
            OperatorCommand::Halt { scope } => {
                match state.place_by_operator(risk_scope(scope), HoldRestriction::Halt, input.principal, now)
                {
                    Ok(placed) => out.publish_hold(placed).map(drop).map_err(full),
                    Err(controls_engine::PlaceError::NotAuthorised) => out
                        .rejected(TurnError {
                            code: Code::InvalidInput,
                            scope,
                            correlation: Correlation {
                                command_id: Some(input.command_id),
                                ..Correlation::default()
                            },
                        })
                        .map_err(full),
                    Err(_) => Err(failed(Code::CapacityReached)),
                }
            }
            OperatorCommand::Kill { scope } => state
                .kill(risk_scope(scope), input.principal, now, out)
                .map(drop)
                .map_err(|_| failed(Code::CapacityReached)),
            OperatorCommand::ReleaseHold {
                source,
                scope,
                reason,
            } => {
                // Source, scope and reason are one hold: its restriction is not part of its name.
                let named = state
                    .holds()
                    .find(|hold| {
                        let kept = published(hold);
                        (kept.source, kept.scope, kept.reason) == (source, scope, reason)
                    })
                    .map(|hold| hold.id);
                match named {
                    Some(id) => self.release(id, input, now, state, views, out),
                    None => out
                        .rejected(TurnError {
                            code: Code::InvalidInput,
                            scope,
                            correlation: Correlation {
                                command_id: Some(input.command_id),
                                ..Correlation::default()
                            },
                        })
                        .map_err(full),
                }
            }
            OperatorCommand::Cancel { .. } | OperatorCommand::Reconcile { .. } => Ok(()),
        }
    }

    /// Release one hold by the path its reason has, with what that path reads.
    fn release(
        &mut self,
        id: HoldId,
        input: OperatorInput,
        now: Timestamp,
        state: &mut ControlsState,
        views: &ControlsViews<'_, ProductionChain>,
        out: &mut Out<'_>,
    ) -> Result<(), TurnError> {
        let Some((key, placed_last)) = state
            .holds()
            .find(|hold| hold.id == id)
            .map(|hold| (hold.key, hold.updated_at))
        else {
            return Ok(());
        };
        let principal = input.principal;
        let portfolio = views.portfolio.get();
        if let RiskScope::Account(account) = key.scope()
            && (key == self.account_finding(account, Code::LeftOutTraded)
                || (key == self.account_finding(account, Code::LeftOutMismatch)
                    && !portfolio.reconciled_since(&account, placed_last)))
        {
            return released(
                state.refuse_release(id, ReleaseError::AccountNotReconciled, now),
                out,
            );
        }
        let decision = match key.reason() {
            HoldReason::Kill => state.release_kill(id, principal, views.execution.get(), now),
            HoldReason::FeeOverdue => {
                state.release_overdue_fees(id, principal, &BookAccounting(portfolio), now)
            }
            HoldReason::Breach => {
                let risk: &RiskState = views.risk.get();
                self.mark(views.data.get(), now);
                with_books(portfolio, |books| {
                    let limits = StandingLimits {
                        state: risk,
                        policies: &self.policies,
                        marks: &self.marks,
                        books,
                    };
                    state.release_breach(id, principal, &limits, now)
                })
            }
            HoldReason::Startup => {
                let data = views.data.get();
                // A closed stream is not unusable: nothing is due from it.
                self.mark(data, now);
                let usable = self
                    .marks
                    .iter()
                    .all(|mark| mark.reference.is_some() || mark.closed);
                let execution = views.execution.get();
                let reconciled = reconciled(portfolio, execution, placed_last);
                let agreed = orders_agree(portfolio, execution, |agreement| agreement.cutoff > placed_last);
                state.record_startup(StartupPrerequisite::Reconciliation, reconciled);
                state.record_startup(StartupPrerequisite::OrderReport, agreed);
                state.record_startup(StartupPrerequisite::DataUsable, usable);
                // Where a scope asks for one, controls records it from its own approvals.
                if !state.asks_for_activation() {
                    state.record_startup(StartupPrerequisite::ActivationApproved, true);
                }
                state.release_by_operator(id, principal, now)
            }
            HoldReason::Fault(_) => {
                use controls_engine::FaultPrerequisite as Needed;
                let resumed = !views.kernel.get().timers.iter().any(|entry| entry.suspended);
                // What the failed turn lost is made good only by what the venue says after it.
                let execution = views.execution.get();
                let reconciled = reconciled(portfolio, execution, placed_last);
                let agreed = orders_agree(portfolio, execution, |agreement| agreement.cutoff > placed_last);
                let resolved = inputs_resolved(portfolio, execution, placed_last);
                state.record_fault(Needed::Reconciliation, reconciled);
                state.record_fault(Needed::OrderReport, agreed);
                state.record_fault(Needed::InputsResolved, resolved);
                state.record_fault(Needed::TimersResumed, resumed);
                state.release_by_operator(id, principal, now)
            }
            HoldReason::Operator
            | HoldReason::Strategy
            | HoldReason::Shutdown
            | HoldReason::Finding(_)
            | HoldReason::TimerLate
            | HoldReason::AuditLog => state.release_by_operator(id, principal, now),
            HoldReason::SessionLost | HoldReason::IngressGap => {
                let execution = views.execution.get();
                let reconciled = |since| {
                    portfolio
                        .books()
                        .all(|book| portfolio.reconciliation_started_since(book.scope(), since))
                        && !execution.orders().any(outcome_unknown)
                };
                state.release_interruption(id, principal, reconciled, now)
            }
        };
        released(decision, out)
    }

    pub(super) fn clearance(
        &mut self,
        received: &ReceivedInput,
        order: Passed,
        mut state: Write<'_, ControlsState>,
        views: &ControlsViews<'_, ProductionChain>,
        mut out: Out<'_>,
    ) -> Result<(), TurnError> {
        let order = match order {
            Passed::Order(order) => order,
            Passed::Cancel {
                strategy,
                client_order_id,
            } => {
                return out
                    .cleared(Cleared::Cancel {
                        strategy,
                        client_order_id,
                    })
                    .map_err(full);
            }
        };
        let (state, now) = (state.get_mut(), received.now);
        let id: ClientOrderId = order.proposal().client_order_id;
        let waiting = state.approval_of(id).is_some();
        let market = Market {
            calendar: &self.calendar,
            data: views.data.get(),
        };
        match state.submit(order, market, command_ttl(views), now, &mut out) {
            Ok((submitted, evidence)) => {
                out.evidence(evidence_fact(evidence, None)).map_err(full)?;
                out.cleared(Cleared::Order(submitted)).map_err(full)
            }
            // The order goes no further; its reservation is released. A waiting order is closed
            // through its withdrawn request instead.
            Err((_, SubmitError::Refused(refused))) => {
                out.evidence(evidence_fact(refused.evidence, None))
                    .map_err(full)?;
                if waiting {
                    Ok(())
                } else {
                    out.unplaced(id).map_err(full)
                }
            }
            Err((_, error)) => Err(failed(submit_code(&error).unwrap_or(Code::CapacityReached))),
        }
    }

    /// Place the hold an engine or the kernel asked for, and publish it.
    pub(super) fn hold(
        &mut self,
        received: &ReceivedInput,
        request: &HoldRequest,
        mut state: Write<'_, ControlsState>,
        mut out: Out<'_>,
    ) -> Result<(), TurnError> {
        let (state, now) = (state.get_mut(), received.now);
        let restriction = match request.restriction {
            Restriction::ReduceOnly => HoldRestriction::ReduceOnly,
            Restriction::Halt => HoldRestriction::Halt,
        };
        let full_table = |error| {
            let full = matches!(error, PlaceError::Full | PlaceError::Exhausted(_));
            failed(if full {
                Code::CapacityReached
            } else {
                Code::InvariantViolation
            })
        };
        let exhausted = |_| failed(Code::CapacityReached);
        let ask =
            |emitter: &Emitter, scope, reason, release| emitter.request(scope, reason, restriction, release);
        let operator = ReleaseRule::Operator;
        let scope: RiskScope = risk_scope(request.scope);
        let placed = if request.source == Engine::Kernel {
            match request.reason {
                Reason::Fault(code) => {
                    // Faults share a reserved slot. Replacing its reason updates the
                    // slot but places a different hold as the operator names it.
                    let kind = if crate::ControlsState::fault_hold(state) == Some(code) {
                        controls_engine::ChangeKind::Updated
                    } else {
                        controls_engine::ChangeKind::Placed
                    };
                    let fault = crate::ControlsState::apply_fault_hold(state, code, now);
                    return out.publish_change(fault, kind).map(drop).map_err(full);
                }
                Reason::Startup | Reason::Shutdown => state.apply_startup_hold(now).map_err(exhausted)?,
                Reason::IngressGap => state.apply_gap_hold(now).map_err(exhausted)?,
                Reason::SessionLost
                | Reason::Strategy
                | Reason::Operator
                | Reason::Kill
                | Reason::Finding { .. }
                | Reason::Breach { .. }
                | Reason::AuditLog => return Err(failed(Code::InvariantViolation)),
            }
        } else if let Some(breach) = breach_hold(request) {
            let emitter = match breach.rule {
                Some(rule) => self
                    .rules
                    .iter()
                    .find(|(known, _)| *known == rule)
                    .map(|(_, emitter)| emitter)
                    .ok_or_else(|| failed(Code::InvariantViolation))?,
                None => &self.holds,
            };
            let request = ask(emitter, breach.scope, HoldReason::Breach, operator);
            state.place(emitter, request, now).map_err(full_table)?
        } else {
            let (emitter, reason, release) = match (request.source, request.reason) {
                (Engine::Strategy, _) => (&self.strategy_holds, HoldReason::Strategy, operator),
                _ if overdue_fee_account(request).is_some() => {
                    (&self.holds, HoldReason::FeeOverdue, operator)
                }
                (Engine::Data, Reason::Fault(code)) if code == hold_code(Cause::Stale) => {
                    (&self.data_holds, stale_reason(), ReleaseRule::Condition)
                }
                (_, Reason::Fault(code)) => (&self.holds, HoldReason::Finding(fault_number(code)), operator),
                _ => return Err(failed(Code::InvariantViolation)),
            };
            let request = ask(emitter, scope, reason, release);
            state.place(emitter, request, now).map_err(full_table)?
        };
        out.publish_hold(placed).map(drop).map_err(full)
    }

    /// Controls' check of a staged place command, on the state as the turn leaves it.
    pub(super) fn final_barrier(
        &mut self,
        received: &ReceivedInput,
        command: &Command,
        state: Read<'_, ControlsState>,
        views: &ControlsViews<'_, ProductionChain>,
        mut out: Out<'_>,
    ) -> Result<Verdict, TurnError> {
        let Some(clearance) = command.clearance() else {
            return Ok(Verdict::Permit);
        };
        let market = Market {
            calendar: &self.calendar,
            data: views.data.get(),
        };
        match state.get().recheck(clearance, market, received.now) {
            Ok(_) => Ok(Verdict::Permit),
            Err(refused) => {
                out.evidence(evidence_fact(refused.evidence, None))
                    .map_err(full)?;
                let expired = refused.evidence.decision == controls_engine::DecisionCode::CommandExpired;
                let code = if expired {
                    Code::CommandExpired
                } else {
                    Code::TradingHalted
                };
                Ok(Verdict::Refuse { code })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers the memory of taken commands is saved under: a change here is a change of the
    /// saved form, and needs a new version of it.
    #[test]
    fn the_saved_numbers_of_a_source_and_a_reason_are_pinned() {
        let sources = [
            (Engine::Validators, 0),
            (Engine::Data, 1),
            (Engine::Strategy, 2),
            (Engine::Risk, 3),
            (Engine::Controls, 4),
            (Engine::Execution, 5),
            (Engine::Portfolio, 6),
            (Engine::Kernel, 7),
        ];
        for (source, number) in sources {
            assert_eq!(source_number(source), number, "{source:?}");
        }
        let reasons = [
            (Reason::Strategy, 2, 0),
            (Reason::Startup, 3, 0),
            (Reason::Operator, 4, 0),
            (Reason::Shutdown, 5, 0),
            (Reason::Kill, 6, 0),
            (Reason::Breach { rule: None }, 8, 0),
            (Reason::Breach { rule: Some(4) }, 8, 5),
            (Reason::AuditLog, 9, 0),
            (Reason::SessionLost, 10, 0),
            (Reason::IngressGap, 11, 0),
            (
                Reason::Finding {
                    control: 3,
                    number: None,
                },
                7,
                3 << 17,
            ),
            (
                Reason::Finding {
                    control: 3,
                    number: Some(9),
                },
                7,
                (3 << 17) | 10,
            ),
        ];
        for (reason, kind, detail) in reasons {
            assert_eq!(reason_number(reason), ReasonNumber { kind, detail }, "{reason:?}");
        }
        // A fault's detail is the number the controls partition records the fault under.
        for (at, code) in Code::ALL.iter().enumerate() {
            let expected = ReasonNumber {
                kind: 1,
                detail: at as u64,
            };
            assert_eq!(reason_number(Reason::Fault(*code)), expected, "{code:?}");
        }
    }
}
