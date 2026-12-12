#![doc = include_str!("../README.md")]
mod codec;
mod config;
mod connection;
mod report;
mod socket;
#[cfg(test)]
mod test_support;
mod timer;
mod transport;

pub use codec::{
    AppCodec, AppDecodeError, AppMsgType, EncodeError, InvalidAppMsgType, MAX_APP_DEPTH, MAX_APP_PAYLOAD,
    MAX_DEPTH, MAX_LINE, decode, encode,
};
pub use config::{Backoff, TransportConfig};
pub use report::{
    ConnectFailure, ConnectionId, IoFailure, PeerProblem, RefuseReason, Report, Reports, StreamFailure,
};
pub use socket::{check_acceptor_socket_path, check_socket_path};
pub use transport::{Endpoint, TransportError, accept, accept_with_clock, initiate, initiate_with_clock};
