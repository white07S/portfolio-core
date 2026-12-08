// The composition's side: the chain's types and each engine's output trait over an emitter.

use node::{
    Chain, Code, ControlsEmitter, ControlsState, ExecutionEmitter, HoldChange, HoldRequest, Partitions,
    RiskEmitter, StrategyEmitter, TradingState,
};

use crate::engines::{Counter, Refused, controls, execution, risk, strategy};

#[derive(Debug)]
pub struct Test;

impl Chain for Test {
    type Intent = strategy::Intent;
    type Passed = risk::Passed;
    type Cleared = controls::Cleared;
    type Command = execution::Command;

    fn command_id(_: &execution::Command) -> ids::CommandId {
        ids::CommandId::new("command-1").unwrap()
    }

    fn is_cancel(command: &execution::Command) -> bool {
        command.quantity() == 0
    }
}

/// Controls' partition: a counter and the place for the fault hold.
#[derive(Debug, Default)]
pub struct Holds(pub u32, pub Option<Code>);

impl cache::State for Holds {
    type Config = ();
    type Error = std::convert::Infallible;

    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }

    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
        self.1 = source.1;
    }
}

impl ControlsState for Holds {
    fn apply_fault_hold(&mut self, code: Code, _: clock::Timestamp) -> HoldChange {
        self.1 = Some(code);
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }

    fn fault_hold(&self) -> Option<Code> {
        self.1
    }
}

impl Partitions for Test {
    type Data = Counter;
    type Strategy = Counter;
    type Risk = Counter;
    type Controls = Holds;
    type Execution = Counter;
    type Portfolio = Counter;
}

impl strategy::Output for StrategyEmitter<'_, Test> {
    fn intent(&mut self, intent: strategy::Intent) -> Result<(), Refused> {
        StrategyEmitter::intent(self, intent).map_err(|_| Refused)
    }
}

impl risk::Output for RiskEmitter<'_, Test> {
    fn passed(&mut self, order: risk::Passed) -> Result<(), Refused> {
        RiskEmitter::passed(self, order).map_err(|_| Refused)
    }
}

impl controls::Output for ControlsEmitter<'_, Test> {
    fn cleared(&mut self, order: controls::Cleared) -> Result<(), Refused> {
        ControlsEmitter::cleared(self, order).map_err(|_| Refused)
    }
}

impl execution::Output for ExecutionEmitter<'_, Test> {
    fn command(&mut self, command: execution::Command) -> Result<(), Refused> {
        ExecutionEmitter::command(self, command).map_err(|_| Refused)
    }
}
