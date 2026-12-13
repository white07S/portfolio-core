//! The transactional outbox: a service writes an event in the same database transaction as its
//! state, and a relay publishes it to NATS JetStream afterwards.
//!
//! Publishing after the commit loses the event if the process dies in between; publishing before
//! it announces state that may never exist. Here the event row commits with the state
//! ([`insert`]), and [`Relay`] publishes committed rows, so a crash delays an event but never
//! loses or invents one.
//!
//! # At least once, deduplicated within a window
//!
//! The relay publishes with `Nats-Msg-Id` set to the event's id, waits for JetStream's
//! acknowledgement, then marks the row sent. If the process dies, or the mark is lost, after the
//! publish, the row is published again; JetStream drops it as a duplicate. JetStream remembers ids
//! only for the stream's `duplicate_window` (two minutes by default). A republish after that
//! window is stored again, so readers see exactly one message only if the outage between the
//! publish and the restart is shorter than the window. Set the window longer than the longest
//! outage you accept, and have consumers deduplicate by event id: that is the guarantee that
//! holds without a time limit.
//!
//! # Retries, parking and alerts
//!
//! A failed publish is retried with exponential backoff, at most `max_attempts` times. A row that
//! used them up is parked: the relay does not publish it, nor the rows behind it, so order is
//! kept. Every unsent row older than `budget`, parked or waiting behind one, calls the alert hook.
//! To resume a parked row, once its cause is fixed, run as the relay's role:
//! `SET LOCAL outbox.relay = 'on'; UPDATE outbox SET attempts = 0, next_attempt_at = now() WHERE id = '...';`
//!
//! # Setup
//!
//! 1. Copy [`MIGRATION`] into your migrations.
//! 2. Create a stream that captures the subjects your events use.
//! 3. Call [`insert`] inside the transaction that changes your state.
//! 4. Run a [`Relay`] ([`Relay::run`]) in one or more processes; only one publishes at a time.
//!
//! # Ordering
//!
//! Rows are published in insertion order (`seq`). Two transactions that run at the same time may
//! commit in the opposite order of their `seq`, and the relay can then publish the later `seq`
//! first. Events written in one transaction, or in transactions that do not overlap, keep their
//! order. A failed row holds back the rows behind it until it is sent.
//!
//! # `PgBouncer`
//!
//! The crate keeps no session state: it uses transaction-scoped settings and locks only
//! (`set_config(.., true)`, `pg_try_advisory_xact_lock`), no `LISTEN`, and runs its queries
//! without server-side prepared statements, so it works behind `PgBouncer` in transaction mode.
//! Also disable the statement cache on your pool (`PgConnectOptions::statement_cache_capacity(0)`).

mod relay;
mod write;

pub use relay::{Relay, RelayConfig, Stall, StuckEvent};
pub use write::insert;

/// The SQL that creates the `outbox` table, its index and its row-level security policies.
pub const MIGRATION: &str = include_str!("../migrations/0001_outbox.sql");

/// Why the outbox could not read or write a row.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("invalid relay configuration: {0}")]
    Config(String),
    #[error("could not encode the envelope: {0}")]
    Encode(#[from] serde_json::Error),
}
