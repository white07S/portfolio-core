//! Controls in the production chain: its inputs and facts, clearance, the holds the other engines
//! ask for, an operator's release and the final barrier.

use cache::{Read, Write};
use clock::Timestamp;
use contracts::ClientOrderId;
use controls_engine::{
    ControlsState, Emitter, Fact as Seen, HoldId, Market, OrderFact, PlaceError, Reason as HoldReason,
    ReleaseDecision, ReleaseRule, Restriction as HoldRestriction, Source, StartupPrerequisite, SubmitError,
    WatchError,
};
use execution_engine::Command;
use portfolio_engine::PortfolioState;
use risk_engine::{Owner, RiskScope, RiskState};
use strategy_engine::Strategy;

use super::trading::full;
use super::{Cleared, Passed, Production, ProductionChain, command_ttl, failed, with_books};
use crate::controls::{change, evidence_fact, fault_number};
use crate::{
    AUDIT_LOG_VENUE, BookAccounting, Code, ControlsEmitter, ControlsViews, Correlation, DataFact, Engine,
    Event, Fact, HoldRequest, Input, LifecycleInput, OperatorCommand, OperatorInput, Reason, ReceivedInput,
    Restriction, StandingLimits, TurnError, VenueFact, Verdict, approval_decision, audit_log_health,
    breach_hold, controls_timer_owner, overdue_fee_account, risk_scope, submit_code,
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

/// Which engine's request made a hold of `source`.
fn engine_of(source: Source) -> Engine {
    match source {
        Source::Control(_) | Source::Operator => Engine::Controls,
        Source::Limit(_) => Engine::Risk,
        Source::Strategy => Engine::Strategy,
        Source::Kernel => Engine::Kernel,
    }
}

fn released(decision: ReleaseDecision, out: &mut Out<'_>) -> Result<(), TurnError> {
    let cause = decision
        .result
        .ok()
        .map(change)
        .map(|changed| {
            out.hold_changed(changed)?;
            Ok(changed.hold.reason)
        })
        .transpose()
        .map_err(full)?;
    out.evidence(evidence_fact(decision.evidence, cause))
        .map_err(full)
}

/// Whether the books of every account agree with a report that is still good.
fn reconciled(portfolio: &PortfolioState) -> bool {
    portfolio
        .books()
        .all(|book| portfolio.reconciled_since(book.scope(), Timestamp::from_unix_nanos(i64::MIN)))
}

impl<S: Strategy> Production<S> {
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
            Event::Input(Input::Operator(input)) => self.operator(*input, now, state, views, &mut out),
            Event::Input(Input::Approval(approval)) => state
                .decide_approval(&approval_decision(approval), now, &mut out)
                .map_err(watch_failure),
            Event::Input(Input::Venue(VenueFact::SessionStatus { venue, connected })) => {
                if venue.as_str() != AUDIT_LOG_VENUE {
                    state.record_startup(StartupPrerequisite::SessionUsable, *connected);
                    return Ok(());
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
            Fact::Data(DataFact::Admitted(admitted)) => see(state, Seen::Data(admitted), out),
            Fact::Data(DataFact::Quality(quality)) => see(state, Seen::Quality(quality), out),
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
                    .find(|hold| {
                        let kept = change(controls_engine::HoldChange {
                            kind: controls_engine::ChangeKind::Placed,
                            hold: **hold,
                            state: controls_engine::TradingState::Halted,
                        });
                        kept.hold == changed.hold
                    })
                    .copied();
                match hold {
                    Some(hold) => see(state, Seen::Control(&hold), out),
                    None => Ok(()),
                }
            }
            Fact::Data(_)
            | Fact::Rejected(_)
            | Fact::Breach { .. }
            | Fact::Fee(_)
            | Fact::Movement(_)
            | Fact::AccountingRefused(_)
            | Fact::BookReport(_)
            | Fact::BookDifference(_)
            | Fact::TimerScheduled(_)
            | Fact::TimerCancelled(_)
            | Fact::Command { .. }
            | Fact::Reconciliation { .. }
            | Fact::Finding(_)
            | Fact::Evidence(_)
            | Fact::Approval(_)
            | Fact::VenueQuery(_)
            | Fact::ReportPending { .. }
            | Fact::Sweep { .. } => Ok(()),
        }
    }

    fn operator(
        &mut self,
        input: OperatorInput,
        now: Timestamp,
        state: &mut ControlsState,
        views: &ControlsViews<'_, ProductionChain>,
        out: &mut Out<'_>,
    ) -> Result<(), TurnError> {
        match input.command {
            OperatorCommand::Halt { scope } => {
                match state.place_by_operator(risk_scope(scope), HoldRestriction::Halt, input.principal, now)
                {
                    Ok(placed) => out.hold_changed(change(placed)).map_err(full),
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
            OperatorCommand::ReleaseHold { source, scope } => {
                let scope = risk_scope(scope);
                self.held.clear();
                // One slot for every hold the state can have.
                self.held.extend(
                    state
                        .holds()
                        .filter(|hold| engine_of(hold.key.source()) == source && hold.key.scope() == scope)
                        .map(|hold| hold.id),
                );
                for at in 0..self.held.len() {
                    if let Some(id) = self.held.get(at).copied() {
                        self.release(id, input, now, state, views, out)?;
                    }
                }
                Ok(())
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
        let Some(reason) = state
            .holds()
            .find(|hold| hold.id == id)
            .map(|hold| hold.key.reason())
        else {
            return Ok(());
        };
        let principal = input.principal;
        let portfolio = views.portfolio.get();
        let decision = match reason {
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
                // An enabled audit log that is not watched, or is unhealthy, refuses activation.
                let watched = !state
                    .holds()
                    .any(|hold| hold.key.reason() == HoldReason::AuditLog);
                state.record_startup(StartupPrerequisite::Reconciliation, reconciled(portfolio));
                state.record_startup(StartupPrerequisite::DataUsable, usable);
                state.record_startup(StartupPrerequisite::ActivationApproved, watched);
                state.release_by_operator(id, principal, now)
            }
            HoldReason::Fault(_) => {
                use controls_engine::FaultPrerequisite as Needed;
                let resumed = !views.kernel.get().timers.iter().any(|entry| entry.suspended);
                state.record_fault(Needed::Reconciliation, reconciled(portfolio));
                // The operator who releases attests that the failed inputs were dealt with.
                state.record_fault(Needed::InputsResolved, true);
                state.record_fault(Needed::TimersResumed, resumed);
                state.release_by_operator(id, principal, now)
            }
            HoldReason::Operator
            | HoldReason::Strategy
            | HoldReason::Shutdown
            | HoldReason::Finding(_)
            | HoldReason::TimerLate
            | HoldReason::AuditLog => state.release_by_operator(id, principal, now),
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
                    let changed = crate::ControlsState::apply_fault_hold(state, code, now);
                    return out.hold_changed(changed).map_err(full);
                }
                Reason::Startup | Reason::Shutdown => state.apply_startup_hold(now).map_err(exhausted)?,
                Reason::Strategy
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
            let (emitter, reason) = match (request.source, request.reason) {
                (Engine::Strategy, _) => (&self.strategy_holds, HoldReason::Strategy),
                _ if overdue_fee_account(request).is_some() => (&self.holds, HoldReason::FeeOverdue),
                (_, Reason::Fault(code)) => (&self.holds, HoldReason::Finding(fault_number(code))),
                _ => return Err(failed(Code::InvariantViolation)),
            };
            let request = ask(emitter, scope, reason, operator);
            state.place(emitter, request, now).map_err(full_table)?
        };
        out.hold_changed(change(placed)).map_err(full)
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
