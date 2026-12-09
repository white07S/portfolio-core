//! The node's clients of a broker connector. See the README for the contract.

mod data_client;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
mod http;
mod orders_client;
mod result;
mod settings;

pub use data_client::{DataClient, DataFault, DataFaultKind, DataSources, Position, StartError};
pub use orders_client::{ConnectError, OrdersClient};
pub use settings::{
    AccessSetting, Auth, BarsOfSetting, ConnectorClientSettings, DataClientSettings, DataStreamSettings,
    OrdersClientSettings, RetrySettings,
};
