//! What both clients do the same way: the endpoint rules, the token file, how a request is made
//! and how much of an answer is read.

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use connector_wire::VERSION;
use reqwest::header::HeaderValue;
use reqwest::{Client, Url};

/// Why a link to the connector could not be set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkError {
    BadEndpoint,
    PlaintextNotLoopback,
    BadToken,
    Client,
}

/// One connection per call, no proxy, no redirect and no retry of its own: what a failure means
/// depends on knowing that this request was written at most once.
pub(crate) fn client(timeout: Duration) -> Result<Client, LinkError> {
    Client::builder()
        .timeout(timeout)
        .pool_max_idle_per_host(0)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| LinkError::Client)
}

/// The body, or `None` if it could not be read or is longer than `limit`.
pub(crate) async fn bounded_body(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// An http or https URL without credentials, query or fragment; https unless the host is
/// loopback.
pub(crate) fn checked_endpoint(endpoint: &str) -> Result<Url, LinkError> {
    let url = Url::parse(endpoint).map_err(|_| LinkError::BadEndpoint)?;
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain {
        return Err(LinkError::BadEndpoint);
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(LinkError::BadEndpoint),
    };
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        "http" => Err(LinkError::PlaintextNotLoopback),
        _ => Err(LinkError::BadEndpoint),
    }
}

/// `<endpoint>/v1/<name>`.
pub(crate) fn route(endpoint: &Url, name: &str) -> Result<Url, LinkError> {
    let mut url = endpoint.clone();
    url.path_segments_mut()
        .map_err(|()| LinkError::BadEndpoint)?
        .pop_if_empty()
        .extend([VERSION, name]);
    Ok(url)
}

/// `Bearer <token>` from a file only its owner can read, marked so that no `Debug` output shows
/// it.
pub(crate) fn read_token(path: &str) -> Result<HeaderValue, LinkError> {
    let mode = std::fs::metadata(path)
        .map_err(|_| LinkError::BadToken)?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(LinkError::BadToken);
    }
    let token = std::fs::read_to_string(path).map_err(|_| LinkError::BadToken)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(LinkError::BadToken);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| LinkError::BadToken)?;
    value.set_sensitive(true);
    Ok(value)
}
