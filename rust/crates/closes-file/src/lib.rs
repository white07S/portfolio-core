#![doc = include_str!("../README.md")]

mod file;
mod settings;
mod source;

pub use settings::ClosesSettings;
pub use source::{ClosesFault, ClosesFaultKind, ClosesSource, StartError};
