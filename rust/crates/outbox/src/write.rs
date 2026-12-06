//! The write side: one insert, in the caller's transaction.

use contracts::Envelope;
use sqlx::PgConnection;

use crate::Error;

/// Writes `envelope` to the outbox on the caller's transaction.
///
/// Pass the transaction's connection (`&mut *tx`). The row becomes visible to the relay when, and
/// only when, that transaction commits. An envelope whose id is already in the outbox is refused
/// with a database error (unique violation): an id names one event.
pub async fn insert(conn: &mut PgConnection, envelope: &Envelope) -> Result<(), Error> {
    let payload = envelope.encode()?;
    sqlx::query("INSERT INTO outbox (id, subject, payload) VALUES ($1, $2, $3)")
        .bind(envelope.id.as_str())
        .bind(envelope.subject.as_str())
        .bind(payload)
        .persistent(false)
        .execute(conn)
        .await?;
    Ok(())
}
