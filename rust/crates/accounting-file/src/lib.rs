#![doc = include_str!("../README.md")]

mod adoptions;
mod classifications;
mod file;
mod movements;
mod poll;
mod settings;

pub use adoptions::{AdoptionsFaultKind, AdoptionsSource, AdoptionsStartError};
pub use classifications::{
    ClassificationsFault, ClassificationsFaultKind, ClassificationsSource, ClassificationsStartError,
};
pub use movements::{MovementsFault, MovementsFaultKind, MovementsSource, StartError};
pub use poll::Fault;
pub use settings::{AdoptionsSettings, ClassificationsSettings, MovementsSettings};
