//! A signed-request endpoint over HTTP/1, bounded in size, time and number of connections.

use std::convert::Infallible;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use contracts::EventId;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::gate::Refused;
use crate::settings::SettingError;

/// Connections served at once; more wait to be accepted.
const CONNECTIONS: usize = 32;
/// Largest request body.
const MAX_BODY: usize = 4096;
/// For the headers, and again for the body.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The wait after a failed accept, such as when the process is out of descriptors.
const ACCEPT_AGAIN: Duration = Duration::from_secs(1);

/// An endpoint's own part: what a signed request means.
pub trait Submit: Send + Sync + 'static {
    /// One request: `body` signed by `credential`. `Ok` is the id of the published envelope.
    fn submit(
        &self,
        credential: &str,
        signature: &[u8],
        body: &[u8],
    ) -> impl Future<Output = Result<EventId, Refused>> + Send;
}

/// How an endpoint is addressed.
#[derive(Debug, Clone, Copy)]
pub struct Wire {
    /// The path `POST` goes to, such as `/approvals`.
    pub path: &'static str,
    /// The header naming the credential.
    pub credential_header: &'static str,
    /// The header holding the base64 of the signature.
    pub signature_header: &'static str,
    /// How long the endpoint waits for the broker.
    pub publish_timeout: Duration,
}

/// Serve `listener` until `shutdown` completes, then finish the open connections. It needs a
/// Tokio runtime with timers. A listener that is not on a loopback address is refused, and
/// nothing is served: the endpoint speaks plain HTTP.
pub async fn serve<E: Submit>(
    endpoint: E,
    wire: Wire,
    listener: TcpListener,
    shutdown: impl Future<Output = ()>,
) -> Result<(), SettingError> {
    if !listener
        .local_addr()
        .is_ok_and(|address| address.ip().is_loopback())
    {
        return Err(SettingError::PlaintextNotLoopback);
    }
    let endpoint = Arc::new(endpoint);
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    // Headers, body and publish have their own limits; this ends a peer that does not read.
    let longest = wire
        .publish_timeout
        .saturating_add(READ_TIMEOUT.saturating_mul(3));
    let mut connections = JoinSet::new();
    let mut shutdown = pin!(shutdown);
    loop {
        while connections.try_join_next().is_some() {}
        let accepted = async {
            let slot = slots.clone().acquire_owned().await.ok()?;
            Some((listener.accept().await, slot))
        };
        let accepted = tokio::select! {
            () = &mut shutdown => break,
            accepted = accepted => accepted,
        };
        // The semaphore is never closed.
        let Some((accepted, slot)) = accepted else { break };
        let Ok((stream, _)) = accepted else {
            tokio::time::sleep(ACCEPT_AGAIN).await;
            continue;
        };
        let endpoint = Arc::clone(&endpoint);
        connections.spawn(async move {
            let service = service_fn(move |request| {
                let endpoint = Arc::clone(&endpoint);
                async move { Ok::<_, Infallible>(respond(&*endpoint, wire, request).await) }
            });
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(READ_TIMEOUT)
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service);
            // A broken or slow peer is its own problem: nothing was promised to it.
            let _ = tokio::time::timeout(longest, connection).await;
            drop(slot);
        });
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
    Ok(())
}

async fn respond<E: Submit>(endpoint: &E, wire: Wire, request: Request<Incoming>) -> Response<Full<Bytes>> {
    if request.method() != Method::POST || request.uri().path() != wire.path {
        return answer(StatusCode::NOT_FOUND, "error", "not found");
    }
    match submit(endpoint, wire, request).await {
        Ok(id) => answer(StatusCode::OK, "id", &id),
        Err(refused) => {
            let status = match refused {
                Refused::Unauthorised => StatusCode::UNAUTHORIZED,
                Refused::Busy | Refused::NotPublished => StatusCode::SERVICE_UNAVAILABLE,
            };
            answer(status, "error", &refused.to_string())
        }
    }
}

async fn submit<E: Submit>(endpoint: &E, wire: Wire, request: Request<Incoming>) -> Result<String, Refused> {
    let (head, body) = request.into_parts();
    let header = |name: &str| head.headers.get(name).and_then(|value| value.to_str().ok());
    let credential = header(wire.credential_header).ok_or(Refused::Unauthorised)?;
    let signature = header(wire.signature_header)
        .and_then(|text| STANDARD.decode(text).ok())
        .ok_or(Refused::Unauthorised)?;
    let body = tokio::time::timeout(READ_TIMEOUT, Limited::new(body, MAX_BODY).collect())
        .await
        .map_err(|_| Refused::Unauthorised)?
        .map_err(|_| Refused::Unauthorised)?
        .to_bytes();
    let id = endpoint.submit(credential, &signature, &body).await?;
    Ok(id.to_string())
}

fn answer(status: StatusCode, key: &str, value: &str) -> Response<Full<Bytes>> {
    let body = serde_json::json!({ key: value }).to_string();
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
