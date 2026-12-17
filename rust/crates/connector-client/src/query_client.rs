//! The node's query port over the connector's execution interface, and the absence-proof rule.

mod answer;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use clock::Clock;
use ids::InstrumentId;
use instruments::InstrumentSet;
use money::Currency;
use node::Query;
use node_runtime::{QueryAdmission, QueryAnswer, VenueQueries};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::{Id, JoinSet};
use venue_contract::Behaviour;

use crate::http::{LinkError, checked_endpoint, client, read_token};
use crate::settings::OrdersClientSettings;

use answer::{Answered, Link};

/// The most faults held for a caller that has not taken them; later ones are counted in
/// [`QueryLoad::faults_lost`] and not kept.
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
    #[error("invalid {0}")]
    BadLeftOut(&'static str),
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

/// A currency code, as a fault names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashCode(Currency);

impl CashCode {
    /// `None` for a text that is not a currency code.
    fn of(code: &str) -> Option<Self> {
        // Upper-case letters only, so that a fault never prints text that is not a code.
        code.bytes()
            .all(|b| b.is_ascii_uppercase())
            .then(|| Currency::new(code, 0).ok().map(Self))
            .flatten()
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.code()
    }
}

impl std::fmt::Display for CashCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why there is no fact. Nothing carries a body, a token or the endpoint; only
/// `UnknownCashCurrency` carries anything, a currency code of upper-case letters.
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
    /// account has no ledger or more than one, or a ledger the connector says is short. A report
    /// is then not complete in that kind.
    #[error("a part of the answer is missing or cannot be told as a fact and was left out")]
    LeftOut,
    /// A cash balance other than zero is in a currency that no instrument settles in and the
    /// program did not list among its cash currencies, so its scale is not known. The kind is not
    /// complete.
    #[error("a cash balance is in currency {0}, whose scale is not known")]
    UnknownCashCurrency(CashCode),
    /// The task asking panicked or was cancelled.
    #[error("the question was not carried through")]
    Failed,
}

/// How the client keeps up with its questions, from [`QueryClient::load`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryLoad {
    /// Questions waiting for room at the connector.
    pub waiting: usize,
    /// The signal of backpressure: counted each time a question has to wait because every place
    /// of `orders_client.query_limit` is taken and none was waiting yet. Taking the last place
    /// with nobody waiting is not counted.
    pub limit_reached: u64,
    /// Faults that did not fit in the fault channel, or found it closed. Their questions failed
    /// too, though which they were is not kept.
    pub faults_lost: u64,
}

/// [`VenueQueries`] over a connector's execution interface. It only reads.
///
/// Each question is a task of the runtime that [`QueryClient::start`] ran on. At most
/// `orders_client.query_limit` are outstanding: one holds its place until
/// [`VenueQueries::poll_answer`] has taken it, so poll for as long as questions are open. The
/// others wait, in the order asked, and `query_timeout` starts when a question's task does.
/// Waiting questions are all kept, however many. The parts of one answer come out together, in order. A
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
    admission: QueryAdmission,
    asked: JoinSet<Answered>,
    /// The question of each task, to name it if the task answers nothing.
    running: HashMap<Id, Query>,
    load: watch::Sender<QueryLoad>,
    ready: VecDeque<QueryAnswer>,
    faults: mpsc::Sender<QueryFault>,
    waker: Option<Waker>,
}

impl QueryClient {
    /// Checks the settings and reads the token. The connector is not called until a question
    /// is asked.
    ///
    /// `instruments` gives each execution its currency, and the scale of the cash in it.
    /// `cash_currencies` are the currencies of the program's book: the scale of cash in a
    /// currency no instrument settles in. `clock` stamps when the venue was
    /// asked; it must agree with the runner's. The receiver yields the faults. It holds 64; one
    /// that finds it full is counted in [`QueryLoad::faults_lost`].
    pub fn start(
        settings: &OrdersClientSettings,
        instruments: Arc<InstrumentSet>,
        cash_currencies: &[Currency],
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
        let left_out = settings
            .left_out_by_book()
            .map_err(QueryConnectError::BadLeftOut)?
            .into_iter()
            .map(|(scope, entries)| {
                (
                    scope,
                    entries
                        .into_iter()
                        .enumerate()
                        .map(|(index, entry)| (entry.conid, index))
                        .collect(),
                )
            })
            .collect();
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
            left_out,
            cash_currencies: cash_currencies.to_vec(),
            clock,
        };
        let (faults, receiver) = mpsc::channel(FAULTS);
        let client = Self {
            link: Arc::new(link),
            time_limit,
            runtime,
            admission: QueryAdmission::new(settings.query_limit),
            asked: JoinSet::new(),
            running: HashMap::new(),
            load: watch::Sender::new(QueryLoad::default()),
            ready: VecDeque::new(),
            faults,
            waker: None,
        };
        Ok((client, receiver))
    }

    /// The client's [`QueryLoad`], which changes as it does: await it to be told that a question
    /// has to wait or a fault was lost. The client raises no notice of the node itself; the
    /// program that composes the node turns this into one.
    #[must_use]
    pub fn load(&self) -> watch::Receiver<QueryLoad> {
        self.load.subscribe()
    }

    /// Starts a task for each waiting question there is room for.
    fn admit(&mut self) {
        while let Some(query) = self.admission.admit() {
            let link = Arc::clone(&self.link);
            let time_limit = self.time_limit;
            let work = async move {
                match tokio::time::timeout(time_limit, link.answer(query)).await {
                    Ok(answered) => answered,
                    Err(_) => Answered::fault(query, QueryFaultKind::Unavailable),
                }
            };
            let task = self.asked.spawn_on(work, &self.runtime);
            self.running.insert(task.id(), query);
        }
        let waiting = self.admission.waiting();
        self.load.send_if_modified(|load| {
            let changed = load.waiting != waiting;
            if load.waiting == 0 && waiting > 0 {
                load.limit_reached = load.limit_reached.saturating_add(1);
            }
            load.waiting = waiting;
            changed
        });
    }

    /// Takes what a task that has ended came to: its parts to hand out and its faults.
    fn finish(&mut self, id: Id, answered: Option<Answered>) {
        // A task that panicked or was cancelled answers nothing.
        let query = self.running.remove(&id);
        let answered = answered.or_else(|| query.map(|query| Answered::fault(query, QueryFaultKind::Failed)));
        if let Some(answered) = answered {
            self.ready.extend(answered.parts);
            for fault in answered.faults {
                if self.faults.try_send(fault).is_err() {
                    self.load
                        .send_modify(|load| load.faults_lost = load.faults_lost.saturating_add(1));
                }
            }
        }
        self.admission.done();
        self.admit();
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
        self.admission.ask(query);
        self.admit();
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    fn poll_answer(&mut self, context: &mut Context<'_>) -> Poll<QueryAnswer> {
        loop {
            if let Some(part) = self.ready.pop_front() {
                return Poll::Ready(part);
            }
            match self.asked.poll_join_next_with_id(context) {
                Poll::Ready(Some(Ok((id, answered)))) => self.finish(id, Some(answered)),
                Poll::Ready(Some(Err(error))) => self.finish(error.id(), None),
                Poll::Ready(None) | Poll::Pending => break,
            }
        }
        // With nothing running the set arranges no wake-up, so the next question does.
        self.waker = Some(context.waker().clone());
        Poll::Pending
    }

    fn waiting(&self) -> usize {
        self.admission.waiting()
    }
}
