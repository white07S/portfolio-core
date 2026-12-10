#![doc = include_str!("../README.md")]

mod common;
mod crossover;
mod reversion;

pub use common::ParameterError;
pub use crossover::MovingAverageCrossover;
pub use reversion::MidpointMeanReversion;
