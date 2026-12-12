#![doc = include_str!("../README.md")]

mod adoptions;
mod classifications;
mod file;
mod movements;
mod poll;
mod settings;

pub use adoptions::{AdoptionsFaultKind, AdoptionsSource, AdoptionsStartError, read_adoptions};
pub use classifications::{
    ClassificationsFault, ClassificationsFaultKind, ClassificationsSource, ClassificationsStartError,
};
pub use movements::{
    MovementRow, MovementsFault, MovementsFaultKind, MovementsSource, ReadError, StartError, read_movements,
};
pub use poll::Fault;
pub use settings::{AdoptionsSettings, ClassificationsSettings, MovementsSettings};
