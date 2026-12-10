//! Discretionary approval: the policy of each scope, the durable requests with their expiry and
//! the decisions made on them. Mandatory holds and checks apply whatever the policy says.

#![expect(
    clippy::result_large_err,
    reason = "boxing would allocate; a refusal and the proof it returns are fixed-size"
)]

use std::io::Write as _;
use std::time::Duration;

use clock::Timestamp;
use contracts::OrderSide;
use ids::{ClientOrderId, CommandId, InstrumentId, PhaseId, PrincipalTag, StrategyTag};
use money::{Price, Quantity};
use risk_engine::{Owner, PassedOrder, RiskScope};
use strategy_engine::Proposal;

use crate::barrier::{ClearedOrder, Market, Refused, Subject};
use crate::detector::Severity;
use crate::evidence::{DecisionCode, Evidence, EvidenceKind};
use crate::hold::{HoldKey, HoldRequest, Reason, ReleaseRule, Restriction, Source};
use crate::register::Mandatory;
use crate::state::{ControlsState, FindingId};
use crate::watch::{FindingRecord, Output, WatchError};

/// The reason number of the hold two contradicting decisions place.
pub const CONFLICTING_DECISIONS: u16 = 1;

/// What a scope asks for before an order of it may be sent, from the least to the most strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ApprovalPolicy {
    /// No approval.
    None,
    /// One approval of the current permission epoch, until it expires.
    EachActivation,
    /// One approval of each order.
    EachOrder,
}

/// The policy of one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalRule {
    pub scope: RiskScope,
    pub policy: ApprovalPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidApprovals {
    #[error("controls.approval_policy lists a scope twice")]
    DuplicateScope,
    #[error("controls.approval_ttl must be above zero where approval is enabled")]
    NoTtl,
    #[error("controls.capacity.approvals must be above zero where approval is enabled")]
    NoCapacity,
}

/// The approval settings of a node. An order that no rule covers is approved each time, and
/// where rules overlap the strictest applies. The default asks for each order's approval and has
/// no room for a request, so it clears nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Approvals {
    rules: Vec<ApprovalRule>,
    ttl: Duration,
    capacity: usize,
}

impl Approvals {
    /// `ttl` is how long a request, and an activation it grants, lasts; `capacity` is the most
    /// requests remembered at once, decided ones included until they expire.
    ///
    /// # Errors
    /// A scope listed twice, or, where some order can need approval, a zero `ttl` or `capacity`.
    pub fn new(rules: Vec<ApprovalRule>, ttl: Duration, capacity: usize) -> Result<Self, InvalidApprovals> {
        for (at, rule) in rules.iter().enumerate() {
            if rules.iter().take(at).any(|other| other.scope == rule.scope) {
                return Err(InvalidApprovals::DuplicateScope);
            }
        }
        let off = rules.iter().any(|rule| rule.scope == RiskScope::Node)
            && rules.iter().all(|rule| rule.policy == ApprovalPolicy::None);
        if !off && ttl.is_zero() {
            return Err(InvalidApprovals::NoTtl);
        }
        if !off && capacity == 0 {
            return Err(InvalidApprovals::NoCapacity);
        }
        Ok(Self { rules, ttl, capacity })
    }

    /// No order needs approval.
    #[must_use]
    pub fn none() -> Self {
        Self {
            rules: vec![ApprovalRule {
                scope: RiskScope::Node,
                policy: ApprovalPolicy::None,
            }],
            ttl: Duration::ZERO,
            capacity: 0,
        }
    }

    /// The strictest policy of the rules covering `owner`.
    #[must_use]
    pub fn policy(&self, owner: &Owner) -> ApprovalPolicy {
        self.rules
            .iter()
            .filter(|rule| owner.is_in(rule.scope))
            .map(|rule| rule.policy)
            .max()
            .unwrap_or(ApprovalPolicy::EachOrder)
    }

    /// The scopes that need an activation.
    fn activations(&self) -> impl Iterator<Item = RiskScope> + '_ {
        self.rules
            .iter()
            .filter(|rule| rule.policy == ApprovalPolicy::EachActivation)
            .map(|rule| rule.scope)
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }
}

/// An order that passed risk and every check and now waits for an approval. It is moved, never
/// copied, and only [`ControlsState::submit`] makes one, consuming risk's proof. It carries no
/// permission to send:
///
/// ```compile_fail,E0308
/// fn send(order: controls_engine::AwaitingOrder) -> controls_engine::ClearedOrder {
///     order
/// }
/// ```
///
/// ```compile_fail,E0451
/// fn forge(proposal: strategy_engine::Proposal) -> controls_engine::AwaitingOrder {
///     controls_engine::AwaitingOrder {
///         proposal,
///         strategy: ids::StrategyTag(1),
///         generation: 0,
///         rule_version: 0,
///         reference_revision: 0,
///         epoch: 0,
///     }
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn twice(order: &controls_engine::AwaitingOrder) -> controls_engine::AwaitingOrder {
///     order.clone()
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a waiting order holds a reservation that only its terminal fact releases"]
pub struct AwaitingOrder {
    proposal: Proposal,
    strategy: StrategyTag,
    generation: u64,
    rule_version: u32,
    reference_revision: u32,
    epoch: u64,
}

impl AwaitingOrder {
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
    /// The permission epoch the request was made at.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

/// What [`ControlsState::submit`] did with a passed order.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "both hold a reservation that only a terminal fact releases"]
pub enum Submitted {
    /// It may be staged.
    Cleared(ClearedOrder),
    /// A request is outstanding; record the order as waiting.
    Awaiting(AwaitingOrder),
}

/// Why a passed order was not taken. The proof comes back, so that its reservation can be
/// resolved.
#[derive(Debug, thiserror::Error)]
pub enum SubmitError<E: std::error::Error> {
    #[error(transparent)]
    Refused(Refused),
    /// No room for another request. Discard the turn.
    #[error("the approval table is full")]
    Full,
    #[error("the output failed: {0}")]
    Output(E),
}

/// What [`ControlsState::submit`] gives: what it did, or the proof back with why not.
pub type Submission<E> = Result<(Submitted, Evidence), (PassedOrder, SubmitError<E>)>;

/// What a request is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "boxing would allocate; the table is sized at construction"
)]
pub enum ApprovalSubject {
    /// One order, as it was proposed; no other price or size is approved by the answer.
    Order {
        proposal: Proposal,
        strategy: StrategyTag,
        /// The reservation behind it, which a later check uses again.
        generation: u64,
    },
    /// The activation of one scope.
    Activation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    /// No decision in time.
    Expired,
    /// A restrictive hold, a failed recheck or the order's own end overtook it.
    Withdrawn,
}

/// One request and what became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalEntry {
    /// Unique per node; [`approval_request_id`] is the id a decision names.
    pub number: u64,
    /// The scope a decision names.
    pub scope: RiskScope,
    pub subject: ApprovalSubject,
    /// The permission epoch it binds.
    pub epoch: u64,
    /// A decision at or after this is too late; an approval or activation granted ends here.
    pub expires_at: Timestamp,
    pub status: ApprovalStatus,
}

/// The request id of the request `number`.
#[must_use]
pub fn approval_request_id(number: u64) -> Option<CommandId> {
    // Written on the stack: at most 29 characters, which a command id always takes.
    let mut text = [0_u8; 29];
    let mut rest = text.as_mut_slice();
    write!(rest, "approval-{number}").ok()?;
    let left = rest.len();
    let written = text.get(..text.len().saturating_sub(left))?;
    CommandId::new(std::str::from_utf8(written).ok()?).ok()
}

/// What controls publishes about one request: the request itself while [`ApprovalStatus::Pending`],
/// then what became of it. The order's terms are there for the approver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalRecord {
    pub request_id: CommandId,
    pub scope: RiskScope,
    /// `None` for an activation.
    pub order: Option<ApprovalTerms>,
    pub status: ApprovalStatus,
    pub epoch: u64,
    pub expires_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalTerms {
    pub client_order_id: ClientOrderId,
    pub account: orders::Scope,
    pub instrument: InstrumentId,
    pub side: OrderSide,
    pub quantity: Quantity,
    pub limit: Price,
    pub phase: PhaseId,
}

/// A decision as the approvals port authenticated it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalDecision {
    pub request_id: CommandId,
    pub approved: bool,
    pub scope: RiskScope,
    pub principal: PrincipalTag,
    /// The decision is void from this time; it can only shorten what the request allows.
    pub expires_at: Timestamp,
}

/// The requests in force, in a table made at construction.
#[derive(Debug)]
pub(crate) struct ApprovalBook {
    pub(crate) slots: Vec<Option<ApprovalEntry>>,
    pub(crate) next: u64,
    /// The deadline the expiry timer is armed for.
    pub(crate) armed: Option<Timestamp>,
}

impl ApprovalBook {
    pub(crate) fn with_slots(capacity: usize) -> Option<Self> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(capacity).ok()?;
        slots.resize(capacity, None);
        Some(Self {
            slots,
            next: 0,
            armed: None,
        })
    }

    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.slots.clone_from(&source.slots);
        self.next = source.next;
        self.armed = source.armed;
    }

    fn entries(&self) -> impl Iterator<Item = &ApprovalEntry> {
        self.slots.iter().flatten()
    }
}

fn record(entry: &ApprovalEntry) -> Option<ApprovalRecord> {
    Some(ApprovalRecord {
        request_id: approval_request_id(entry.number)?,
        scope: entry.scope,
        order: match entry.subject {
            ApprovalSubject::Order { proposal, .. } => Some(ApprovalTerms {
                client_order_id: proposal.client_order_id,
                account: proposal.account,
                instrument: proposal.instrument,
                side: proposal.side,
                quantity: proposal.quantity,
                limit: proposal.limit,
                phase: proposal.phase,
            }),
            ApprovalSubject::Activation => None,
        },
        status: entry.status,
        epoch: entry.epoch,
        expires_at: entry.expires_at,
    })
}

/// Whose order the request is for; `None` for an activation.
fn owners(entry: &ApprovalEntry) -> Option<Owner> {
    match entry.subject {
        ApprovalSubject::Order {
            proposal, strategy, ..
        } => Some(Owner {
            account: proposal.account,
            strategy,
            instrument: proposal.instrument,
        }),
        ApprovalSubject::Activation => None,
    }
}

impl ControlsState {
    /// Every request remembered, in table order.
    pub fn approvals(&self) -> impl Iterator<Item = &ApprovalEntry> {
        self.approvals.entries()
    }

    /// The request still open for the order `id`, pending or approved.
    #[must_use]
    pub fn approval_of(&self, id: ClientOrderId) -> Option<&ApprovalEntry> {
        self.approvals.entries().find(|entry| {
            matches!(entry.subject, ApprovalSubject::Order { proposal, .. }
                if proposal.client_order_id == id)
                && matches!(entry.status, ApprovalStatus::Pending | ApprovalStatus::Approved)
        })
    }

    /// Takes one passed order through the final barrier or into a wait: [`Self::clear`], and
    /// where that finds only an approval missing, a request that consumes the proof. For an order
    /// whose approval was already given, it is the fresh pass of risk's recheck, and a refusal
    /// withdraws the request so that the waiting order is closed.
    ///
    /// # Errors
    /// The proof back with why; see [`SubmitError`].
    pub fn submit<O: Output>(
        &mut self,
        order: PassedOrder,
        market: Market<'_>,
        command_ttl: Duration,
        now: Timestamp,
        out: &mut O,
    ) -> Submission<O::Error>
    where
        O::Error: std::error::Error,
    {
        let id = order.proposal().client_order_id;
        let waiting = self.approval_of(id).copied();
        let (order, refused) = match self.clear(order, market, command_ttl, now) {
            Ok((cleared, evidence)) => return Ok((Submitted::Cleared(cleared), evidence)),
            Err(refused) => refused,
        };
        if let Some(entry) = waiting {
            let error = match self.withdraw(entry, now, out) {
                Ok(()) => SubmitError::Refused(refused),
                Err(error) => SubmitError::Output(error),
            };
            return Err((order, error));
        }
        let decision = refused.evidence.decision;
        if decision == DecisionCode::ActivationRequired {
            let proposal = order.proposal();
            let owner = Owner {
                account: proposal.account,
                strategy: order.strategy(),
                instrument: proposal.instrument,
            };
            if let Err(error) = self.request_activations(Some(&owner), now, out) {
                return Err((order, error));
            }
        }
        if decision != DecisionCode::ApprovalRequired {
            return Err((order, SubmitError::Refused(refused)));
        }
        let proposal = *order.proposal();
        let expires_at = self.expiry(now).min(proposal.deadline);
        let subject = ApprovalSubject::Order {
            proposal,
            strategy: order.strategy(),
            generation: order.generation(),
        };
        let entry = match self.open(
            RiskScope::Account(proposal.account),
            subject,
            expires_at,
            now,
            out,
        ) {
            Ok(entry) => entry,
            Err(error) => return Err((order, error)),
        };
        if let Err(error) = self.arm_approvals(now, out) {
            return Err((order, SubmitError::Output(error)));
        }
        let awaiting = AwaitingOrder {
            proposal,
            strategy: order.strategy(),
            generation: order.generation(),
            rule_version: order.rule_version(),
            reference_revision: order.reference_revision(),
            epoch: entry.epoch,
        };
        let evidence = self.approval_evidence(&entry, DecisionCode::ApprovalRequired, now);
        Ok((Submitted::Awaiting(awaiting), evidence))
    }

    /// What of the policy the order of `subject` still lacks: nothing, or why it may not be
    /// sent. `order` is what an approval of each order must have been given for.
    pub(crate) fn approval_missing(
        &self,
        subject: &Subject,
        order: &ApprovalSubject,
        now: Timestamp,
    ) -> Option<DecisionCode> {
        self.lacking(&subject.owner, now, |entry| entry == order)
    }

    /// What the policy of `owner` now lacks for the order `id`, cleared for the reservation of
    /// `generation`. For a command already committed, whose proof is gone: the approval or
    /// activation it left under may have run out since.
    #[must_use]
    pub fn approval_lapsed(
        &self,
        owner: &Owner,
        id: ClientOrderId,
        generation: u64,
        now: Timestamp,
    ) -> Option<DecisionCode> {
        self.lacking(owner, now, |entry| {
            matches!(entry, ApprovalSubject::Order { proposal, strategy, generation: given }
                if proposal.client_order_id == id
                    && *strategy == owner.strategy
                    && *given == generation)
        })
    }

    fn lacking(
        &self,
        owner: &Owner,
        now: Timestamp,
        approves: impl Fn(&ApprovalSubject) -> bool,
    ) -> Option<DecisionCode> {
        match self.policies.policy(owner) {
            ApprovalPolicy::None => None,
            ApprovalPolicy::EachActivation => (!self
                .policies
                .activations()
                .filter(|scope| owner.is_in(*scope))
                .all(|scope| self.activated(scope, Some(owner), now)))
            .then_some(DecisionCode::ActivationRequired),
            ApprovalPolicy::EachOrder => {
                let approved = self.approvals.entries().any(|entry| {
                    approves(&entry.subject)
                        && entry.status == ApprovalStatus::Approved
                        && now < entry.expires_at
                        && !self.restricted_since(owner, entry.epoch)
                });
                (!approved).then_some(DecisionCode::ApprovalRequired)
            }
        }
    }

    /// Whether `scope` has an activation in force, for the orders of `owner` if given.
    fn activated(&self, scope: RiskScope, owner: Option<&Owner>, now: Timestamp) -> bool {
        self.approvals.entries().any(|entry| {
            entry.subject == ApprovalSubject::Activation
                && entry.scope == scope
                && entry.status == ApprovalStatus::Approved
                && now < entry.expires_at
                && match owner {
                    Some(owner) => !self.restricted_since(owner, entry.epoch),
                    None => !self.holds.scope_restricted_since(scope, entry.epoch),
                }
        })
    }

    /// Judges an authenticated decision against the current state and publishes the outcome. A
    /// duplicate changes nothing; one that contradicts the first places an operator-released halt
    /// of the request's scope. On `Approved` for an order, run risk's recheck of the stored
    /// proposal and [`Self::submit`] its proof in the same turn.
    ///
    /// # Errors
    /// [`WatchError`]; discard the turn.
    pub fn decide_approval<O: Output>(
        &mut self,
        decision: &ApprovalDecision,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let found = self
            .approvals
            .entries()
            .find(|entry| approval_request_id(entry.number) == Some(decision.request_id))
            .copied()
            .filter(|entry| entry.scope == decision.scope);
        let Some(mut entry) = found else {
            return self.refuse_decision(decision.scope, DecisionCode::ApprovalStale, now, out);
        };
        if !self.may_decide(&entry, decision.principal) {
            return self.refuse_decision(entry.scope, DecisionCode::PrincipalNotAllowed, now, out);
        }
        match (entry.status, decision.approved) {
            (ApprovalStatus::Pending, _) => {}
            (ApprovalStatus::Approved, true) | (ApprovalStatus::Denied, false) => return Ok(()),
            (ApprovalStatus::Approved, false) | (ApprovalStatus::Denied, true) => {
                return self.conflict(&entry, now, out);
            }
            (ApprovalStatus::Expired, _) => {
                return self.refuse_decision(entry.scope, DecisionCode::ApprovalExpired, now, out);
            }
            (ApprovalStatus::Withdrawn, _) => {
                return self.refuse_decision(entry.scope, DecisionCode::ApprovalStale, now, out);
            }
        }
        // A late decision leaves the request for one in time, unless that ran out too.
        if now >= decision.expires_at && now < entry.expires_at {
            return self.refuse_decision(entry.scope, DecisionCode::ApprovalExpired, now, out);
        }
        let code = if now >= entry.expires_at {
            entry.status = ApprovalStatus::Expired;
            DecisionCode::ApprovalExpired
        } else if self.overtaken(&entry) {
            entry.status = ApprovalStatus::Withdrawn;
            DecisionCode::ApprovalStale
        } else if decision.approved {
            entry.status = ApprovalStatus::Approved;
            entry.expires_at = entry.expires_at.min(decision.expires_at);
            DecisionCode::ApprovalGranted
        } else {
            entry.status = ApprovalStatus::Denied;
            DecisionCode::ApprovalDenied
        };
        self.store(entry);
        self.publish_approval(&entry, code, now, out)
            .map_err(WatchError::Output)?;
        self.record_activation(now);
        self.arm_approvals(now, out).map_err(WatchError::Output)
    }

    /// Ends what time or a restrictive hold has ended, asks for each activation that is missing
    /// and arms the expiry timer. Call it on `Start`, after a hold changes and when the approval
    /// control's timer fires. Close every order whose request it reports ended.
    ///
    /// # Errors
    /// [`SubmitError`]; discard the turn.
    pub fn sweep_approvals<O: Output>(
        &mut self,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), SubmitError<O::Error>>
    where
        O::Error: std::error::Error,
    {
        for at in 0..self.approvals.slots.len() {
            let Some(mut entry) = self.approvals.slots.get(at).copied().flatten() else {
                continue;
            };
            if entry.status != ApprovalStatus::Pending {
                continue;
            }
            let code = if now >= entry.expires_at {
                entry.status = ApprovalStatus::Expired;
                DecisionCode::ApprovalExpired
            } else if self.overtaken(&entry) {
                entry.status = ApprovalStatus::Withdrawn;
                DecisionCode::ApprovalStale
            } else {
                continue;
            };
            self.store(entry);
            self.publish_approval(&entry, code, now, out)
                .map_err(SubmitError::Output)?;
        }
        self.request_activations(None, now, out)?;
        self.record_activation(now);
        self.arm_approvals(now, out).map_err(SubmitError::Output)
    }

    /// The approval control's timer fired: [`Self::sweep_approvals`], and a firing later than the
    /// configured lateness halts the node like any late timer of a mandatory control.
    ///
    /// # Errors
    /// [`WatchError`]; discard the turn.
    pub fn fire_approvals<O: Output>(
        &mut self,
        scheduled_at: Timestamp,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>>
    where
        O::Error: std::error::Error,
    {
        if self.approvals.armed != Some(scheduled_at) {
            return Err(WatchError::UnknownTimer);
        }
        self.approvals.armed = None;
        if now.since(scheduled_at) > self.detectors.lateness() {
            self.approval_finding(RiskScope::Node, Reason::TimerLate, now, out)?;
        }
        self.sweep_approvals(now, out).map_err(|error| match error {
            SubmitError::Output(error) => WatchError::Output(error),
            SubmitError::Full | SubmitError::Refused(_) => WatchError::Exhausted,
        })
    }

    /// A node that starts again has no activation in force: each one is asked for anew by the next
    /// [`Self::sweep_approvals`]. A pending activation request is withdrawn and published as such.
    /// Pending orders' requests stay.
    ///
    /// # Errors
    /// The output's error; discard the turn.
    pub fn restart_approvals<O: Output>(&mut self, now: Timestamp, out: &mut O) -> Result<(), O::Error> {
        for at in 0..self.approvals.slots.len() {
            let Some(mut entry) = self.approvals.slots.get(at).copied().flatten() else {
                continue;
            };
            if entry.subject != ApprovalSubject::Activation {
                continue;
            }
            if entry.status == ApprovalStatus::Pending {
                entry.status = ApprovalStatus::Withdrawn;
                self.publish_approval(&entry, DecisionCode::ApprovalStale, now, out)?;
            }
            if let Some(slot) = self.approvals.slots.get_mut(at) {
                *slot = None;
            }
        }
        self.record_activation(Timestamp::from_unix_nanos(i64::MIN));
        Ok(())
    }

    /// The order `id` ended by another path, such as a cancel while it waited: a request still
    /// pending is withdrawn and published as such. A decided one stays as it was.
    ///
    /// # Errors
    /// The output's error; discard the turn.
    pub fn order_closed<O: Output>(
        &mut self,
        id: ClientOrderId,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), O::Error> {
        match self.approval_of(id) {
            Some(entry) if entry.status == ApprovalStatus::Pending => self.withdraw(*entry, now, out),
            _ => Ok(()),
        }
    }

    /// Risk's recheck of an approved order failed: withdraw its request and publish that, so that
    /// the waiting order is closed.
    ///
    /// # Errors
    /// The output's error; discard the turn.
    pub fn recheck_failed<O: Output>(
        &mut self,
        id: ClientOrderId,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), O::Error> {
        match self.approval_of(id) {
            Some(entry) => self.withdraw(*entry, now, out),
            None => Ok(()),
        }
    }

    fn withdraw<O: Output>(
        &mut self,
        mut entry: ApprovalEntry,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), O::Error> {
        entry.status = ApprovalStatus::Withdrawn;
        self.store(entry);
        self.publish_approval(&entry, DecisionCode::ApprovalStale, now, out)
    }

    fn overtaken(&self, entry: &ApprovalEntry) -> bool {
        match owners(entry) {
            Some(owner) => self.restricted_since(&owner, entry.epoch),
            None => self.holds.scope_restricted_since(entry.scope, entry.epoch),
        }
    }

    fn may_decide(&self, entry: &ApprovalEntry, principal: PrincipalTag) -> bool {
        let principals = self.principals();
        match owners(entry) {
            Some(owner) => [
                RiskScope::Account(owner.account),
                RiskScope::Strategy(owner.strategy),
                RiskScope::Instrument(owner.instrument),
            ]
            .into_iter()
            .any(|scope| principals.allows(principal, crate::Role::ApproveOrder, scope)),
            None => principals.allows(principal, crate::Role::Activate, entry.scope),
        }
    }

    /// A free slot: empty, or one with nothing left to answer. An ended request is not
    /// remembered; a granted or denied one is, to tell a repeated decision from a contradicting
    /// one, until it runs out or, for an activation, a restriction overtakes it. A pending one is
    /// kept until it has been reported ended.
    fn free_slot(&self, now: Timestamp) -> Option<usize> {
        self.approvals.slots.iter().position(|slot| {
            slot.is_none_or(|entry| match entry.status {
                ApprovalStatus::Pending => false,
                ApprovalStatus::Expired | ApprovalStatus::Withdrawn => true,
                ApprovalStatus::Approved | ApprovalStatus::Denied => {
                    now >= entry.expires_at
                        || (entry.subject == ApprovalSubject::Activation && self.overtaken(&entry))
                }
            })
        })
    }

    fn store(&mut self, entry: ApprovalEntry) {
        if let Some(slot) = self
            .approvals
            .slots
            .iter_mut()
            .flatten()
            .find(|held| held.number == entry.number)
        {
            *slot = entry;
        }
    }

    fn expiry(&self, now: Timestamp) -> Timestamp {
        i64::try_from(self.policies.ttl.as_nanos())
            .ok()
            .and_then(|ttl| now.unix_nanos().checked_add(ttl))
            .map_or(Timestamp::from_unix_nanos(i64::MAX), Timestamp::from_unix_nanos)
    }

    /// Records a new pending request and publishes it.
    fn open<O: Output>(
        &mut self,
        scope: RiskScope,
        subject: ApprovalSubject,
        expires_at: Timestamp,
        now: Timestamp,
        out: &mut O,
    ) -> Result<ApprovalEntry, SubmitError<O::Error>>
    where
        O::Error: std::error::Error,
    {
        let number = self.approvals.next;
        let entry = ApprovalEntry {
            number,
            scope,
            subject,
            epoch: self.holds.epoch(),
            expires_at,
            status: ApprovalStatus::Pending,
        };
        let next = number.checked_add(1).ok_or(SubmitError::Full)?;
        let free = self.free_slot(now).ok_or(SubmitError::Full)?;
        if let Some(slot) = self.approvals.slots.get_mut(free) {
            *slot = Some(entry);
        }
        self.approvals.next = next;
        self.publish_approval(&entry, DecisionCode::ApprovalRequired, now, out)
            .map_err(SubmitError::Output)?;
        Ok(entry)
    }

    /// A request for every activation scope that has neither one in force, nor one pending, nor a
    /// denial that has not run out. With `owner`, only its scopes, and an activation counts only
    /// if nothing that covers the owner was restricted since.
    fn request_activations<O: Output>(
        &mut self,
        owner: Option<&Owner>,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), SubmitError<O::Error>>
    where
        O::Error: std::error::Error,
    {
        for at in 0..self.policies.rules.len() {
            let Some(rule) = self.policies.rules.get(at).copied() else {
                continue;
            };
            if rule.policy != ApprovalPolicy::EachActivation
                || owner.is_some_and(|owner| !owner.is_in(rule.scope))
            {
                continue;
            }
            let covered = self.approvals.entries().any(|entry| {
                entry.subject == ApprovalSubject::Activation
                    && entry.scope == rule.scope
                    && now < entry.expires_at
                    && matches!(
                        entry.status,
                        ApprovalStatus::Pending | ApprovalStatus::Approved | ApprovalStatus::Denied
                    )
                    && match owner {
                        Some(owner) => !self.restricted_since(owner, entry.epoch),
                        None => !self.holds.scope_restricted_since(entry.scope, entry.epoch),
                    }
            });
            if !covered {
                let expires_at = self.expiry(now);
                self.open(rule.scope, ApprovalSubject::Activation, expires_at, now, out)?;
            }
        }
        self.arm_approvals(now, out).map_err(SubmitError::Output)
    }

    /// Whether some scope asks for an activation. Where one does, this partition records
    /// [`crate::StartupPrerequisite::ActivationApproved`] from its own approvals; where none
    /// does, whoever composes the node records it as met.
    #[must_use]
    pub fn asks_for_activation(&self) -> bool {
        self.policies.activations().next().is_some()
    }

    /// The startup hold's activation prerequisite, where some scope asks for an activation.
    fn record_activation(&mut self, now: Timestamp) {
        if !self.asks_for_activation() {
            return;
        }
        let met = self
            .policies
            .activations()
            .all(|scope| self.activated(scope, None, now));
        self.record_startup(crate::StartupPrerequisite::ActivationApproved, met);
    }

    /// One timer, at the earliest expiry of a pending request or an activation.
    fn arm_approvals<O: Output>(&mut self, now: Timestamp, out: &mut O) -> Result<(), O::Error> {
        // A due firing is on its way; moving it would lose what it has to end.
        if self.approvals.armed.is_some_and(|armed| armed <= now) {
            return Ok(());
        }
        let next = self
            .approvals
            .entries()
            .filter(|entry| match entry.status {
                ApprovalStatus::Pending => true,
                ApprovalStatus::Approved => entry.subject == ApprovalSubject::Activation,
                ApprovalStatus::Denied | ApprovalStatus::Expired | ApprovalStatus::Withdrawn => false,
            })
            .map(|entry| entry.expires_at)
            .filter(|at| *at > now)
            .min();
        if let (Some(next), Some((control, _))) = (next, self.control_of(Mandatory::Approval))
            && self.approvals.armed != Some(next)
        {
            out.schedule_timer(control, next)?;
            self.approvals.armed = Some(next);
        }
        Ok(())
    }

    fn control_of(&self, which: Mandatory) -> Option<(crate::ControlId, u32)> {
        self.register
            .mandatory(which)
            .map(|control| (control.id, control.version))
    }

    fn approval_evidence(&self, entry: &ApprovalEntry, decision: DecisionCode, now: Timestamp) -> Evidence {
        let (control, version) = self.control_of(Mandatory::Approval).unwrap_or(self.holds_control);
        Evidence {
            kind: EvidenceKind::Approval,
            control,
            version,
            phase: match entry.subject {
                ApprovalSubject::Order { proposal, .. } => Some(proposal.phase),
                ApprovalSubject::Activation => None,
            },
            scope: entry.scope,
            cause: None,
            decision,
            permission_epoch: entry.epoch,
            rule_version: None,
            reference_revision: None,
            at: now,
        }
    }

    fn publish_approval<O: Output>(
        &self,
        entry: &ApprovalEntry,
        code: DecisionCode,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), O::Error> {
        match record(entry) {
            Some(record) => out.approval(record, self.approval_evidence(entry, code, now)),
            None => Ok(()),
        }
    }

    /// A decision that changes no request leaves its evidence only.
    fn refuse_decision<O: Output>(
        &mut self,
        scope: RiskScope,
        decision: DecisionCode,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let (control, version) = self.control_of(Mandatory::Approval).unwrap_or(self.holds_control);
        out.refused(Evidence {
            kind: EvidenceKind::Refusal,
            control,
            version,
            phase: None,
            scope,
            cause: None,
            decision,
            permission_epoch: self.holds.epoch(),
            rule_version: None,
            reference_revision: None,
            at: now,
        })
        .map_err(WatchError::Output)
    }

    fn conflict<O: Output>(
        &mut self,
        entry: &ApprovalEntry,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        self.approval_finding(entry.scope, Reason::Finding(CONFLICTING_DECISIONS), now, out)
    }

    /// A finding of the approval control: an operator-released halt of `scope`, with its record
    /// and evidence.
    fn approval_finding<O: Output>(
        &mut self,
        scope: RiskScope,
        cause: Reason,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), WatchError<O::Error>> {
        let (control, version) = self.control_of(Mandatory::Approval).unwrap_or(self.holds_control);
        let id = FindingId(self.next_finding);
        self.next_finding = self.next_finding.checked_add(1).ok_or(WatchError::Exhausted)?;
        let request = HoldRequest {
            key: HoldKey {
                source: Source::Control(control),
                scope,
                reason: cause,
            },
            restriction: Restriction::Halt,
            release: ReleaseRule::Operator,
        };
        let change = self.holds.place(request, now).map_err(WatchError::Hold)?;
        out.finding(FindingRecord {
            id,
            control,
            version,
            scope,
            severity: Severity::Critical,
            cause,
            restriction: Restriction::Halt,
            observed: [None, None],
            limit: None,
            comparison: None,
            at: now,
        })
        .map_err(WatchError::Output)?;
        let evidence = Evidence {
            kind: EvidenceKind::Finding,
            control,
            version,
            phase: None,
            scope,
            cause: Some(cause),
            decision: DecisionCode::FindingRaised,
            permission_epoch: self.holds.epoch(),
            rule_version: None,
            reference_revision: None,
            at: now,
        };
        out.hold_changed(change, evidence).map_err(WatchError::Output)
    }
}
