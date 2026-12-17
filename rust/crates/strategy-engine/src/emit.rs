//! What a callback may ask for, and the one place that judges the request.

use clock::Timestamp;
use contracts::OrderSide;
use ids::{ClientOrderId, ExecutionPhase, InstrumentId, PhaseId};
use money::{Price, Quantity};
use orders::Scope;

use crate::settings::Registration;
use crate::{NOTIFICATION_TIMER, StrategyTag, Trading};

/// A limit order a strategy proposes. The strategy's tag is not part of it: the emitter adds the
/// registered one. A market price cannot be proposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proposal {
    pub client_order_id: ClientOrderId,
    pub account: Scope,
    pub instrument: InstrumentId,
    pub side: OrderSide,
    pub quantity: Quantity,
    pub limit: Price,
    /// The session occurrence and execution phase, which travel unchanged down the chain.
    pub phase: PhaseId,
    pub deadline: Timestamp,
}

/// What reaches risk. `strategy` is always the registered tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Place {
        strategy: StrategyTag,
        proposal: Proposal,
    },
    /// Changes quantity, limit and deadline of an order; the phase and session stay.
    Modify {
        strategy: StrategyTag,
        client_order_id: ClientOrderId,
        quantity: Quantity,
        limit: Price,
        deadline: Timestamp,
    },
    /// Needs no exposure proof and is never refused for a halt.
    Cancel {
        strategy: StrategyTag,
        client_order_id: ClientOrderId,
    },
}

/// A hold a strategy may ask for. It can only restrict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    ReduceOnly,
    Halt,
}

/// How much attention a notice a strategy raises asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
}

/// A strategy's explanation of a decision. The strategy defines the code and the units of
/// each value. Empty slots are distinct from zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionRecord {
    pub code: u16,
    pub order: Option<ClientOrderId>,
    pub values: [Option<i64>; 4],
    pub instrument: Option<InstrumentId>,
}

/// Why a request was refused. A refusal proves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// An account or instrument the registration does not list.
    StrategyScope,
    /// A phase the registration does not permit.
    UnsupportedIntent,
    /// New and modified orders while trading is halted.
    TradingHalted,
    /// A timer in the past, or beyond the strategy's timers.
    InvalidTimer,
    /// A deadline that is not after `now`.
    IntentExpired,
    /// The registration does not allow decision records. Only the callback sees this refusal.
    RecordDisabled,
}

impl Refusal {
    pub const ALL: [Self; 6] = [
        Self::StrategyScope,
        Self::UnsupportedIntent,
        Self::TradingHalted,
        Self::InvalidTimer,
        Self::IntentExpired,
        Self::RecordDisabled,
    ];

    /// The stable name under which the refusal is recorded.
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::StrategyScope => "strategy_scope",
            Self::UnsupportedIntent => "unsupported_intent",
            Self::TradingHalted => "trading_halted",
            Self::InvalidTimer => "invalid_timer",
            Self::IntentExpired => "intent_expired",
            Self::RecordDisabled => "record_disabled",
        }
    }
}

/// What the node implements for a strategy. A failure cannot be ignored: the emitter keeps the
/// first one and the callback's turn is abandoned.
pub trait Output {
    type Error;

    fn intent(&mut self, intent: Intent) -> Result<(), Self::Error>;
    fn schedule_timer(
        &mut self,
        strategy: StrategyTag,
        local: u16,
        deadline: Timestamp,
    ) -> Result<(), Self::Error>;
    fn cancel_timer(&mut self, strategy: StrategyTag, local: u16) -> Result<(), Self::Error>;
    fn hold(&mut self, strategy: StrategyTag, hold: Hold) -> Result<(), Self::Error>;
    /// A coded notice the strategy raised itself, with the order it concerned if there was one.
    fn notice(
        &mut self,
        strategy: StrategyTag,
        level: NoticeLevel,
        order: Option<ClientOrderId>,
    ) -> Result<(), Self::Error>;
    /// Commit the decision with the turn, without delivering it to another engine.
    fn record(&mut self, strategy: StrategyTag, decision: DecisionRecord) -> Result<(), Self::Error>;
    /// A request refused, with the order it concerned if there was one.
    fn refused(
        &mut self,
        strategy: StrategyTag,
        refusal: Refusal,
        order: Option<ClientOrderId>,
    ) -> Result<(), Self::Error>;
}

/// The result of a request that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Accepted,
    Refused(Refusal),
}

/// The output failed or the callback spent its emissions. The turn is abandoned, so a callback
/// passes this on with `?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the emitter failed; the turn cannot commit")]
pub struct Failed;

pub(crate) enum Failure<E> {
    Output(E),
    Budget,
}

/// The only way a callback acts. It exists for one callback, and no one outside this crate can
/// make one (the constructor is private, and so is the registration it needs) or reach the output behind it:
///
/// ```compile_fail,E0624
/// fn forge<O: strategy_engine::Output>(out: &mut O) {
///     let _ = strategy_engine::Emitter::new(out, todo!(), todo!(), todo!(), todo!());
/// }
/// ```
///
/// ```compile_fail
/// fn reach<O: strategy_engine::Output>(emitter: &mut strategy_engine::Emitter<'_, O>) {
///     emitter.out.cancel_timer(strategy_engine::StrategyTag(1), 0);
/// }
/// ```
pub struct Emitter<'a, O: Output> {
    out: &'a mut O,
    registration: &'a Registration,
    now: Timestamp,
    trading: Trading,
    /// The armed deadline of each timer the strategy owns.
    timers: &'a mut [Option<Timestamp>],
    budget: u32,
    pub(crate) failure: Option<Failure<O::Error>>,
}

impl<'a, O: Output> Emitter<'a, O> {
    pub(crate) fn new(
        out: &'a mut O,
        registration: &'a Registration,
        now: Timestamp,
        trading: Trading,
        timers: &'a mut [Option<Timestamp>],
    ) -> Self {
        Self {
            out,
            registration,
            now,
            trading,
            timers,
            budget: registration.emissions,
            failure: None,
        }
    }

    fn tag(&self) -> StrategyTag {
        self.registration.tag
    }

    fn spend(&mut self) -> Result<(), Failed> {
        if self.failure.is_some() {
            return Err(Failed);
        }
        match self.budget.checked_sub(1) {
            Some(left) => {
                self.budget = left;
                Ok(())
            }
            None => {
                self.failure = Some(Failure::Budget);
                Err(Failed)
            }
        }
    }

    fn send(&mut self, sent: Result<(), O::Error>) -> Result<(), Failed> {
        sent.map_err(|error| {
            self.failure = Some(Failure::Output(error));
            Failed
        })
    }

    fn refuse(&mut self, refusal: Refusal, order: Option<ClientOrderId>) -> Result<Disposition, Failed> {
        let sent = self.out.refused(self.tag(), refusal, order);
        self.send(sent)?;
        Ok(Disposition::Refused(refusal))
    }

    fn open_for_orders(&self, deadline: Timestamp) -> Option<Refusal> {
        if self.trading == Trading::Halted {
            Some(Refusal::TradingHalted)
        } else if deadline <= self.now {
            Some(Refusal::IntentExpired)
        } else {
            None
        }
    }

    /// Propose a new limit order.
    pub fn place(&mut self, proposal: Proposal) -> Result<Disposition, Failed> {
        self.spend()?;
        let registration = self.registration;
        let refusal = if registration.accounts.binary_search(&proposal.account).is_err()
            || registration
                .instruments
                .binary_search(&proposal.instrument)
                .is_err()
        {
            Some(Refusal::StrategyScope)
        } else if proposal.phase.phase == ExecutionPhase::ClosingAuction && !registration.closing_auction {
            Some(Refusal::UnsupportedIntent)
        } else {
            self.open_for_orders(proposal.deadline)
        };
        if let Some(refusal) = refusal {
            return self.refuse(refusal, Some(proposal.client_order_id));
        }
        let sent = self.out.intent(Intent::Place {
            strategy: self.tag(),
            proposal,
        });
        self.send(sent)?;
        Ok(Disposition::Accepted)
    }

    /// Change one of the strategy's working orders.
    pub fn modify(
        &mut self,
        client_order_id: ClientOrderId,
        quantity: Quantity,
        limit: Price,
        deadline: Timestamp,
    ) -> Result<Disposition, Failed> {
        self.spend()?;
        if let Some(refusal) = self.open_for_orders(deadline) {
            return self.refuse(refusal, Some(client_order_id));
        }
        let sent = self.out.intent(Intent::Modify {
            strategy: self.tag(),
            client_order_id,
            quantity,
            limit,
            deadline,
        });
        self.send(sent)?;
        Ok(Disposition::Accepted)
    }

    /// Cancel one of the strategy's orders. Allowed in every trading state.
    pub fn cancel(&mut self, client_order_id: ClientOrderId) -> Result<Disposition, Failed> {
        self.spend()?;
        let sent = self.out.intent(Intent::Cancel {
            strategy: self.tag(),
            client_order_id,
        });
        self.send(sent)?;
        Ok(Disposition::Accepted)
    }

    fn slot(&mut self, local: u16) -> Option<&mut Option<Timestamp>> {
        if local == NOTIFICATION_TIMER {
            return None;
        }
        self.timers.get_mut(usize::from(local))
    }

    /// Arm timer `local` of this strategy, replacing its deadline. The deadline must be after `now`.
    pub fn schedule_timer(&mut self, local: u16, deadline: Timestamp) -> Result<Disposition, Failed> {
        self.spend()?;
        let now = self.now;
        let usable = deadline > now;
        match self.slot(local) {
            Some(slot) if usable => *slot = Some(deadline),
            Some(_) | None => return self.refuse(Refusal::InvalidTimer, None),
        }
        let sent = self.out.schedule_timer(self.tag(), local, deadline);
        self.send(sent)?;
        Ok(Disposition::Accepted)
    }

    /// Cancel timer `local` of this strategy. Cancelling one that is not armed does nothing.
    pub fn cancel_timer(&mut self, local: u16) -> Result<Disposition, Failed> {
        self.spend()?;
        match self.slot(local) {
            Some(slot) => {
                if slot.take().is_none() {
                    return Ok(Disposition::Accepted);
                }
            }
            None => return self.refuse(Refusal::InvalidTimer, None),
        }
        let sent = self.out.cancel_timer(self.tag(), local);
        self.send(sent)?;
        Ok(Disposition::Accepted)
    }

    /// Spend one emission to record a decision. A disabled registration produces no output,
    /// including no refusal notice.
    pub fn record(&mut self, decision: DecisionRecord) -> Result<Disposition, Failed> {
        self.spend()?;
        if !self.registration.record {
            return Ok(Disposition::Refused(Refusal::RecordDisabled));
        }
        let sent = self.out.record(self.tag(), decision);
        self.send(sent)?;
        Ok(Disposition::Accepted)
    }

    /// Raise a coded notice for this strategy. It counts as one emission.
    pub fn notice(&mut self, level: NoticeLevel, order: Option<ClientOrderId>) -> Result<(), Failed> {
        self.spend()?;
        let sent = self.out.notice(self.tag(), level, order);
        self.send(sent)
    }

    /// Ask for a stricter hold. Releasing one is not possible from here.
    pub fn request_hold(&mut self, hold: Hold) -> Result<(), Failed> {
        self.spend()?;
        let sent = self.out.hold(self.tag(), hold);
        self.send(sent)
    }
}
