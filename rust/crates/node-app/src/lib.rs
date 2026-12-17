#![doc = include_str!("../README.md")]

mod accounting;
mod audit;
mod config;
mod data;
mod deliveries;
mod endpoints;
mod facts;
mod inbound;
mod left_out;
#[cfg(test)]
#[path = "../tests/support/logon.rs"]
mod logon;
mod migrate;
mod notices;
mod opening;
mod queries;
mod relay;
mod runner;
mod start;
mod store;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

pub use accounting_file::{
    AdoptionsFaultKind, AdoptionsStartError, ClassificationsFault, ClassificationsFaultKind,
    ClassificationsStartError, MovementsFault, MovementsFaultKind, StartError as MovementsStartError,
};
pub use audit::Error as ProjectionError;
pub use config::{
    Config, ConfigError,
    chain::{Implementation, NoStrategy},
    reader::{JournalReader, ReaderError},
};
pub use connector_client::{QueryConnectError, QueryLoad};
pub use data::{Error as InputError, Fault as InputFault};
pub use left_out::{LeftOutReport, LeftOutStatus};
pub use migrate::{MigrationError, Roles, migrate};
pub use notices::{Error as DeliveryError, NoticePoster};
pub use outbox::Stall as PublicationStall;
pub use queries::QueryFaultCode;
pub use relay::Error as PublicationError;
pub use runner::Error as RunnerError;
pub use start::{Error, Running, Status, start, start_full, start_full_with_poster, start_with_poster};
