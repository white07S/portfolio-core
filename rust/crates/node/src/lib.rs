#![doc = include_str!("../README.md")]

mod code;
mod emit;
mod message;
mod schedule;
mod state;
mod subscriptions;
mod turn;

#[cfg(doctest)]
mod compile_fail;

pub use bus::{InvalidCapacity, QueueFull};
pub use code::{Code, Correlation, Scope, StrategyTag, TurnError};
pub use emit::{
    ControlsEmitter, DataEmitter, ExecutionEmitter, Mailbox, PortfolioEmitter, RiskEmitter, StrategyEmitter,
    ValidatorsEmitter,
};
pub use message::{
    Approval, Chain, CommandResult, DataFact, Delivery, Engine, Fact, HoldChange, HoldRequest, Input,
    LifecycleInput, MAX_ENVELOPE_ALIGN, MAX_ENVELOPE_BYTES, MarketData, Message, Notice, OperatorCommand,
    OperatorInput, OrderChange, Output, OutputEnvelope, PortfolioChange, PrincipalTag, Reason, ReceivedInput,
    ReconciliationResult, ReconciliationRow, Restriction, Severity, TimerRequest, TradingState, VenueFact,
};
pub use schedule::{DEFAULT_TIMER_BURST_LIMIT, Selection, controls_timer, coverage_timer, strategy_timer};
pub use state::{
    ControlsState, ControlsViews, DataViews, ExecutionViews, Kernel, NodeState, Partitions, PortfolioViews,
    RiskViews, StateConfig, StateError, StrategyViews, Views,
};
pub use subscriptions::{SubscriptionError, Subscriptions, Tag};
pub use turn::{Candidate, Engines, Event, Node, NodeConfig, NodeError, Verdict};
