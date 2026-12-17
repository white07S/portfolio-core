//! The node's clients of a broker connector. See the README for the contract.

#[cfg(any(test, feature = "test-support"))]
pub mod contract;
mod data_client;
mod declared;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
mod http;
mod liveness;
mod order_facts;
mod orders_client;
mod query_client;
mod result;
mod retry;
mod settings;

pub use data_client::{DataClient, DataFault, DataFaultKind, DataSources, Position, StartError};
pub use declared::{BehaviourMismatch, ListedVenue};
pub use liveness::{LivenessClient, LivenessStartError};
pub use order_facts::order_event_input;
pub use orders_client::{ConnectError, OrdersClient};
pub use query_client::{CashCode, QueryClient, QueryConnectError, QueryFault, QueryFaultKind, QueryLoad};
pub use settings::{
    AccessSetting, Auth, BarsOfSetting, BehaviourSetting, ConnectorClientSettings, ContractSetting,
    DataClientSettings, DataStreamSettings, DuplicateSendSetting, LeftOutBook, LeftOutSetting, MAX_HISTORY,
    OrdersClientSettings, RetrySettings, SessionSettings,
};
