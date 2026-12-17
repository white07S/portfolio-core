//! A recording output and a deterministic strategy for the contract tests of an application's
//! own strategies and its composition.

use clock::Timestamp;
use ids::ClientOrderId;

use crate::{
    Context, DecisionRecord, Emitter, Event, Hold, Intent, NoticeLevel, Output, Proposal, Refusal, Strategy,
    StrategyFault, StrategyTag,
};

/// What a [`Recorder`] saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Intent(Intent),
    Schedule {
        strategy: StrategyTag,
        local: u16,
        deadline: Timestamp,
    },
    Cancel {
        strategy: StrategyTag,
        local: u16,
    },
    Hold(StrategyTag, Hold),
    Decision(StrategyTag, DecisionRecord),
    Notice(StrategyTag, NoticeLevel, Option<ClientOrderId>),
    Refused(StrategyTag, Refusal, Option<ClientOrderId>),
}

/// The recorder was told to fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

/// An [`Output`] that keeps everything it is given, and fails once it holds `limit` records.
#[derive(Debug, Default)]
pub struct Recorder {
    pub records: Vec<Recorded>,
    pub limit: Option<usize>,
}

impl Recorder {
    fn push(&mut self, record: Recorded) -> Result<(), Unavailable> {
        if self.limit.is_some_and(|limit| self.records.len() >= limit) {
            return Err(Unavailable);
        }
        self.records.push(record);
        Ok(())
    }
}

impl Output for Recorder {
    type Error = Unavailable;

    fn intent(&mut self, intent: Intent) -> Result<(), Unavailable> {
        self.push(Recorded::Intent(intent))
    }

    fn schedule_timer(
        &mut self,
        strategy: StrategyTag,
        local: u16,
        deadline: Timestamp,
    ) -> Result<(), Unavailable> {
        self.push(Recorded::Schedule {
            strategy,
            local,
            deadline,
        })
    }

    fn cancel_timer(&mut self, strategy: StrategyTag, local: u16) -> Result<(), Unavailable> {
        self.push(Recorded::Cancel { strategy, local })
    }

    fn hold(&mut self, strategy: StrategyTag, hold: Hold) -> Result<(), Unavailable> {
        self.push(Recorded::Hold(strategy, hold))
    }

    fn notice(
        &mut self,
        strategy: StrategyTag,
        level: NoticeLevel,
        order: Option<ClientOrderId>,
    ) -> Result<(), Unavailable> {
        self.push(Recorded::Notice(strategy, level, order))
    }

    fn record(&mut self, strategy: StrategyTag, decision: DecisionRecord) -> Result<(), Unavailable> {
        self.push(Recorded::Decision(strategy, decision))
    }

    fn refused(
        &mut self,
        strategy: StrategyTag,
        refusal: Refusal,
        order: Option<ClientOrderId>,
    ) -> Result<(), Unavailable> {
        self.push(Recorded::Refused(strategy, refusal, order))
    }
}

/// A strategy whose behavior is fixed by its fields. It needs three bytes of state, which count
/// what it has seen: byte 0 observations, byte 1 timer firings, byte 2 order facts.
///
/// - An observation proposes `proposal` and arms timer `timer` for `timer_after` nanoseconds.
/// - A timer firing only counts.
/// - An order fact cancels that order.
#[derive(Debug, Clone, Copy)]
pub struct Probe {
    pub proposal: Proposal,
    pub timer: u16,
    pub timer_after: i64,
}

fn count(state: &mut [u8], at: usize) -> Result<(), StrategyFault> {
    let byte = state.get_mut(at).ok_or(StrategyFault)?;
    *byte = byte.saturating_add(1);
    Ok(())
}

impl Strategy for Probe {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        match context.event {
            Event::Observation(_) => {
                count(state, 0)?;
                out.place(self.proposal)?;
                let deadline = context
                    .now
                    .unix_nanos()
                    .checked_add(self.timer_after)
                    .map(Timestamp::from_unix_nanos)
                    .ok_or(StrategyFault)?;
                out.schedule_timer(self.timer, deadline)?;
            }
            Event::Timer { .. } => count(state, 1)?,
            Event::Order(fact) => {
                count(state, 2)?;
                out.cancel(fact.client_order_id)?;
            }
            Event::Fee { .. } | Event::Movement(_) | Event::Conversion(_) => {}
        }
        Ok(())
    }
}
