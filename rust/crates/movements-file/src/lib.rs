#![doc = include_str!("../README.md")]

mod file;
mod settings;
mod source;

pub use settings::MovementsSettings;
pub use source::{MovementsFault, MovementsFaultKind, MovementsSource, StartError};
