//! After a request is accepted: spend its nonce, publish its envelope.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use clock::{Clock, Timestamp};
use contracts::{EventId, Subject};
use facts_nats::NatsPublisher;
use tokio::sync::Mutex;

use crate::rules::Accepted;

/// Most nonces remembered at once for one credential. Only authenticated requests take a place,
/// and a credential that fills its own places holds no other credential back.
const NONCES_PER_CREDENTIAL: usize = 4096;

/// The broker did not confirm that it stored the envelope. It may still have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the envelope was not confirmed as published")]
pub struct PublishError;

/// Where envelopes go: [`facts_nats::NatsPublisher`], or your own.
pub trait Publish: Send + Sync + 'static {
    /// Publish `payload` on `subject` with `id` as the broker's message id. `Ok` only once the
    /// broker has stored it.
    fn publish(
        &self,
        subject: &Subject,
        id: &EventId,
        payload: Vec<u8>,
    ) -> impl Future<Output = Result<(), PublishError>> + Send;
}

impl Publish for NatsPublisher {
    async fn publish(&self, subject: &Subject, id: &EventId, payload: Vec<u8>) -> Result<(), PublishError> {
        NatsPublisher::publish(self, subject.as_str().to_owned(), id.as_str(), payload)
            .await
            .map_err(|_| PublishError)
    }
}

/// Why a request got no "ok".
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// Every refusal of the request itself, whatever its cause.
    #[error("unauthorised")]
    Unauthorised,
    /// The credential has too many requests within their age limit to remember another.
    #[error("busy")]
    Busy,
    #[error("not published")]
    NotPublished,
}

/// The nonces spent so far (a bounded number for each credential) and the way to the broker. It holds no state of what the requests
/// are about and decides nothing: it remembers only the nonces of requests still young enough to
/// be replayed.
pub struct Gate<P, C> {
    publisher: P,
    clock: C,
    publish_timeout: Duration,
    /// For each credential, its nonces to the last time their request is acceptable, in
    /// milliseconds.
    spent: Mutex<HashMap<String, HashMap<String, i64>>>,
}

impl<P: Publish, C: Clock + Send + Sync + 'static> Gate<P, C> {
    #[must_use]
    pub fn new(publisher: P, clock: C, publish_timeout_ms: u64) -> Self {
        Self {
            publisher,
            clock,
            publish_timeout: Duration::from_millis(publish_timeout_ms),
            spent: Mutex::new(HashMap::new()),
        }
    }

    /// Whole milliseconds since the Unix epoch, by this gate's clock.
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        milliseconds(self.clock.now())
    }

    #[must_use]
    pub fn publish_timeout(&self) -> Duration {
        self.publish_timeout
    }

    /// Spends the nonce of `accepted` and publishes its envelope. `Ok` is the envelope's id.
    ///
    /// A request is good for one attempt: after [`Refused::NotPublished`] sign a new one. The
    /// envelope carries the signing time, so a request signed again is another delivery, not a
    /// repeat of the first: only the same bytes sent again are the same delivery.
    pub async fn deliver(&self, accepted: Accepted) -> Result<EventId, Refused> {
        {
            let mut spent = self.spent.lock().await;
            // Read again under the lock: no nonce is forgotten while its request could still pass.
            let now = self.now_ms();
            if accepted.acceptable_until_ms < now {
                return Err(Refused::Unauthorised);
            }
            spent.retain(|_, nonces| {
                nonces.retain(|_, until| *until >= now);
                !nonces.is_empty()
            });
            let nonces = spent.entry(accepted.credential).or_default();
            if nonces.contains_key(&accepted.nonce) {
                return Err(Refused::Unauthorised);
            }
            if nonces.len() >= NONCES_PER_CREDENTIAL {
                return Err(Refused::Busy);
            }
            nonces.insert(accepted.nonce, accepted.acceptable_until_ms);
        }
        let envelope = accepted.envelope;
        let payload = envelope.encode().map_err(|_| Refused::NotPublished)?.into_bytes();
        let publish = self.publisher.publish(&envelope.subject, &envelope.id, payload);
        match tokio::time::timeout(self.publish_timeout, publish).await {
            Ok(Ok(())) => Ok(envelope.id),
            Ok(Err(PublishError)) | Err(_) => Err(Refused::NotPublished),
        }
    }
}

fn milliseconds(now: Timestamp) -> i64 {
    now.unix_nanos().div_euclid(1_000_000)
}
