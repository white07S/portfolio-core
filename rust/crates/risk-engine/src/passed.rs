use clock::Timestamp;
use ids::{ExecutionPhase, InstrumentId, PhaseId, StrategyTag};
use strategy_engine::Proposal;

/// An order that risk has accepted: every check passed and its exposure is reserved.
///
/// Only [`crate::RiskState::admit`] makes one. It is moved, never copied, and it cannot be read
/// from bytes, so a later stage that takes one has been given a decision, not a claim. It is not
/// a standing approval: it records one decision at one time, and it stays valid only while the
/// reservation it names does.
///
/// ```compile_fail,E0451
/// fn forge(
///     proposal: strategy_engine::Proposal,
///     strategy: ids::StrategyTag,
///     decided_at: clock::Timestamp,
/// ) -> risk_engine::PassedOrder {
///     risk_engine::PassedOrder {
///         proposal,
///         strategy,
///         generation: 0,
///         rule_version: 0,
///         reference_revision: 0,
///         decided_at,
///         reduces_exposure: true,
///         unmarked: None,
///     }
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn twice(order: &risk_engine::PassedOrder) -> risk_engine::PassedOrder {
///     order.clone()
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn read(bytes: &[u8]) -> risk_engine::PassedOrder {
///     serde_json::from_slice(bytes).unwrap()
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a passed order holds a reservation that only its terminal fact releases"]
pub struct PassedOrder {
    proposal: Proposal,
    strategy: StrategyTag,
    generation: u64,
    rule_version: u32,
    reference_revision: u32,
    decided_at: Timestamp,
    reduces_exposure: bool,
    unmarked: Option<InstrumentId>,
}

/// What the decision records beside the proposal.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Decision {
    pub(crate) generation: u64,
    pub(crate) rule_version: u32,
    pub(crate) reference_revision: u32,
    pub(crate) decided_at: Timestamp,
    pub(crate) reduces_exposure: bool,
    pub(crate) unmarked: Option<InstrumentId>,
}

impl PassedOrder {
    pub(crate) fn new(proposal: Proposal, strategy: StrategyTag, decision: Decision) -> Self {
        Self {
            proposal,
            strategy,
            generation: decision.generation,
            rule_version: decision.rule_version,
            reference_revision: decision.reference_revision,
            decided_at: decision.decided_at,
            reduces_exposure: decision.reduces_exposure,
            unmarked: decision.unmarked,
        }
    }

    /// The order as checked: account, instrument, side, quantity, limit, phase and deadline.
    #[must_use]
    pub fn proposal(&self) -> &Proposal {
        &self.proposal
    }
    /// The strategy that owns the order, as registered.
    #[must_use]
    pub fn strategy(&self) -> StrategyTag {
        self.strategy
    }
    /// The generation of the reservation made with this decision.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// The version of the rules it was checked against.
    #[must_use]
    pub fn rule_version(&self) -> u32 {
        self.rule_version
    }
    /// The revision of the instrument whose reference price it was checked against.
    #[must_use]
    pub fn reference_revision(&self) -> u32 {
        self.reference_revision
    }
    /// The turn's time at the decision.
    #[must_use]
    pub fn decided_at(&self) -> Timestamp {
        self.decided_at
    }
    /// The session occurrence and execution phase, unchanged from the proposal.
    #[must_use]
    pub fn phase(&self) -> PhaseId {
        self.proposal.phase
    }
    #[must_use]
    pub fn execution_phase(&self) -> ExecutionPhase {
        self.proposal.phase.phase
    }
    /// Whether the order was proved to only reduce exposure. False whenever that is unproven.
    #[must_use]
    pub fn reduces_exposure(&self) -> bool {
        self.reduces_exposure
    }
    /// An instrument whose missing reference this reduction passed without. The caller halts it
    /// and requests reduce-only for the scopes it is in. None when nothing was unmarked or only
    /// a closed stream was.
    #[must_use]
    pub fn unmarked(&self) -> Option<InstrumentId> {
        self.unmarked
    }
}
