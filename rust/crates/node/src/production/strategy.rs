//! The strategies in the production chain: what they read, what they are told and the order
//! facts queued for a later turn.

use cache::Write;
use ids::StrategyTag;
use portfolio_engine::PortfolioState;
use rust_decimal::Decimal;
use strategy_engine::{
    AttributedPosition, Error, Event as Told, Inputs, OrderFact, PlacedOrder, Strategy, StrategyState,
    Trading, Views, split_timer_number,
};

use super::{Production, ProductionChain, failed, with_books};
use crate::schedule::is_strategy_timer;
use crate::{
    Code, DataFact, Event, Fact, Input, OrderChange, ReceivedInput, StrategyEmitter, StrategyViews,
    TurnError, fee_owner,
};
use timers::TimerId;

fn failure<E>(error: Error<E>) -> TurnError {
    failed(match error {
        Error::Output(_) | Error::OutputBudget | Error::PendingFull => Code::CapacityReached,
        Error::Unregistered | Error::Fault(_) | Error::UnknownTimer | Error::DeadlineOverflow => {
            Code::InvariantViolation
        }
    })
}

pub(super) fn disposition(
    received: &ReceivedInput,
    change: &OrderChange,
    mut state: Write<'_, StrategyState>,
    views: &StrategyViews<'_, ProductionChain>,
    mut out: StrategyEmitter<'_, ProductionChain>,
) -> Result<(), TurnError> {
    let Some(tracked) = views.execution.get().order(&change.client_order_id) else {
        return Ok(());
    };
    let tag = tracked.clearance().strategy;
    let state = state.get_mut();
    if state.strategy(tag).is_none() {
        return Ok(());
    }
    let fact = OrderFact {
        client_order_id: change.client_order_id,
        status: change.status,
    };
    strategy_engine::record_disposition(state, tag, fact, received.now, &mut out).map_err(failure)
}

/// The trading permission of a strategy after the first barrier. Controls judges the account's
/// and instrument's holds again when it clears each order.
fn trading(controls: &controls_engine::ControlsState, tag: StrategyTag) -> Trading {
    use controls_engine::TradingState;
    use risk_engine::RiskScope;
    match controls
        .state_at(RiskScope::Node)
        .max(controls.state_at(RiskScope::Strategy(tag)))
    {
        TradingState::Active => Trading::Open,
        TradingState::ReduceOnly => Trading::ReduceOnly,
        TradingState::Halted => Trading::Halted,
    }
}

/// The strategy and its own number of a strategy's node timer id.
fn strategy_timer_of(id: TimerId) -> Result<(StrategyTag, u16), TurnError> {
    // The lower half of a node timer id is the engine's own number.
    let number =
        u32::try_from(id.get() & u64::from(u32::MAX)).map_err(|_| failed(Code::InvariantViolation))?;
    Ok(split_timer_number(number))
}

impl<S: Strategy> Production<S> {
    pub(super) fn run_strategies(
        &mut self,
        received: &ReceivedInput,
        event: Event<'_>,
        mut state: Write<'_, StrategyState>,
        views: &StrategyViews<'_, ProductionChain>,
        mut out: StrategyEmitter<'_, ProductionChain>,
    ) -> Result<(), TurnError> {
        if let Event::Fact(Fact::TimerRearmed(armed)) = event {
            if is_strategy_timer(armed.timer_id) {
                let (tag, local) = strategy_timer_of(armed.timer_id)?;
                state.get_mut().timer_rearmed(tag, local, armed.scheduled_at);
            }
            return Ok(());
        }
        let execution = views.execution.get();
        let mut only = None;
        let told = match event {
            Event::Fact(Fact::Data(DataFact::Admitted(admitted))) => Told::Observation(admitted),
            Event::Fact(Fact::Fee(change)) => Told::Fee {
                change,
                owner: fee_owner(execution, change),
            },
            Event::Fact(Fact::Movement(change)) => Told::Movement(change),
            Event::Fact(Fact::Conversion(change)) => Told::Conversion(change),
            Event::Input(Input::Timer(fired)) if is_strategy_timer(fired.timer_id) => {
                let (tag, local) = strategy_timer_of(fired.timer_id)?;
                only = Some(tag);
                Told::Timer {
                    local,
                    scheduled_at: fired.scheduled_at,
                }
            }
            Event::Input(_) | Event::Fact(_) => return Ok(()),
        };

        self.orders.clear();
        self.orders.extend(execution.orders().map(|tracked| PlacedOrder {
            strategy: tracked.clearance().strategy,
            order: tracked.order().clone(),
        }));
        self.attribution.clear();
        for position in views.risk.get().positions() {
            let quantity = position
                .bought
                .to_decimal()
                .checked_sub(position.sold.to_decimal())
                .ok_or_else(|| failed(Code::ArithmeticOverflow))?;
            if quantity != Decimal::ZERO {
                self.attribution.push(AttributedPosition {
                    strategy: position.strategy,
                    instrument: position.instrument,
                    quantity,
                });
            }
        }

        let portfolio: &PortfolioState = views.portfolio.get();
        let controls = views.controls.get();
        let (data, orders, attribution) = (views.data.get(), &self.orders, &self.attribution);
        let state = state.get_mut();
        with_books(portfolio, |books| {
            for (tag, strategy) in &self.strategies {
                if only.is_some_and(|only| only != *tag) {
                    continue;
                }
                let inputs = Inputs {
                    now: received.now,
                    trading: trading(controls, *tag),
                    data,
                    views: Views {
                        orders,
                        books,
                        attribution,
                    },
                };
                strategy_engine::deliver(state, *tag, strategy, &inputs, told, &mut out).map_err(failure)?;
            }
            Ok(())
        })
    }
}
