//! The relay: reads unsent rows in order, publishes them, marks them sent.

use std::future::Future;
use std::time::Duration;

use async_nats::HeaderMap;
use async_nats::header::NATS_MESSAGE_ID;
use async_nats::jetstream::Context;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::Error;

/// How the relay reads, retries and gives up on rows.
#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// Most rows published per cycle.
    pub batch_size: u32,
    /// How long to wait for JetStream's acknowledgement of one publish.
    pub ack_timeout: Duration,
    /// Wait before the first retry of a failed row; doubled after each failure.
    pub backoff_base: Duration,
    /// Longest wait between retries.
    pub backoff_max: Duration,
    /// Publish attempts a row gets. After that many failures the row is parked: the relay stops
    /// publishing it, and the rows behind it, until an operator resets its `attempts` (see the
    /// crate docs). The alert hook is the signal to do so.
    pub max_attempts: u32,
    /// How long a row may stay unsent, from its insertion, before the alert hook is called.
    /// Every unsent row is checked, not only the ones the relay is about to publish.
    pub budget: Duration,
    /// How long [`Relay::run`] sleeps when there was nothing to send.
    pub poll_interval: Duration,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            batch_size: 100,
            ack_timeout: Duration::from_secs(5),
            backoff_base: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),
            max_attempts: 20,
            budget: Duration::from_secs(300),
            poll_interval: Duration::from_millis(500),
        }
    }
}

impl RelayConfig {
    /// Refuses a configuration that would make the relay spin or do nothing.
    fn validate(&self) -> Result<(), Error> {
        let bad = |why: &str| Err(Error::Config(why.to_owned()));
        if self.batch_size == 0 {
            return bad("batch_size must be at least 1");
        }
        if self.max_attempts == 0 {
            return bad("max_attempts must be at least 1");
        }
        if self.ack_timeout.is_zero() {
            return bad("ack_timeout must be positive");
        }
        if self.poll_interval.is_zero() {
            return bad("poll_interval must be positive");
        }
        if self.budget.is_zero() {
            return bad("budget must be positive");
        }
        if self.backoff_max < self.backoff_base {
            return bad("backoff_max must not be shorter than backoff_base");
        }
        Ok(())
    }
}

/// An event that is still unsent past its budget, as the alert hook sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckEvent {
    pub id: String,
    pub subject: String,
    /// Publish attempts so far.
    pub attempts: u32,
    /// Why the last attempt failed, if there was one.
    pub last_error: Option<String>,
}

/// Why the oldest unsent row is holding back delivery, without the broker's error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stall {
    /// Unsent for longer than [`RelayConfig::budget`]; the relay still tries it.
    Overdue,
    /// Its attempts are used up: it and the rows behind it wait for a reset.
    Parked,
}

/// Publishes outbox rows to JetStream.
pub struct Relay {
    pool: PgPool,
    jetstream: Context,
    config: RelayConfig,
    alert: Box<dyn Fn(&StuckEvent) + Send + Sync>,
}

/// One unsent row, as the relay reads it.
struct Unsent {
    seq: i64,
    id: String,
    subject: String,
    payload: String,
    attempts: u32,
    due: bool,
}

impl Unsent {
    fn read(row: &PgRow) -> Result<Self, sqlx::Error> {
        let attempts: i32 = row.try_get("attempts")?;
        Ok(Self {
            seq: row.try_get("seq")?,
            id: row.try_get("id")?,
            subject: row.try_get("subject")?,
            payload: row.try_get("payload")?,
            attempts: u32::try_from(attempts).unwrap_or(0),
            due: row.try_get("due")?,
        })
    }
}

impl Relay {
    /// `alert` is called for each row that is still unsent after `config.budget`, whether or not
    /// the relay has reached it. It runs inside the relay's cycle: keep it quick (send a notice,
    /// bump a metric) and do not block. It is called at least once per row: a crash right after
    /// the call, before the cycle commits, may repeat it.
    ///
    /// Fails if `config` is unusable (a zero batch size, a zero poll interval, ...).
    pub fn new(
        pool: PgPool,
        jetstream: Context,
        config: RelayConfig,
        alert: impl Fn(&StuckEvent) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        config.validate()?;
        Ok(Self {
            pool,
            jetstream,
            config,
            alert: Box::new(alert),
        })
    }

    /// Publishes until `shutdown` completes. A cycle in progress finishes first. A database error
    /// ends the loop and is returned: the caller restarts the relay; unsent rows stay in place.
    /// A cycle holds one transaction open while it waits for the broker, so do not set an
    /// idle-in-transaction timeout shorter than `ack_timeout` times `batch_size`.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) -> Result<(), Error> {
        tokio::pin!(shutdown);
        loop {
            let sent = self.run_once().await?;
            // A full batch means more is waiting: do not sleep, but still look at `shutdown`.
            let full = usize::try_from(self.config.batch_size).is_ok_and(|n| sent >= n);
            let pause = if full {
                Duration::ZERO
            } else {
                self.config.poll_interval
            };
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    /// One cycle: publish what is due, in order, and return how many rows were sent.
    ///
    /// The cycle is one transaction holding a transaction-scoped advisory lock; another relay
    /// running at the same time finds the lock taken and returns 0. A row whose publish fails
    /// records the failure and its next attempt time, and ends the cycle so later rows do not
    /// overtake it.
    pub async fn run_once(&self) -> Result<usize, Error> {
        let mut tx = self.begin().await?;
        let locked: bool = // One lock per outbox table (its oid), so services sharing a database do not contend.
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock('outbox'::regclass::oid::bigint)")
            .persistent(false)
            .fetch_one(&mut *tx)
            .await?;
        if !locked {
            tx.rollback().await?;
            return Ok(0);
        }

        self.alert_overdue(&mut tx).await?;

        let rows = self.read_unsent(&mut tx).await?;
        let mut sent = 0;
        for row in rows
            .iter()
            .take_while(|r| r.due && r.attempts < self.config.max_attempts)
        {
            match self.publish(row).await {
                Ok(()) => {
                    sqlx::query(
                        "UPDATE outbox SET sent_at = clock_timestamp(), last_error = NULL WHERE seq = $1",
                    )
                    .bind(row.seq)
                    .persistent(false)
                    .execute(&mut *tx)
                    .await?;
                    sent = usize::saturating_add(sent, 1);
                }
                Err(reason) => {
                    let wait = backoff(&self.config, row.attempts);
                    sqlx::query(
                        "UPDATE outbox SET attempts = attempts + 1, last_error = $2, \
                         next_attempt_at = clock_timestamp() + ($3::bigint)::float8 * interval '1 millisecond' \
                         WHERE seq = $1",
                    )
                    .bind(row.seq)
                    .bind(reason)
                    .bind(millis(wait))
                    .persistent(false)
                    .execute(&mut *tx)
                    .await?;
                    break;
                }
            }
        }
        tx.commit().await?;
        Ok(sent)
    }

    /// What holds the outbox back now, judged by the oldest unsent row, or `None`. Unlike the
    /// alert hook, which is called once for a row, this answers from the table every time: a row
    /// that parks after its alert, or before this process started, is still reported. It needs a
    /// second connection of the pool while a cycle is running.
    pub async fn stall(&self) -> Result<Option<Stall>, Error> {
        let mut tx = self.begin().await?;
        let oldest: Option<(i32, bool)> = sqlx::query_as(
            "SELECT attempts, now() - created_at > ($1::bigint)::float8 * interval '1 millisecond' \
             FROM outbox WHERE sent_at IS NULL ORDER BY seq LIMIT 1",
        )
        .bind(millis(self.config.budget))
        .persistent(false)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(oldest.and_then(|(attempts, overdue)| {
            if u32::try_from(attempts).unwrap_or(0) >= self.config.max_attempts {
                Some(Stall::Parked)
            } else {
                overdue.then_some(Stall::Overdue)
            }
        }))
    }

    /// A transaction that row-level security lets read and update the outbox.
    async fn begin(&self) -> Result<Transaction<'_, Postgres>, Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('outbox.relay', 'on', true)")
            .persistent(false)
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    /// Calls the hook for every unsent row past its budget that has not been alerted yet, wherever
    /// it sits in the queue, and records that it was.
    async fn alert_overdue(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
        let rows = sqlx::query(
            "SELECT seq, id, subject, attempts, last_error FROM outbox \
             WHERE sent_at IS NULL AND alerted_at IS NULL \
               AND now() - created_at > ($2::bigint)::float8 * interval '1 millisecond' \
             ORDER BY seq LIMIT $1",
        )
        .bind(i64::from(self.config.batch_size))
        .bind(millis(self.config.budget))
        .persistent(false)
        .fetch_all(&mut **tx)
        .await?;
        for row in &rows {
            let attempts: i32 = row.try_get("attempts")?;
            (self.alert)(&StuckEvent {
                id: row.try_get("id")?,
                subject: row.try_get("subject")?,
                attempts: u32::try_from(attempts).unwrap_or(0),
                last_error: row.try_get("last_error")?,
            });
            sqlx::query("UPDATE outbox SET alerted_at = now() WHERE seq = $1")
                .bind(row.try_get::<i64, _>("seq")?)
                .persistent(false)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }

    async fn read_unsent(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Vec<Unsent>, Error> {
        let rows = sqlx::query(
            "SELECT seq, id, subject, payload, attempts, \
                    next_attempt_at <= now() AS due \
             FROM outbox WHERE sent_at IS NULL ORDER BY seq LIMIT $1",
        )
        .bind(i64::from(self.config.batch_size))
        .persistent(false)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows.iter().map(Unsent::read).collect::<Result<_, _>>()?)
    }

    /// Publishes one row and waits for the acknowledgement; the error is the text to record.
    async fn publish(&self, row: &Unsent) -> Result<(), String> {
        let mut headers = HeaderMap::new();
        headers.insert(NATS_MESSAGE_ID, row.id.as_str());
        let publish = async {
            let ack = self
                .jetstream
                .publish_with_headers(row.subject.clone(), headers, row.payload.clone().into())
                .await
                .map_err(|e| format!("publish: {e}"))?;
            ack.await.map_err(|e| format!("acknowledgement: {e}"))?;
            Ok(())
        };
        // One deadline for sending and for the acknowledgement, so a broker that is away cannot
        // hold the cycle (and its lock) open.
        tokio::time::timeout(self.config.ack_timeout, publish)
            .await
            .unwrap_or_else(|_| Err("no acknowledgement in time".to_owned()))
    }
}

/// The wait after `attempts` failures: the base, doubled for each earlier failure, capped.
fn backoff(config: &RelayConfig, attempts: u32) -> Duration {
    let factor = 2u32.saturating_pow(attempts.min(31));
    config.backoff_base.saturating_mul(factor).min(config.backoff_max)
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_is_capped() {
        let c = RelayConfig {
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(10),
            ..RelayConfig::default()
        };
        let waits: Vec<_> = [0, 1, 2, 3, 4, 100].map(|n| backoff(&c, n).as_secs()).into();
        assert_eq!(waits, [1, 2, 4, 8, 10, 10]);
    }

    #[test]
    fn an_unusable_config_is_refused() {
        let d = RelayConfig::default;
        assert!(d().validate().is_ok());
        let zero = Duration::ZERO;
        for config in [
            RelayConfig { batch_size: 0, ..d() },
            RelayConfig {
                max_attempts: 0,
                ..d()
            },
            RelayConfig {
                poll_interval: zero,
                ..d()
            },
            RelayConfig {
                ack_timeout: zero,
                ..d()
            },
            RelayConfig { budget: zero, ..d() },
            RelayConfig {
                backoff_base: Duration::from_secs(2),
                backoff_max: Duration::from_secs(1),
                ..d()
            },
        ] {
            assert!(matches!(config.validate(), Err(Error::Config(_))), "{config:?}");
        }
    }
}
