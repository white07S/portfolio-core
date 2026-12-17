#![doc = include_str!("../README.md")]

mod accounting;
mod booking;
mod books;
mod code;
mod controls;
mod data;
mod dispatch;
mod durable;
mod emit;
mod execution;
mod message;
mod production;
mod risk;
mod saved;
mod schedule;
mod state;
mod strategy;
mod subscriptions;
mod turn;
pub mod wire;

#[cfg(doctest)]
mod compile_fail;

pub use accounting::{
    BookAccounting, account_end, account_row, confirmation, fee_owner, overdue_fee_account,
    overdue_fees_resolved, requested_report,
};
pub use booking::{Books, accounting_code, booking_code};
pub use books::PortfolioSnapshot;
pub use bus::{InvalidCapacity, QueueFull};
pub use code::{Code, Correlation, Scope, StrategyTag, TurnError};
pub use controls::{
    AUDIT_LOG_VENUE, BreachHold, ControlsStateSnapshot, StandingLimits, approval_decision, audit_log_health,
    breach_hold, controls_timer_owner, killed_scope, risk_scope, submit_code,
};
pub use controls_engine::{ApprovalStatus, ApprovalTerms, DecisionCode, EvidenceKind, RequiredRole};
pub use data::{DataSnapshot, hold_code};
pub use dispatch::{DispatchGuard, Eligibility};
pub use durable::{
    Durable, DurableTurn, InputData, KernelData, NodeData, OutputData, Persist, RecordError, Recorder,
    RestoreError, StateData, StateRefused, TimerData, decode_snapshot, decode_turn, received_input,
};
pub use emit::{
    ControlsEmitter, DataEmitter, ExecutionEmitter, Mailbox, PortfolioEmitter, RiskEmitter, StrategyEmitter,
    ValidatorsEmitter, book_report_code,
};
pub use execution::{CommandData, ExecutionSnapshot, execution_code, fill_code, report_row};
pub use execution_engine::Query;
pub use market_data::SourceTag;
pub use message::{
    Approval, ApprovalFact, BreachCause, Chain, CommandResult, Completeness, DataFact, Delivery, Engine,
    Evidence, Fact, Finding, HoldChange, HoldRequest, Input, LifecycleInput, MAX_ENVELOPE_ALIGN,
    MAX_ENVELOPE_BYTES, MarketData, Message, Notice, OperatorCommand, OperatorInput, OperatorRefusal,
    OrderChange, Output, OutputEnvelope, PrincipalTag, Reason, ReceivedInput, ReconciliationResult,
    ReconciliationRow, Restriction, Severity, StrategyRecord, TimerRequest, TradingState, VenueFact,
};
pub use portfolio_engine::{
    AccountingId, AccountingInput, AccountingRefusal, AdoptionChange, AdoptionTerms, CashConversion,
    Confirmation, ConversionChange, ConversionLeg, FeeChange, MovementChange, PortfolioChange, Refused,
};
pub use production::{
    Cleared, MAX_PRODUCTION_BOOKS, Passed, Production, ProductionChain, ProductionError, ProductionGuard,
};
pub use risk::RiskSnapshot;
pub use schedule::{
    DEFAULT_TIMER_BURST_LIMIT, Selection, controls_timer, coverage_timer, data_timer, portfolio_timer,
    portfolio_timer_book, report_timer_book, report_timer_id, strategy_timer,
};
pub use state::{
    ControlsState, ControlsViews, DataViews, ExecutionViews, FillViews, Kernel, NodeState, Partitions,
    PortfolioViews, RiskViews, StateConfig, StateError, StrategyViews, Views,
};
pub use strategy::{StrategySnapshot, refusal_code};
pub use subscriptions::{SubscriptionError, Subscriptions, Tag};
pub use turn::{Candidate, Engines, Event, Node, NodeConfig, NodeError, Verdict};
