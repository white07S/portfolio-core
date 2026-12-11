//! Running the detectors: their preallocated state, their timers and what controls does with each
//! finding.

use std::sync::Arc;
use std::time::Duration;

use clock::Timestamp;
use data_engine::DataState;
use risk_engine::RiskScope;
use rust_decimal::Decimal;

use crate::approval::ApprovalRecord;
use crate::comparison::Comparison;
use crate::detector::{Context, Entry, Fact, Finding, Findings, Outcome, ScopedData, Severity};
use crate::evidence::{DecisionCode, Evidence, EvidenceKind};
use crate::hold::{Hold, HoldChange, HoldKey, HoldRequest, Reason, ReleaseRule, Restriction, Source};
use crate::register::ControlId;
use crate::state::{ControlsState, FindingId, LastRun, PlaceError, RunResult};

/// A finding as controls records it. Every occurrence is one, also of a hold already in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindingRecord {
    pub id: FindingId,
    pub control: ControlId,
    pub version: u32,
    pub scope: RiskScope,
    pub severity: Severity,
    /// Why, as the reason of the hold it asks for: [`Reason::Finding`] with the detector's own
    /// number, or [`Reason::TimerLate`].
    pub cause: Reason,
    pub restriction: Restriction,
    /// The values observed, `None` where one was missing, and the limit they were judged against.
    /// For a late timer, the lateness and the allowed lateness in nanoseconds.
    pub observed: [Option<Decimal>; 2],
    pub limit: Option<Decimal>,
    /// What was compared, when the finding is about a pair of bars.
    pub comparison: Option<Comparison>,
    pub at: Timestamp,
}

/// What controls publishes from detectors and approvals. The composition implements it over its
/// own bus.
pub trait Output {
    type Error;

    fn finding(&mut self, record: FindingRecord) -> Result<(), Self::Error>;
    /// A hold was placed, updated or released.
    fn hold_changed(&mut self, change: HoldChange, evidence: Evidence) -> Result<(), Self::Error>;
    /// A request for approval, or what became of one.
    fn approval(&mut self, record: ApprovalRecord, evidence: Evidence) -> Result<(), Self::Error>;
    /// A decision that was not accepted and changed no request.
    fn refused(&mut self, evidence: Evidence) -> Result<(), Self::Error>;
    /// Arm the timer of the control `control`, a detector or the approval control, at `deadline`.
    fn schedule_timer(&mut self, control: ControlId, deadline: Timestamp) -> Result<(), Self::Error>;
}

/// Why an evaluation could not be completed. Every one rolls the turn back.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WatchError<E> {
    #[error("no detector has this id")]
    Unregistered,
    #[error("detector {} failed", .0.0)]
    Fault(ControlId),
    #[error("detector {} asked for more than it is registered for", .0.0)]
    NotAllowed(ControlId),
    #[error("a timer fired that the detector did not arm")]
    UnknownTimer,
    #[error(transparent)]
    Hold(PlaceError),
    #[error("a finding number or a deadline cannot advance")]
    Exhausted,
    #[error("the output failed")]
    Output(E),
}

/// What one detector keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectorSlot {
    pub state_schema_version: u32,
    pub state: Vec<u8>,
    pub armed: Option<Timestamp>,
}

fn deadline<E>(now: Timestamp, entry: &Entry) -> Result<Option<Timestamp>, WatchError<E>> {
    entry
        .period
        .map(|period| {
            i64::try_from(period.as_nanos())
                .ok()
                .and_then(|period| now.unix_nanos().checked_add(period))
                .map(Timestamp::from_unix_nanos)
                .ok_or(WatchError::Exhausted)
        })
        .transpose()
}

fn context<'a>(entry: &'a Entry, data: &'a DataState, now: Timestamp) -> Context<'a> {
    Context {
        now,
        parameters: &entry.parameters,
        scopes: &entry.scopes,
        data: ScopedData::new(data, &entry.scopes),
    }
}

/// The deadline a detector without a period asks for.
fn own_deadline<E>(
    entry: &Entry,
    data: &DataState,
    now: Timestamp,
    state: &mut [u8],
) -> Result<Option<Timestamp>, WatchError<E>> {
    if entry.period.is_some() {
        return Ok(None);
    }
    entry
        .code
        .deadline(&context(entry, data, now), state)
        .map_err(|_| WatchError::Fault(entry.control))
}

impl ControlsState {
    /// Arms the timer of every detector that has a period or a deadline and none armed. Call it
    /// at the first barrier; it does nothing once they run.
    ///
    /// # Errors
    /// [`WatchError`]; the turn is rolled back.
    pub fn arm_detectors<O: Output>(
        &mut self,
        data: &DataState,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        for (at, entry) in self.detectors.entries().iter().enumerate() {
            let Some(slot) = self.slots.get_mut(at) else {
                continue;
            };
            if slot.armed.is_some() {
                continue;
            }
            let next = match deadline(now, entry)? {
                Some(next) => Some(next),
                None => own_deadline(entry, data, now, &mut slot.state)?,
            };
            if let Some(next) = next {
                out.schedule_timer(entry.control, next)
                    .map_err(WatchError::Output)?;
                slot.armed = Some(next);
            }
        }
        Ok(())
    }

    /// Gives `fact` to every detector that subscribed to it and whose scopes it concerns, in
    /// ascending id order, and applies what they find. A timer firing goes to its owner through
    /// [`Self::fire_detector`] instead.
    ///
    /// # Errors
    /// [`WatchError`]; the turn is rolled back.
    pub fn observe<O: Output>(
        &mut self,
        fact: Fact<'_>,
        data: &DataState,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let Some(kind) = fact.kind() else {
            return Err(WatchError::UnknownTimer);
        };
        let detectors = Arc::clone(&self.detectors);
        for (at, entry) in detectors.entries().iter().enumerate() {
            if entry.subscriptions & kind.bit() != 0 && fact.is_in(&entry.scopes) {
                self.evaluate(at, entry, fact, data, now, out)?;
            }
        }
        Ok(())
    }

    /// The timer of `control`, suspended by a failed turn, is armed again at `deadline`: that is
    /// the firing to accept from now on. `approvals` says that `control` is the approval control.
    pub fn timer_rearmed(&mut self, control: ControlId, approvals: bool, deadline: Timestamp) {
        if approvals {
            self.approvals.armed = Some(deadline);
        } else if let Some(slot) = self
            .detectors
            .position(control)
            .and_then(|at| self.slots.get_mut(at))
        {
            slot.armed = Some(deadline);
        }
    }

    /// The timer of detector `control` fired. A firing later than the configured lateness is
    /// also a critical finding of that detector, which halts the node until an operator releases
    /// it. The timer is rearmed one period from `now`.
    ///
    /// # Errors
    /// [`WatchError`]; the turn is rolled back.
    pub fn fire_detector<O: Output>(
        &mut self,
        control: ControlId,
        scheduled_at: Timestamp,
        data: &DataState,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let detectors = Arc::clone(&self.detectors);
        let at = detectors.position(control).ok_or(WatchError::Unregistered)?;
        let entry = detectors.entries().get(at).ok_or(WatchError::Unregistered)?;
        let slot = self.slots.get_mut(at).ok_or(WatchError::Unregistered)?;
        if slot.armed != Some(scheduled_at) {
            return Err(WatchError::UnknownTimer);
        }
        slot.armed = deadline(now, entry)?;
        if let Some(next) = slot.armed {
            out.schedule_timer(control, next).map_err(WatchError::Output)?;
        }
        let (late, allowed) = (now.since(scheduled_at), detectors.lateness());
        if late > allowed {
            let nanos = |duration: Duration| i64::try_from(duration.as_nanos()).ok().map(Decimal::from);
            let record = FindingRecord {
                id: self.take_finding_id()?,
                control,
                version: entry.version,
                scope: RiskScope::Node,
                severity: Severity::Critical,
                cause: Reason::TimerLate,
                restriction: Restriction::Halt,
                observed: [nanos(late), None],
                limit: nanos(allowed),
                comparison: None,
                at: now,
            };
            self.publish_finding(entry, record, ReleaseRule::Operator, out)?;
            if let Some(position) = self.register.position(control)
                && let Some(run) = self.last_runs.get_mut(position)
            {
                run.finding = Some(record.id);
            }
        }
        self.evaluate(at, entry, Fact::Timer { scheduled_at }, data, now, out)
    }

    fn evaluate<O: Output>(
        &mut self,
        at: usize,
        entry: &Entry,
        fact: Fact<'_>,
        data: &DataState,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let slot = self.slots.get_mut(at).ok_or(WatchError::Unregistered)?;
        let context = context(entry, data, now);
        let mut findings = Findings::new(&mut self.outcomes, entry.max_findings);
        let result = entry
            .code
            .evaluate(&context, fact, &mut slot.state, &mut findings);
        if findings.is_full() || result.is_err() {
            return Err(WatchError::Fault(entry.control));
        }
        if let Some(next) = own_deadline(entry, data, now, &mut slot.state)?
            && slot.armed != Some(next)
        {
            out.schedule_timer(entry.control, next)
                .map_err(WatchError::Output)?;
            slot.armed = Some(next);
        }
        let mut found = None;
        // By index: applying an outcome borrows the whole state.
        let mut next = 0;
        while let Some(outcome) = self.outcomes.get(next).copied() {
            next = next.saturating_add(1);
            match outcome {
                Outcome::Found(finding) => found = Some(self.apply_finding(entry, finding, now, out)?),
                Outcome::ConditionCleared { scope, reason } => {
                    self.apply_cleared(entry, scope, reason, now, out)?;
                }
            }
        }
        let standing = self
            .holds
            .iter()
            .any(|hold| hold.key.source == Source::Control(entry.control));
        if let Some(position) = self.register.position(entry.control)
            && let Some(run) = self.last_runs.get_mut(position)
        {
            *run = LastRun {
                at: Some(now),
                // A pass is not recorded while a hold of this detector stands: it may be about
                // another scope than the one just evaluated.
                result: Some(if found.is_some() || standing {
                    RunResult::Finding
                } else {
                    RunResult::Pass
                }),
                finding: found.or(run.finding),
            };
        }
        Ok(())
    }

    fn apply_finding<O: Output>(
        &mut self,
        entry: &Entry,
        finding: Finding,
        now: Timestamp,
        out: &mut O,
    ) -> Result<FindingId, WatchError<O::Error>> {
        let in_scope = entry
            .scopes
            .iter()
            .any(|scope| *scope == RiskScope::Node || *scope == finding.scope);
        if !in_scope || finding.restriction > entry.restriction {
            return Err(WatchError::NotAllowed(entry.control));
        }
        let record = FindingRecord {
            id: self.take_finding_id()?,
            control: entry.control,
            version: entry.version,
            scope: finding.scope,
            severity: finding.severity,
            cause: Reason::Finding(finding.reason),
            restriction: finding.restriction,
            observed: finding.observed,
            limit: finding.limit,
            comparison: finding.comparison,
            at: now,
        };
        self.publish_finding(entry, record, entry.release, out)?;
        Ok(record.id)
    }

    fn take_finding_id<E>(&mut self) -> Result<FindingId, WatchError<E>> {
        let id = FindingId(self.next_finding);
        self.next_finding = self.next_finding.checked_add(1).ok_or(WatchError::Exhausted)?;
        Ok(id)
    }

    /// Places the hold a finding asks for and publishes the finding, the change and its evidence.
    fn publish_finding<O: Output>(
        &mut self,
        entry: &Entry,
        record: FindingRecord,
        release: ReleaseRule,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let request = HoldRequest {
            key: HoldKey {
                source: Source::Control(record.control),
                scope: record.scope,
                reason: record.cause,
            },
            restriction: record.restriction,
            release,
        };
        let change = self.holds.place(request, record.at).map_err(WatchError::Hold)?;
        out.finding(record).map_err(WatchError::Output)?;
        let evidence = self.detector_evidence(entry, &change.hold, record.at);
        out.hold_changed(change, evidence).map_err(WatchError::Output)
    }

    /// Releases the condition hold of exactly this scope and reason, if there is one. An
    /// operator's release rule is left alone.
    fn apply_cleared<O: Output>(
        &mut self,
        entry: &Entry,
        scope: RiskScope,
        reason: u16,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let key = HoldKey {
            source: Source::Control(entry.control),
            scope,
            reason: Reason::Finding(reason),
        };
        let Some(id) = self
            .holds
            .iter()
            .find(|hold| hold.key == key && hold.release == ReleaseRule::Condition)
            .map(|hold| hold.id)
        else {
            return Ok(());
        };
        if let Some(change) = self.holds.remove(id) {
            let evidence = Evidence {
                kind: EvidenceKind::Release,
                decision: DecisionCode::ConditionCleared,
                ..self.detector_evidence(entry, &change.hold, now)
            };
            out.hold_changed(change, evidence).map_err(WatchError::Output)?;
        }
        Ok(())
    }

    /// Places the audit log's hold while `healthy` is false and releases it when it is true:
    /// the holds control's node-wide halt, for an audit log that is stopped, fails its chain
    /// check or is too far behind. It needs no emitter, register entry or setting beyond the
    /// holds control every partition has, so configuration cannot take it away, and nothing
    /// else releases it. Give it only readings of the audit log's own monitor.
    ///
    /// # Errors
    /// [`WatchError`]: no free hold slot, a counter that cannot advance or the output's error.
    /// Discard the turn.
    pub fn audit_log<O: Output>(
        &mut self,
        healthy: bool,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let (control, version) = self.holds_control;
        let key = HoldKey {
            source: Source::Control(control),
            scope: RiskScope::Node,
            reason: Reason::AuditLog,
        };
        let (change, kind, decision) = if healthy {
            let held = self.holds.iter().find(|hold| hold.key == key).map(|hold| hold.id);
            let Some(change) = held.and_then(|id| self.holds.remove(id)) else {
                return Ok(());
            };
            (change, EvidenceKind::Release, DecisionCode::ConditionCleared)
        } else {
            let request = HoldRequest {
                key,
                restriction: Restriction::Halt,
                release: ReleaseRule::Condition,
            };
            let change = self.holds.place(request, now).map_err(WatchError::Hold)?;
            (change, EvidenceKind::Finding, DecisionCode::FindingRaised)
        };
        let evidence = Evidence {
            kind,
            control,
            version,
            phase: None,
            scope: RiskScope::Node,
            cause: Some(Reason::AuditLog),
            decision,
            permission_epoch: self.holds.epoch(),
            rule_version: None,
            reference_revision: None,
            at: now,
        };
        out.hold_changed(change, evidence).map_err(WatchError::Output)
    }

    fn detector_evidence(&self, entry: &Entry, hold: &Hold, now: Timestamp) -> Evidence {
        Evidence {
            kind: EvidenceKind::Finding,
            control: entry.control,
            version: entry.version,
            phase: None,
            scope: hold.key.scope,
            cause: Some(hold.key.reason),
            decision: DecisionCode::FindingRaised,
            permission_epoch: self.holds.epoch(),
            rule_version: None,
            reference_revision: None,
            at: now,
        }
    }
}
