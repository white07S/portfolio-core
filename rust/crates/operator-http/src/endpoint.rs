//! What one request does: check it, spend its nonce, publish its envelope.

use std::net::SocketAddr;

use clock::Clock;
use contracts::EventId;
use signed_http::{Gate, Publish, Refused, Submit, Wire};

use crate::request::accept;
use crate::settings::{Checked, ConfigError, Settings};

/// The operator endpoint. It holds no state of the node and decides nothing: it remembers only
/// the nonces of requests still young enough to be replayed.
pub struct Endpoint<P, C> {
    checked: Checked,
    gate: Gate<P, C>,
}

impl<P: Publish, C: Clock + Send + Sync + 'static> Endpoint<P, C> {
    /// Checks the settings and reads the key files.
    pub fn new(settings: &Settings, publisher: P, clock: C) -> Result<Self, ConfigError> {
        Ok(Self {
            checked: settings.check()?,
            gate: Gate::new(publisher, clock, settings.publish_timeout),
        })
    }

    /// The address of `operator.listen`, to bind and give to [`Endpoint::serve`].
    #[must_use]
    pub fn listen(&self) -> SocketAddr {
        self.checked.listen
    }

    /// One request: `body` signed by `credential`. `Ok` is the id of the published envelope.
    ///
    /// A request is good for one attempt: after [`Refused::NotPublished`] sign a new one. The
    /// same request sent again is the same delivery (the same envelope, which the inbox admits
    /// once), but a command signed again at another time has another signing time, so another
    /// envelope: if the first did arrive after all, the node receives the command twice. (The
    /// envelope holds no nonce: a new nonce at the same signing time is the same envelope.)
    pub async fn submit(&self, credential: &str, signature: &[u8], body: &[u8]) -> Result<EventId, Refused> {
        let accepted = accept(&self.checked, credential, signature, body, self.gate.now_ms())
            .ok_or(Refused::Unauthorised)?;
        self.gate.deliver(accepted).await
    }

    /// Serve `listener` until `shutdown` completes, then finish the open connections. It needs a
    /// Tokio runtime with timers. A listener that is not on a loopback address is refused, and
    /// nothing is served: the endpoint speaks plain HTTP.
    pub async fn serve(
        self,
        listener: tokio::net::TcpListener,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> Result<(), ConfigError> {
        let wire = Wire {
            path: "/commands",
            credential_header: "operator-credential",
            signature_header: "operator-signature",
            publish_timeout: self.gate.publish_timeout(),
        };
        signed_http::serve(self, wire, listener, shutdown)
            .await
            .map_err(|_| ConfigError::PlaintextNotLoopback)
    }
}

impl<P: Publish, C: Clock + Send + Sync + 'static> Submit for Endpoint<P, C> {
    async fn submit(&self, credential: &str, signature: &[u8], body: &[u8]) -> Result<EventId, Refused> {
        Endpoint::submit(self, credential, signature, body).await
    }
}
