// The composition's side: the chain's types and each engine's output trait over an emitter.

use node::{Chain, ControlsEmitter, ExecutionEmitter, Partitions, RiskEmitter, StrategyEmitter};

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

impl Partitions for Test {
    type Data = Counter;
    type Strategy = Counter;
    type Risk = Counter;
    type Controls = Counter;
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
