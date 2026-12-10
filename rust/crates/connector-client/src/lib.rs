//! The node's clients of a broker connector. See the README for the contract.

mod data_client;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
mod http;
mod orders_client;
mod query_client;
mod result;
mod retry;
mod settings;

pub use data_client::{DataClient, DataFault, DataFaultKind, DataSources, Position, StartError};
pub use orders_client::{ConnectError, OrdersClient};
pub use query_client::{QueryClient, QueryConnectError, QueryFault, QueryFaultKind};
pub use settings::{
    AccessSetting, Auth, BarsOfSetting, BehaviourSetting, ConnectorClientSettings, DataClientSettings,
    DataStreamSettings, DuplicateSendSetting, OrdersClientSettings, RetrySettings,
};
