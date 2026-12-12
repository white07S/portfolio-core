#![doc = include_str!("../README.md")]

mod accounting;
mod audit;
mod config;
mod data;
mod inbound;
mod migrate;
mod notices;
mod queries;
#[cfg_attr(not(test), allow(dead_code, reason = "assembled during supervised startup"))]
mod runner;
mod store;

pub use config::{Config, ConfigError};
pub use migrate::{MigrationError, Roles, migrate};
