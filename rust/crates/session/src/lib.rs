#![doc = include_str!("../README.md")]
mod config;
mod ids;
mod machine;
mod reason;
mod time;

pub use config::{
    Config, ConfigError, Heartbeat, HeartbeatRange, MAX_HEARTBEAT, MIN_HEARTBEAT, PeerSet, Role, Timeouts,
};
pub use ids::{CompId, InvalidCompId, MAX_COMP_ID_LEN, SeqNum, TestReqId};
pub use machine::{Action, Body, Delivered, Event, Msg, Phase, Refusal, Request, Session, step};
pub use reason::{Garbled, LogoutReason, RejectReason};
pub use time::Timestamp;
