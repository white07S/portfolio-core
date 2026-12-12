//! What `approval-http` and `operator-http` share: a signed request is checked once, here (its
//! signature, its age, its nonce), its envelope is published to the facts broker, and a
//! loopback-only HTTP/1 server answers with a fixed set of statuses. Each endpoint owns what its
//! request says and which envelope it becomes.
//!
//! This crate is the engine of those two endpoints; a program uses them, not this.

mod gate;
mod principal;
mod rules;
mod server;
mod settings;

pub use gate::{Gate, Publish, PublishError, Refused};
pub use principal::{Principal, authenticate, check_principals};
pub use rules::{Accepted, acceptable_until, content_id, verify};
pub use server::{Submit, Wire, serve};
pub use settings::{
    BrokerSettings, ScopeName, ScopeSettings, SettingError, check_broker, check_listen, check_publisher,
    covers, credential_name_ok, period, read_key,
};
