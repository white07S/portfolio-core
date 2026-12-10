//! What one request does: check it, spend its nonce, publish its envelope.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use clock::{Clock, Timestamp};
use contracts::{EventId, Subject};
use facts_nats::NatsPublisher;
use tokio::sync::Mutex;

use crate::request::accept;
use crate::settings::{Checked, ConfigError, Settings};

/// Most nonces remembered at once. Only authenticated requests take a place.
const NONCES: usize = 4096;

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
    /// Too many requests are within their age limit to remember another.
    #[error("busy")]
    Busy,
    #[error("not published")]
    NotPublished,
}

/// The approval endpoint. It holds no approval state and decides nothing: it remembers only the
/// nonces of requests still young enough to be replayed.
pub struct Endpoint<P, C> {
    settings: Settings,
    checked: Checked,
    publisher: P,
    clock: C,
    /// (credential, nonce) to the last time its request is acceptable, in milliseconds.
    spent: Mutex<HashMap<(String, String), i64>>,
}

impl<P: Publish, C: Clock + Send + Sync + 'static> Endpoint<P, C> {
    /// Checks the settings and reads the key files.
    pub fn new(settings: &Settings, publisher: P, clock: C) -> Result<Self, ConfigError> {
        Ok(Self {
            checked: settings.check()?,
            settings: settings.clone(),
            publisher,
            clock,
            spent: Mutex::new(HashMap::new()),
        })
    }

    /// The address of `approval.listen`, to bind and give to [`Endpoint::serve`].
    #[must_use]
    pub fn listen(&self) -> SocketAddr {
        self.checked.listen
    }

    pub(crate) fn publish_timeout(&self) -> Duration {
        Duration::from_millis(self.settings.publish_timeout)
    }

    /// One request: `body` signed by `credential`. `Ok` is the id of the published envelope.
    ///
    /// A request is good for one attempt: after [`Refused::NotPublished`] sign a new one. If the
    /// first envelope did arrive after all, the node takes a repeated equal decision as one.
    pub async fn submit(&self, credential: &str, signature: &[u8], body: &[u8]) -> Result<EventId, Refused> {
        let now = milliseconds(self.clock.now());
        let accepted = accept(&self.settings, &self.checked, credential, signature, body, now)
            .ok_or(Refused::Unauthorised)?;
        {
            let mut spent = self.spent.lock().await;
            // Read again under the lock: no nonce is forgotten while its request could still pass.
            let now = milliseconds(self.clock.now());
            if accepted.acceptable_until_ms < now {
                return Err(Refused::Unauthorised);
            }
            spent.retain(|_, until| *until >= now);
            let key = (accepted.credential, accepted.nonce);
            if spent.contains_key(&key) {
                return Err(Refused::Unauthorised);
            }
            if spent.len() >= NONCES {
                return Err(Refused::Busy);
            }
            spent.insert(key, accepted.acceptable_until_ms);
        }
        let envelope = accepted.envelope;
        let payload = envelope.encode().map_err(|_| Refused::NotPublished)?.into_bytes();
        let publish = self.publisher.publish(&envelope.subject, &envelope.id, payload);
        match tokio::time::timeout(self.publish_timeout(), publish).await {
            Ok(Ok(())) => Ok(envelope.id),
            Ok(Err(PublishError)) | Err(_) => Err(Refused::NotPublished),
        }
    }
}

/// Whole milliseconds since the Unix epoch.
fn milliseconds(now: Timestamp) -> i64 {
    now.unix_nanos().div_euclid(1_000_000)
}
