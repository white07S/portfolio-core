//! The node's query port over the connector's execution interface, and the absence-proof rule.

mod answer;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use clock::Clock;
use ids::InstrumentId;
use instruments::InstrumentSet;
use node::Query;
use node_runtime::{QueryAnswer, VenueQueries};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use venue_contract::Behaviour;

use crate::http::{LinkError, checked_endpoint, client, read_token};
use crate::settings::OrdersClientSettings;

use answer::{Answered, Link};

/// The most faults held for a caller that has not taken them; later ones are dropped.
const FAULTS: usize = 64;

/// Why the query client could not start. Nothing here carries the token or an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueryConnectError {
    #[error("orders_client.query_endpoint, or endpoint, is not a plain http or https URL")]
    BadEndpoint,
    #[error("orders_client.query_endpoint, or endpoint, must use https unless it names a loopback address")]
    PlaintextNotLoopback,
    #[error("orders_client.query_timeout must be above zero")]
    ZeroTimeout,
    #[error("orders_client.query_retry needs an attempt and 0 < min_backoff <= max_backoff")]
    BadRetry,
    #[error("orders_client.auth.token_file is unreadable, readable by others, empty or not a valid token")]
    BadToken,
    #[error("orders_client.contracts repeats a conid or instrument, or names an unknown instrument")]
    BadContracts,
    #[error("the HTTP client could not be built")]
    Client,
    #[error("the client must be started inside a Tokio runtime")]
    NoRuntime,
}

impl From<LinkError> for QueryConnectError {
    fn from(error: LinkError) -> Self {
        match error {
            LinkError::BadEndpoint => Self::BadEndpoint,
            LinkError::PlaintextNotLoopback => Self::PlaintextNotLoopback,
            LinkError::BadToken => Self::BadToken,
            LinkError::Client => Self::Client,
        }
    }
}

/// A question, or a part of its answer, that gave the node no fact. For your logs and alerts:
/// nothing is known from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryFault {
    pub query: Query,
    pub kind: QueryFaultKind,
}

/// Why there is no fact. Nothing carries a body, a token or the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QueryFaultKind {
    /// The venue has not seen the command, and does not declare that this proves anything.
    #[error("the venue has not seen the command, which does not prove that it never will")]
    NotSeen,
    #[error("the connector did not answer within the attempts or the time limit")]
    Unavailable,
    #[error("the connector refused the request")]
    Refused,
    #[error("the connector's answer was malformed, too long or about something else")]
    BadAnswer,
    /// An order, execution, position or cash balance lacks something a fact needs, or a report's
    /// account has no cash value. A report is then not complete in that kind.
    #[error("a part of the answer is missing or cannot be told as a fact and was left out")]
    LeftOut,
}

/// [`VenueQueries`] over a connector's execution interface. It only reads.
///
/// [`VenueQueries::ask`] runs each question as a task of the runtime that
/// [`QueryClient::start`] ran on. The parts of one answer come out together, in order. A
/// question that cannot be answered gives no part, only a [`QueryFault`]: keep your own time
/// limit.
///
/// A report reads open orders, executions, positions and the account's values, and says of each
/// kind whether it is complete. A kind whose read fails is not, and gives a [`QueryFault`].
///
/// "Not found" becomes [`node::VenueFact::CommandNotFound`] only if
/// `orders_client.behaviour.absence_is_final` is set. Otherwise it is
/// [`QueryFaultKind::NotSeen`] and the command stays unknown.
#[derive(Debug)]
pub struct QueryClient {
    link: Arc<Link>,
    time_limit: Duration,
    runtime: Handle,
    asked: JoinSet<Answered>,
    ready: VecDeque<QueryAnswer>,
    faults: mpsc::Sender<QueryFault>,
    waker: Option<Waker>,
}

impl QueryClient {
    /// Checks the settings and reads the token. The connector is not called until a question
    /// is asked.
    ///
    /// `instruments` gives each execution its currency. `clock` stamps when the venue was
    /// asked; it must agree with the runner's. The receiver yields the faults; one that is not
    /// taken in time is dropped.
    pub fn start(
        settings: &OrdersClientSettings,
        instruments: Arc<InstrumentSet>,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<(Self, mpsc::Receiver<QueryFault>), QueryConnectError> {
        let runtime = Handle::try_current().map_err(|_| QueryConnectError::NoRuntime)?;
        let endpoint = settings.query_endpoint.as_ref().unwrap_or(&settings.endpoint);
        let endpoint = checked_endpoint(endpoint)?;
        if settings.query_timeout == 0 {
            return Err(QueryConnectError::ZeroTimeout);
        }
        if !settings.query_retry.is_valid() {
            return Err(QueryConnectError::BadRetry);
        }
        let contracts = contracts(settings, &instruments)?;
        let authorization = read_token(&settings.auth.token_file)?;
        let time_limit = Duration::from_millis(settings.query_timeout);
        let link = Link {
            http: client(time_limit)?,
            endpoint,
            authorization,
            retry: settings.query_retry,
            behaviour: Behaviour::from(settings.behaviour),
            instruments,
            contracts,
            clock,
        };
        let (faults, receiver) = mpsc::channel(FAULTS);
        let client = Self {
            link: Arc::new(link),
            time_limit,
            runtime,
            asked: JoinSet::new(),
            ready: VecDeque::new(),
            faults,
            waker: None,
        };
        Ok((client, receiver))
    }
}

/// `orders_client.contracts` by contract id.
fn contracts(
    settings: &OrdersClientSettings,
    instruments: &InstrumentSet,
) -> Result<BTreeMap<i32, InstrumentId>, QueryConnectError> {
    let mut named = BTreeSet::new();
    let mut contracts = BTreeMap::new();
    for contract in &settings.contracts {
        if instruments.get(&contract.instrument).is_none()
            || !named.insert(contract.instrument)
            || contracts.insert(contract.conid, contract.instrument).is_some()
        {
            return Err(QueryConnectError::BadContracts);
        }
    }
    Ok(contracts)
}

impl VenueQueries for QueryClient {
    fn ask(&mut self, query: Query) {
        let link = Arc::clone(&self.link);
        let time_limit = self.time_limit;
        let work = async move {
            match tokio::time::timeout(time_limit, link.answer(query)).await {
                Ok(answered) => answered,
                Err(_) => Answered::fault(query, QueryFaultKind::Unavailable),
            }
        };
        self.asked.spawn_on(work, &self.runtime);
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    fn poll_answer(&mut self, context: &mut Context<'_>) -> Poll<QueryAnswer> {
        loop {
            if let Some(part) = self.ready.pop_front() {
                return Poll::Ready(part);
            }
            match self.asked.poll_join_next(context) {
                Poll::Ready(Some(Ok(answered))) => {
                    self.ready.extend(answered.parts);
                    for fault in answered.faults {
                        // A full or dropped receiver is the caller's choice.
                        let _ = self.faults.try_send(fault);
                    }
                }
                // A task that panicked or was cancelled answers nothing.
                Poll::Ready(Some(Err(_))) => {}
                Poll::Ready(None) | Poll::Pending => break,
            }
        }
        // With nothing running the set arranges no wake-up, so the next question does.
        self.waker = Some(context.waker().clone());
        Poll::Pending
    }
}
