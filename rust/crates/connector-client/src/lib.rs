//! The node's clients of a broker connector. See the README for the contract.

#[cfg(any(test, feature = "test-support"))]
pub mod fake;
mod orders_client;
mod result;
mod settings;

pub use orders_client::{ConnectError, OrdersClient};
pub use settings::{AccessSetting, Auth, ConnectorClientSettings, OrdersClientSettings};
