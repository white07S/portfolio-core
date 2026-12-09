//! The node's orders port over the connector's order interface.

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt as _;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use connector_wire::VERSION;
use connector_wire::orders::{AccessReport, CommandRequest};
use contracts::OrderSide;
use journal::RecordSeq;
use node::Code;
use node_runtime::{CommandIdentity, Dispatch, OrdersPort, SendResult, Transport};
use orders::{Command, CommandOutcome};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Url};
use tokio::runtime::Handle;
use tokio::task::{Id, JoinSet};
use venue_access::{Access, AccessMismatch};

use crate::result::{Seen, transport};
use crate::settings::OrdersClientSettings;

/// The longest answer that is read. Every answer of the order interface is a few short fields.
const MAX_ANSWER: usize = 4096;

/// Why the client could not start. Nothing here carries a body, the token or the endpoint.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    #[error("orders_client.endpoint is not a plain http or https URL")]
    BadEndpoint,
    #[error("orders_client.endpoint must use https unless it names a loopback address")]
    PlaintextNotLoopback,
    #[error("orders_client.send_timeout must be above zero")]
    ZeroTimeout,
    #[error("orders_client.auth.token_file is unreadable, readable by others, empty or not a valid token")]
    BadToken,
    #[error("the HTTP client could not be built")]
    Client,
    #[error("the connector could not be asked for its access")]
    Unreachable,
    #[error("the connector answered the access check with status {0}")]
    Status(u16),
    #[error("the connector did not report an access mode")]
    BadAnswer,
    #[error(transparent)]
    Access(#[from] AccessMismatch),
}

/// An [`OrdersPort`] that sends each command to a connector over HTTP, once.
///
/// A send is never repeated here: a lost answer is reported as unknown, and whether to send the
/// command again is the execution engine's decision. The command id is the connector's
/// idempotency key, so such a resend with the same ids is safe to attempt.
///
/// The calls run as tasks of the runtime that [`OrdersClient::connect`] ran on. Dropping the
/// client aborts them; the journal still owes their results.
#[derive(Debug)]
pub struct OrdersClient {
    http: Client,
    commands: Url,
    authorization: HeaderValue,
    access: Access,
    runtime: Handle,
    calls: JoinSet<Transport>,
    /// The record each running call answers for.
    sent: Vec<(Id, RecordSeq)>,
    /// Results that needed no call.
    ready: VecDeque<SendResult>,
    waker: Option<Waker>,
}

impl OrdersClient {
    /// Checks the settings, reads the token and asks the connector which access it runs with,
    /// which must be the configured one.
    pub async fn connect(settings: &OrdersClientSettings) -> Result<Self, ConnectError> {
        let endpoint = checked_endpoint(&settings.endpoint)?;
        if settings.send_timeout == 0 {
            return Err(ConnectError::ZeroTimeout);
        }
        let authorization = read_token(&settings.auth.token_file)?;
        // One connection per call, no proxy, no redirect and no retry of its own: what a failure
        // means depends on knowing that this request was written at most once.
        let http = Client::builder()
            .timeout(Duration::from_millis(settings.send_timeout))
            .pool_max_idle_per_host(0)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| ConnectError::Client)?;
        let access = Access::from(settings.access);
        access.check_reported(reported(&http, route(&endpoint, "access")?, &authorization).await?)?;
        Ok(Self {
            http,
            commands: route(&endpoint, "commands")?,
            authorization,
            access,
            runtime: Handle::current(),
            calls: JoinSet::new(),
            sent: Vec::new(),
            ready: VecDeque::new(),
            waker: None,
        })
    }

    /// The body of [`OrdersPort::send`].
    fn start(&mut self, record: RecordSeq, command: &Command) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
        // A read-only client holds no write operation at all.
        let body = match self.access {
            Access::ReadWrite => serde_json::to_vec(&request(command)).ok(),
            Access::ReadOnly => None,
        };
        let Some(body) = body else {
            let transport = Transport::NotSent(Code::InvalidInput);
            self.ready.push_back(SendResult { record, transport });
            return;
        };
        let command_id = *command.command_id();
        let call = self
            .http
            .post(self.commands.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        let task = self
            .calls
            .spawn_on(
                async move { transport(command_id, &see(call).await) },
                &self.runtime,
            )
            .id();
        self.sent.push((task, record));
    }

    fn finished(&mut self, task: Id, transport: Transport) -> Option<SendResult> {
        let index = self.sent.iter().position(|(sent, _)| *sent == task)?;
        let (_, record) = self.sent.swap_remove(index);
        Some(SendResult { record, transport })
    }
}

impl<C: Clone + Into<Command>> OrdersPort<C> for OrdersClient {
    fn identity(&self, command: &C) -> CommandIdentity {
        let command: Command = command.clone().into();
        CommandIdentity {
            command_id: *command.command_id(),
            client_order_id: *command.client_order_id(),
        }
    }

    fn send(&mut self, dispatch: Dispatch<C>) {
        let command: Command = dispatch.command().clone().into();
        self.start(dispatch.record(), &command);
    }

    fn poll_result(&mut self, context: &mut Context<'_>) -> Poll<SendResult> {
        if let Some(result) = self.ready.pop_front() {
            return Poll::Ready(result);
        }
        while let Poll::Ready(Some(joined)) = self.calls.poll_join_next_with_id(context) {
            let (task, transport) = match joined {
                Ok(done) => done,
                // A call that panicked or was cancelled may have written its request.
                Err(error) => (error.id(), Transport::Called(CommandOutcome::Unknown)),
            };
            if let Some(result) = self.finished(task, transport) {
                return Poll::Ready(result);
            }
        }
        // With no call running the set arranges no wake-up, so the next send does.
        self.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

/// The wire form of a command.
fn request(command: &Command) -> CommandRequest {
    match command {
        Command::Place(c) => CommandRequest::Place {
            command_id: c.command_id,
            client_order_id: c.client_order_id,
            venue: c.scope.venue(),
            account: c.scope.account(),
            instrument: c.instrument,
            side: match c.side {
                OrderSide::Buy => connector_wire::execution::Side::Buy,
                OrderSide::Sell => connector_wire::execution::Side::Sell,
            },
            quantity: c.quantity.to_decimal(),
            limit_price: c.limit_price.map(|price| price.to_decimal()),
            phase: c.phase.phase,
            session: c.phase.session.get(),
            occurrence: c.phase.occurrence,
            deadline_ms: c.deadline_ms,
        },
        Command::Modify(c) => CommandRequest::Modify {
            command_id: c.command_id,
            client_order_id: c.client_order_id,
            quantity: c.quantity.map(|quantity| quantity.to_decimal()),
            limit_price: c.limit_price.map(|price| price.to_decimal()),
            phase: c.phase.phase,
            session: c.phase.session.get(),
            occurrence: c.phase.occurrence,
            deadline_ms: c.deadline_ms,
        },
        Command::Cancel(c) => CommandRequest::Cancel {
            command_id: c.command_id,
            client_order_id: c.client_order_id,
            deadline_ms: c.deadline_ms,
        },
    }
}

/// Makes the call and says what was seen of it.
async fn see(call: reqwest::RequestBuilder) -> Seen {
    let response = match call.send().await {
        Ok(response) => response,
        Err(error) if error.is_connect() => return Seen::NotConnected,
        Err(_) => return Seen::Lost,
    };
    let status = response.status().as_u16();
    match bounded_body(response).await {
        Some(body) => Seen::Answer { status, body },
        None => Seen::Lost,
    }
}

/// The body, or `None` if it could not be read or is longer than [`MAX_ANSWER`].
async fn bounded_body(mut response: reqwest::Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_ANSWER.saturating_sub(body.len()) {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

async fn reported(http: &Client, url: Url, authorization: &HeaderValue) -> Result<Access, ConnectError> {
    let response = http
        .get(url)
        .header(AUTHORIZATION, authorization.clone())
        .send()
        .await
        .map_err(|_| ConnectError::Unreachable)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(ConnectError::Status(status));
    }
    let body = bounded_body(response).await.ok_or(ConnectError::BadAnswer)?;
    let report: AccessReport = serde_json::from_slice(&body).map_err(|_| ConnectError::BadAnswer)?;
    report.access.parse().map_err(|_| ConnectError::BadAnswer)
}

/// An http or https URL without credentials, query or fragment; https unless the host is
/// loopback.
fn checked_endpoint(endpoint: &str) -> Result<Url, ConnectError> {
    let url = Url::parse(endpoint).map_err(|_| ConnectError::BadEndpoint)?;
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain {
        return Err(ConnectError::BadEndpoint);
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(ConnectError::BadEndpoint),
    };
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        "http" => Err(ConnectError::PlaintextNotLoopback),
        _ => Err(ConnectError::BadEndpoint),
    }
}

/// `<endpoint>/v1/<name>`.
fn route(endpoint: &Url, name: &str) -> Result<Url, ConnectError> {
    let mut url = endpoint.clone();
    url.path_segments_mut()
        .map_err(|()| ConnectError::BadEndpoint)?
        .pop_if_empty()
        .extend([VERSION, name]);
    Ok(url)
}

/// `Bearer <token>` from a file only its owner can read, marked so that no `Debug` output shows
/// it.
fn read_token(path: &str) -> Result<HeaderValue, ConnectError> {
    let mode = std::fs::metadata(path)
        .map_err(|_| ConnectError::BadToken)?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(ConnectError::BadToken);
    }
    let token = std::fs::read_to_string(path).map_err(|_| ConnectError::BadToken)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(ConnectError::BadToken);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| ConnectError::BadToken)?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests;
