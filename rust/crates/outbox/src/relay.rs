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
    /// How long a row may stay unsent, from its insertion, before the alert hook is called.
    /// The relay keeps retrying it, at `backoff_max`, after that.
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
            budget: Duration::from_secs(300),
            poll_interval: Duration::from_millis(500),
        }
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
    over_budget: bool,
    alerted: bool,
    last_error: Option<String>,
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
            over_budget: row.try_get("over_budget")?,
            alerted: row.try_get("alerted")?,
            last_error: row.try_get("last_error")?,
        })
    }
}

impl Relay {
    /// `alert` is called once for each row that is still unsent after `config.budget`. It runs
    /// inside the relay's cycle: keep it quick (send a notice, bump a metric) and do not block.
    /// It is called at least once: a crash right after the call may repeat it.
    pub fn new(
        pool: PgPool,
        jetstream: Context,
        config: RelayConfig,
        alert: impl Fn(&StuckEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            pool,
            jetstream,
            config,
            alert: Box::new(alert),
        }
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
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('outbox.relay', 'on', true)")
            .persistent(false)
            .execute(&mut *tx)
            .await?;
        let locked: bool = // One lock per outbox table (its oid), so services sharing a database do not contend.
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock('outbox'::regclass::oid::bigint)")
            .persistent(false)
            .fetch_one(&mut *tx)
            .await?;
        if !locked {
            tx.rollback().await?;
            return Ok(0);
        }

        let rows = self.read_unsent(&mut tx).await?;
        for row in rows.iter().filter(|r| r.over_budget && !r.alerted) {
            (self.alert)(&StuckEvent {
                id: row.id.clone(),
                subject: row.subject.clone(),
                attempts: row.attempts,
                last_error: row.last_error.clone(),
            });
            sqlx::query("UPDATE outbox SET alerted_at = now() WHERE seq = $1")
                .bind(row.seq)
                .persistent(false)
                .execute(&mut *tx)
                .await?;
        }

        let mut sent = 0;
        for row in rows.iter().take_while(|r| r.due) {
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

    async fn read_unsent(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Vec<Unsent>, Error> {
        let rows = sqlx::query(
            "SELECT seq, id, subject, payload, attempts, last_error, \
                    next_attempt_at <= now() AS due, \
                    now() - created_at > ($2::bigint)::float8 * interval '1 millisecond' AS over_budget, \
                    alerted_at IS NOT NULL AS alerted \
             FROM outbox WHERE sent_at IS NULL ORDER BY seq LIMIT $1",
        )
        .bind(i64::from(self.config.batch_size))
        .bind(millis(self.config.budget))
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
}
