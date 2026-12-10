//! The mandatory preventative checks, made at both barriers, and the one place a
//! [`ClearedOrder`] is made.

#![expect(
    clippy::result_large_err,
    reason = "boxing would allocate; a refusal and the proof it returns are fixed-size"
)]

use std::time::Duration;

use clock::Timestamp;
use data_engine::DataState;
use ids::{PhaseId, StrategyTag};
use risk_engine::{Owner, PassedOrder, RiskScope};
use strategy_engine::Proposal;
use timers::Calendar;

use crate::approval::ApprovalSubject;
use crate::evidence::{DecisionCode, Evidence, EvidenceKind};
use crate::hold::{Hold, Reason, Restriction, TradingState};
use crate::register::Mandatory;
use crate::state::ControlsState;

/// The calendar and market data the checks read.
#[derive(Debug, Clone, Copy)]
pub struct Market<'a> {
    pub calendar: &'a Calendar,
    pub data: &'a DataState,
}

/// Why the checks refused, and the record of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("controls refused: {}", .evidence.decision.wire_name())]
pub struct Refused {
    pub evidence: Evidence,
}

/// What the first barrier permits in one phase of one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permission {
    /// [`TradingState::Active`] or [`TradingState::ReduceOnly`].
    pub trading: TradingState,
    /// No order may be submitted at or after this: the earlier of the entry interval's end and
    /// the cut-off.
    pub submit_before: Timestamp,
    pub epoch: u64,
}

/// An order that passed risk and then every one of controls' checks. It is moved, never copied,
/// and only [`ControlsState::clear`] makes one:
///
/// ```compile_fail,E0451
/// fn forge(proposal: strategy_engine::Proposal) -> controls_engine::ClearedOrder {
///     controls_engine::ClearedOrder {
///         proposal,
///         strategy: ids::StrategyTag(1),
///         generation: 0,
///         rule_version: 0,
///         reference_revision: 0,
///         reduces_exposure: true,
///         command_deadline: clock::Timestamp::from_unix_nanos(0),
///         epoch: 0,
///     }
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn twice(order: &controls_engine::ClearedOrder) -> controls_engine::ClearedOrder {
///     order.clone()
/// }
/// ```
///
/// Clearing consumes risk's proof:
///
/// ```compile_fail,E0382
/// fn reuse(
///     state: &mut controls_engine::ControlsState,
///     order: risk_engine::PassedOrder,
///     market: controls_engine::Market<'_>,
///     now: clock::Timestamp,
/// ) {
///     let ttl = std::time::Duration::from_secs(1);
///     let _ = state.clear(order, market, ttl, now);
///     let _ = order.reduces_exposure();
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a cleared order holds a reservation that only its terminal fact releases"]
pub struct ClearedOrder {
    proposal: Proposal,
    strategy: StrategyTag,
    generation: u64,
    rule_version: u32,
    reference_revision: u32,
    reduces_exposure: bool,
    command_deadline: Timestamp,
    epoch: u64,
}

impl ClearedOrder {
    #[must_use]
    pub fn proposal(&self) -> &Proposal {
        &self.proposal
    }
    #[must_use]
    pub fn strategy(&self) -> StrategyTag {
        self.strategy
    }
    /// The generation of the reservation behind the order.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }
    #[must_use]
    pub fn rule_version(&self) -> u32 {
        self.rule_version
    }
    #[must_use]
    pub fn reference_revision(&self) -> u32 {
        self.reference_revision
    }
    #[must_use]
    pub fn reduces_exposure(&self) -> bool {
        self.reduces_exposure
    }
    #[must_use]
    pub fn phase(&self) -> PhaseId {
        self.proposal.phase
    }
    /// The command must not be sent at or after this time.
    #[must_use]
    pub fn command_deadline(&self) -> Timestamp {
        self.command_deadline
    }
    /// The permission epoch it was cleared at.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    fn owner(&self) -> Owner {
        Owner {
            account: self.proposal.account,
            strategy: self.strategy,
            instrument: self.proposal.instrument,
        }
    }
}

/// What a check concerns.
pub(crate) struct Subject {
    pub(crate) owner: Owner,
    pub(crate) phase: PhaseId,
    pub(crate) reduces_exposure: bool,
}

/// The mandatory control that failed, its code and the hold that did it.
type Failure = (Mandatory, DecisionCode, Option<Hold>);

impl ControlsState {
    /// The first barrier: what `owner` may do in `phase` at `now`. Each phase is judged on its
    /// own, so a closed one does not hide an open one. A reduce-only hold still permits, as
    /// [`TradingState::ReduceOnly`].
    ///
    /// # Errors
    /// [`Refused`] with the first check that failed.
    pub fn permission(
        &self,
        owner: &Owner,
        phase: PhaseId,
        market: Market<'_>,
        now: Timestamp,
    ) -> Result<Permission, Refused> {
        let trading = match self.holds.strictest(owner) {
            Some(hold) if hold.restriction == Restriction::ReduceOnly => TradingState::ReduceOnly,
            _ => TradingState::Active,
        };
        // Which order will reduce is not known yet, and under reduce-only only a reduction can
        // follow, which may need no reference.
        let subject = Subject {
            owner: *owner,
            phase,
            reduces_exposure: trading == TradingState::ReduceOnly,
        };
        let submit_before = self
            .check(&subject, market, now)
            .map_err(|failure| self.refused(&subject, failure, now))?;
        Ok(Permission {
            trading,
            submit_before,
            epoch: self.holds.epoch(),
        })
    }

    /// The final barrier for a new order: consumes risk's proof of this turn and returns the
    /// cleared order, whose deadline is the earliest of the proposal's, the decision plus
    /// `command_ttl`, the end of the entry interval and the cut-off.
    ///
    /// An order whose approval policy is not satisfied is refused with
    /// [`DecisionCode::ApprovalRequired`] or [`DecisionCode::ActivationRequired`];
    /// [`Self::submit`] turns the first into a request.
    ///
    /// # Errors
    /// The proof back, so that its reservation can be resolved, with why.
    pub fn clear(
        &mut self,
        order: PassedOrder,
        market: Market<'_>,
        command_ttl: Duration,
        now: Timestamp,
    ) -> Result<(ClearedOrder, Evidence), (PassedOrder, Refused)> {
        let proposal = *order.proposal();
        let subject = Subject {
            owner: Owner {
                account: proposal.account,
                strategy: order.strategy(),
                instrument: proposal.instrument,
            },
            phase: order.phase(),
            reduces_exposure: order.reduces_exposure(),
        };
        let checked = if order.decided_at() == now
            && market.data.revision(&proposal.instrument) == Some(order.reference_revision())
        {
            self.check(&subject, market, now)
        } else {
            Err((Mandatory::Holds, DecisionCode::StaleProof, None))
        };
        let checked = checked.and_then(|submit_before| {
            let expires = i64::try_from(command_ttl.as_nanos())
                .ok()
                .and_then(|ttl| order.decided_at().unix_nanos().checked_add(ttl))
                .map_or(submit_before, Timestamp::from_unix_nanos);
            let deadline = proposal.deadline.min(expires).min(submit_before);
            if now >= deadline {
                Err((Mandatory::CommandDeadline, DecisionCode::CommandExpired, None))
            } else if let Some(missing) = self.approval_missing(
                &subject,
                &ApprovalSubject::Order {
                    proposal,
                    strategy: order.strategy(),
                    generation: order.generation(),
                },
                now,
            ) {
                Err((Mandatory::Approval, missing, None))
            } else {
                Ok(deadline)
            }
        });
        let command_deadline = match checked {
            Ok(deadline) => deadline,
            Err(failure) => {
                let mut refused = self.refused(&subject, failure, now);
                refused.evidence.rule_version = Some(order.rule_version());
                refused.evidence.reference_revision = Some(order.reference_revision());
                return Err((order, refused));
            }
        };
        let cleared = ClearedOrder {
            proposal,
            strategy: order.strategy(),
            generation: order.generation(),
            rule_version: order.rule_version(),
            reference_revision: order.reference_revision(),
            reduces_exposure: order.reduces_exposure(),
            command_deadline,
            epoch: self.holds.epoch(),
        };
        let evidence = self.passed(&cleared, now);
        Ok((cleared, evidence))
    }

    /// The final barrier again, for a cleared order whose command is about to leave the turn:
    /// the same checks on the current state, its approval included. An order that does not reduce exposure is also
    /// refused after any restrictive change since it was cleared.
    ///
    /// # Errors
    /// [`Refused`]; the command must not be sent.
    pub fn recheck(
        &self,
        order: &ClearedOrder,
        market: Market<'_>,
        now: Timestamp,
    ) -> Result<Evidence, Refused> {
        let subject = Subject {
            owner: order.owner(),
            phase: order.phase(),
            reduces_exposure: order.reduces_exposure,
        };
        let stale = market.data.revision(&order.proposal.instrument) != Some(order.reference_revision)
            || (!order.reduces_exposure && self.restricted_since(&subject.owner, order.epoch));
        self.check(&subject, market, now)
            .and_then(|_| {
                let approved = ApprovalSubject::Order {
                    proposal: order.proposal,
                    strategy: order.strategy,
                    generation: order.generation,
                };
                if now >= order.command_deadline {
                    Err((Mandatory::CommandDeadline, DecisionCode::CommandExpired, None))
                } else if stale {
                    Err((Mandatory::Holds, DecisionCode::StaleProof, None))
                } else if let Some(missing) = self.approval_missing(&subject, &approved, now) {
                    Err((Mandatory::Approval, missing, None))
                } else {
                    Ok(self.passed(order, now))
                }
            })
            .map_err(|failure| self.refused(&subject, failure, now))
    }

    /// Reconciliation, holds, calendar and session phase, then reference data, in that order.
    /// Returns the time before which an order may be submitted.
    fn check(&self, subject: &Subject, market: Market<'_>, now: Timestamp) -> Result<Timestamp, Failure> {
        if !self.startup.reconciled {
            return Err((Mandatory::StartupReconciliation, DecisionCode::Unreconciled, None));
        }
        if let Some(hold) = self.blocking_hold(&subject.owner, subject.reduces_exposure) {
            let code = match hold.restriction {
                Restriction::Halt => DecisionCode::Held,
                Restriction::ReduceOnly => DecisionCode::ReduceOnlyHeld,
            };
            return Err((Mandatory::Holds, code, Some(hold)));
        }
        let session = |code| (Mandatory::Session, code, None);
        let coverage = market.calendar.coverage();
        if now < coverage.start || now >= coverage.end {
            return Err(session(DecisionCode::CalendarUnavailable));
        }
        let record = market
            .calendar
            .phase_for(
                &subject.owner.account.venue(),
                &subject.owner.instrument,
                subject.phase,
            )
            .ok_or(session(DecisionCode::PhaseUnavailable))?;
        let intervals = record.intervals();
        if !record.admits_entry(now) {
            let cut_off = now >= intervals.cut_off && now < intervals.entry.end;
            return Err(session(if cut_off {
                DecisionCode::AuctionCutoff
            } else {
                DecisionCode::SessionUnavailable
            }));
        }
        // A proven reduction passes without a reference, as risk's does.
        if !subject.reduces_exposure && market.data.reference(&subject.owner.instrument, now).is_err() {
            return Err((Mandatory::ReferenceData, DecisionCode::DataUnusable, None));
        }
        Ok(intervals.entry.end.min(intervals.cut_off))
    }

    fn refused(&self, subject: &Subject, (control, decision, hold): Failure, now: Timestamp) -> Refused {
        let (control, version) = self
            .register
            .mandatory(control)
            .map_or(self.holds_control, |control| (control.id, control.version));
        Refused {
            evidence: Evidence {
                kind: EvidenceKind::Refusal,
                control,
                version,
                phase: Some(subject.phase),
                scope: hold.map_or(RiskScope::Instrument(subject.owner.instrument), |hold| {
                    hold.key.scope
                }),
                cause: hold.map(|hold| -> Reason { hold.key.reason }),
                decision,
                permission_epoch: self.holds.epoch(),
                rule_version: None,
                reference_revision: None,
                at: now,
            },
        }
    }

    fn passed(&self, order: &ClearedOrder, now: Timestamp) -> Evidence {
        Evidence {
            kind: EvidenceKind::Pass,
            control: self.holds_control.0,
            version: self.holds_control.1,
            phase: Some(order.phase()),
            scope: RiskScope::Instrument(order.proposal.instrument),
            cause: None,
            decision: DecisionCode::Permitted,
            permission_epoch: self.holds.epoch(),
            rule_version: Some(order.rule_version),
            reference_revision: Some(order.reference_revision),
            at: now,
        }
    }
}
