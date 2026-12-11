//! In-process connectors for tests: [`FakeConnector`] serves the order interface and
//! and the execution interface, [`FakeDataConnector`] the data interface, each on a loopback port and from memory. Neither
//! makes a broker call. [`session_acceptor`] is the connector's end of the liveness session.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use connector_wire::data::{
    ApiError, ContractDetails, ContractQuery, DailyBar, DailyBars, DailyBarsRequest, TradingHours,
    TradingHoursRequest,
};
use connector_wire::execution::{
    AccountSummary, AccountValue, Execution, ExecutionError, Executions, OpenOrders, Order, OrderLookup,
    Position, Positions,
};
use connector_wire::orders::{AccessReport, CommandAccepted, CommandError, CommandRequest};
use contracts::{CommandId, RejectCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::AUTHORIZATION;
use hyper::{Method, Request, Response, StatusCode};
use session::{CompId, Config, HeartbeatRange, PeerSet, Role, Timeouts};
use session_uds::{Endpoint, TransportConfig, TransportError, accept};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use venue_access::Access;

use crate::liveness::NoMessages;

/// A real `session-uds` acceptor on `socket`, named `connector`, whose one peer is `node`, until
/// `stopped` says so.
///
/// # Panics
///
/// If the fixed session ids were refused.
#[expect(clippy::expect_used, reason = "the ids are fixed")]
pub fn session_acceptor(
    socket: &Path,
    stopped: watch::Receiver<bool>,
) -> impl Future<Output = Result<(), TransportError>> + Send + 'static {
    let id = |raw| CompId::new(raw).expect("a session id");
    let role = Role::Acceptor {
        peers: PeerSet::new([id("node")]).expect("one peer"),
        heartbeats: HeartbeatRange::default(),
    };
    let endpoint = Endpoint {
        socket: socket.to_owned(),
        session: Config::new(id("connector"), role, Timeouts::default()).expect("two ids"),
        transport: TransportConfig::default(),
        codec: NoMessages,
    };
    let (_, outgoing) = watch::channel(None);
    accept(endpoint, outgoing, Arc::new(|_| {}), stopped)
}

/// The longest request body that is read.
const MAX_REQUEST: usize = 4096;

/// What the fake does with the next write instead of accepting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Script {
    /// Refuse it, and keep that as the command id's answer.
    Refuse(RejectCode),
    /// Record it and never answer.
    Silent,
    /// Record it and close the connection without an answer.
    Hangup,
    /// Answer with these bytes, recording nothing.
    Raw { status: u16, body: String },
}

/// What [`FakeConnector::broker`] was given.
type Decide = dyn FnMut(&CommandRequest) -> Option<Script> + Send;

struct Broker(Box<Decide>);

impl std::fmt::Debug for Broker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Broker")
    }
}

#[derive(Debug, Default)]
struct State {
    script: VecDeque<Script>,
    broker: Option<Broker>,
    /// Every command id seen, with its body and answer.
    recorded: HashMap<CommandId, (CommandRequest, Result<(), CommandError>)>,
    /// The accepted commands, each once, in the order they came.
    accepted: Vec<CommandRequest>,
    /// Write requests received.
    writes: usize,
    /// What the execution interface answers from.
    orders: Vec<Order>,
    executions: Vec<Execution>,
    positions: Vec<Position>,
    values: Vec<AccountValue>,
    read_script: VecDeque<DataScript>,
    /// Entries for the next read of one path, which go before `read_script`.
    path_script: Vec<(String, DataScript)>,
    /// The path, with its query, of every read received.
    reads: Vec<String>,
}

#[derive(Debug)]
struct Shared {
    access: Access,
    authorization: String,
    state: Mutex<State>,
}

/// A running fake connector. Dropping it stops it.
#[derive(Debug)]
pub struct FakeConnector {
    endpoint: String,
    shared: Arc<Shared>,
    server: JoinSet<()>,
}

impl FakeConnector {
    /// Listens on a free loopback port, with `access`, for the bearer `token`.
    pub async fn start(access: Access, token: &str) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            access,
            authorization: format!("Bearer {token}"),
            state: Mutex::default(),
        });
        let (endpoint, server) = listen(Arc::clone(&shared), answer).await?;
        Ok(Self {
            endpoint,
            shared,
            server,
        })
    }

    /// Stops listening, drops every connection and listens again on another port, keeping what
    /// it holds as its durable record. On an error the old listener is kept.
    pub async fn restart(&mut self) -> std::io::Result<()> {
        let (endpoint, server) = listen(Arc::clone(&self.shared), answer).await?;
        let mut old = std::mem::replace(&mut self.server, server);
        old.shutdown().await;
        self.endpoint = endpoint;
        Ok(())
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Queues what happens to a coming write; each entry is used once.
    pub async fn script(&self, script: Script) {
        self.shared.state.lock().await.script.push_back(script);
    }

    /// Puts a broker behind the connector: it says what happens to a write that no [`Script`]
    /// is queued for, and `None` accepts it. A command id the connector has recorded does not
    /// reach it again.
    pub async fn broker(&self, broker: impl FnMut(&CommandRequest) -> Option<Script> + Send + 'static) {
        self.shared.state.lock().await.broker = Some(Broker(Box::new(broker)));
    }

    pub async fn accepted(&self) -> Vec<CommandRequest> {
        self.shared.state.lock().await.accepted.clone()
    }

    /// Holds `order`, which the open-order list and the lookup answer from. Every held order
    /// counts as open.
    pub async fn order(&self, order: Order) {
        self.shared.state.lock().await.orders.push(order);
    }

    /// Holds `execution`, which the execution list and the lookup answer from. The list does
    /// not filter by `since`.
    pub async fn execution(&self, execution: Execution) {
        self.shared.state.lock().await.executions.push(execution);
    }

    /// Holds `position`, which the position list answers from.
    pub async fn position(&self, position: Position) {
        self.shared.state.lock().await.positions.push(position);
    }

    /// Holds `value`, which the account summary answers from.
    pub async fn account_value(&self, value: AccountValue) {
        self.shared.state.lock().await.values.push(value);
    }

    /// Replaces every held order and execution.
    pub async fn replace_book(&self, orders: Vec<Order>, executions: Vec<Execution>) {
        let mut state = self.shared.state.lock().await;
        state.orders = orders;
        state.executions = executions;
    }

    /// Queues what happens to a coming read of the execution interface; each entry is used
    /// once.
    pub async fn read_script(&self, script: DataScript) {
        self.shared.state.lock().await.read_script.push_back(script);
    }

    /// Queues what happens to a coming read of `path`, such as `/v1/positions`; each entry is
    /// used once.
    pub async fn path_script(&self, path: &str, script: DataScript) {
        let mut state = self.shared.state.lock().await;
        state.path_script.push((path.to_owned(), script));
    }

    /// The path, with its query, of every read of the execution interface.
    pub async fn reads(&self) -> Vec<String> {
        self.shared.state.lock().await.reads.clone()
    }

    /// How many write requests arrived, repeats included.
    pub async fn writes(&self) -> usize {
        self.shared.state.lock().await.writes
    }
}

/// Binds a free loopback port and answers every request on it with `answer`.
async fn listen<S, F>(
    shared: Arc<S>,
    answer: fn(Arc<S>, Request<Incoming>) -> F,
) -> std::io::Result<(String, JoinSet<()>)>
where
    S: Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let mut server = JoinSet::new();
    server.spawn(serve(listener, shared, answer));
    Ok((endpoint, server))
}

async fn serve<S, F>(listener: TcpListener, shared: Arc<S>, answer: fn(Arc<S>, Request<Incoming>) -> F)
where
    S: Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    let mut connections = JoinSet::new();
    while let Ok((socket, _)) = listener.accept().await {
        let shared = Arc::clone(&shared);
        let service = hyper::service::service_fn(move |request| answer(Arc::clone(&shared), request));
        connections.spawn(async move {
            // A connection that fails is the client's to report.
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
                .await;
        });
        while connections.try_join_next().is_some() {}
    }
}

/// The error that closes a connection without an answer.
#[derive(Debug, thiserror::Error)]
#[error("hung up")]
struct Hangup;

type Reply = Result<Response<Full<Bytes>>, Hangup>;

fn reply(status: u16, body: impl Into<Bytes>) -> Reply {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = StatusCode::from_u16(status).map_err(|_| Hangup)?;
    Ok(response)
}

fn json<T: serde::Serialize>(status: u16, value: &T) -> Reply {
    reply(status, serde_json::to_vec(value).map_err(|_| Hangup)?)
}

fn failure(error: &CommandError) -> Reply {
    json(error.status(), error)
}

fn authorised(request: &Request<Incoming>, expected: &str) -> bool {
    request
        .headers()
        .get(AUTHORIZATION)
        .is_some_and(|value| value.as_bytes() == expected.as_bytes())
}

async fn answer(shared: Arc<Shared>, request: Request<Incoming>) -> Reply {
    if !authorised(&request, &shared.authorization) {
        return failure(&CommandError::Unauthorised {});
    }
    let method = request.method().clone();
    match request.uri().path() {
        "/v1/access" if method == Method::GET => json(
            200,
            &AccessReport {
                access: shared.access.to_string(),
            },
        ),
        "/v1/commands" if method == Method::POST && shared.access == Access::ReadWrite => {
            let body = Limited::new(request.into_body(), MAX_REQUEST);
            let body = body.collect().await.map_err(|_| Hangup)?.to_bytes();
            let Ok(command) = serde_json::from_slice(&body) else {
                return reply(400, Bytes::new());
            };
            write(&shared, command).await
        }
        path if method == Method::GET && is_read(path) => {
            let target = request
                .uri()
                .path_and_query()
                .map_or(path, |target| target.as_str())
                .to_owned();
            read(&shared, path, target).await
        }
        _ => reply(404, Bytes::new()),
    }
}

const LOOKUP: &str = "/v1/orders/by-client-id/";

fn is_read(path: &str) -> bool {
    matches!(
        path,
        "/v1/open-orders" | "/v1/executions" | "/v1/positions" | "/v1/account"
    ) || path.starts_with(LOOKUP)
}

/// The execution interface. Ids are matched as the path writes them, without decoding.
async fn read(shared: &Shared, path: &str, target: String) -> Reply {
    let mut state = shared.state.lock().await;
    state.reads.push(target);
    let scripted = state
        .path_script
        .iter()
        .position(|(scripted, _)| scripted == path)
        .map(|at| state.path_script.remove(at).1);
    match scripted.or_else(|| state.read_script.pop_front()) {
        Some(DataScript::Busy(retry_after_ms)) => {
            let busy = ExecutionError::Busy { retry_after_ms };
            return json(busy.status(), &busy);
        }
        Some(DataScript::Silent) => {
            drop(state);
            return std::future::pending().await;
        }
        Some(DataScript::Raw { status, body }) => return reply(status, body),
        None => {}
    }
    if path == "/v1/open-orders" {
        let orders = state.orders.clone();
        return json(200, &OpenOrders { orders });
    }
    if path == "/v1/positions" {
        let positions = state.positions.clone();
        return json(200, &Positions { positions });
    }
    if path == "/v1/account" {
        let values = state.values.clone();
        return json(200, &AccountSummary { values });
    }
    let Some(id) = path.strip_prefix(LOOKUP) else {
        let executions = state.executions.clone();
        return json(200, &Executions { executions });
    };
    let order = state
        .orders
        .iter()
        .find(|order| order.client_order_id == id)
        .cloned();
    let executions: Vec<Execution> = state
        .executions
        .iter()
        .filter(|execution| execution.client_order_id == id)
        .cloned()
        .collect();
    if order.is_none() && executions.is_empty() {
        let absent = ExecutionError::NotFound {};
        return json(absent.status(), &absent);
    }
    json(200, &OrderLookup { order, executions })
}

async fn write(shared: &Shared, command: CommandRequest) -> Reply {
    let command_id = *command.command_id();
    let mut state = shared.state.lock().await;
    state.writes = state.writes.saturating_add(1);
    let mut script = state.script.pop_front();
    if script.is_none()
        && !state.recorded.contains_key(&command_id)
        && let Some(Broker(broker)) = &mut state.broker
    {
        script = broker(&command);
    }
    if let Some(Script::Raw { status, body }) = script {
        return reply(status, body);
    }
    let first = state.recorded.get(&command_id).cloned();
    let result = match first {
        Some((body, _)) if body != command => Err(CommandError::Conflict { command_id }),
        Some((_, result)) => result,
        None => {
            let result = match script {
                Some(Script::Refuse(code)) => Err(CommandError::Refused { command_id, code }),
                Some(Script::Silent | Script::Hangup | Script::Raw { .. }) | None => Ok(()),
            };
            if result.is_ok() {
                state.accepted.push(command.clone());
            }
            state.recorded.insert(command_id, (command, result.clone()));
            result
        }
    };
    drop(state);
    match script {
        Some(Script::Silent) => std::future::pending().await,
        Some(Script::Hangup) => Err(Hangup),
        Some(Script::Refuse(_) | Script::Raw { .. }) | None => match result {
            Ok(()) => json(200, &CommandAccepted { command_id }),
            Err(error) => failure(&error),
        },
    }
}

/// What a fake does with the next read instead of answering it from what it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataScript {
    /// Answer `busy` with this wait in milliseconds.
    Busy(u64),
    /// Never answer.
    Silent,
    /// Answer with these bytes.
    Raw { status: u16, body: String },
}

#[derive(Debug, Default)]
struct DataState {
    script: VecDeque<DataScript>,
    contracts: HashMap<i32, ContractDetails>,
    bars: HashMap<i32, Vec<DailyBar>>,
    hours: HashMap<i32, TradingHours>,
    /// The path and body of every request, in the order they came.
    requests: Vec<(String, String)>,
}

#[derive(Debug)]
struct DataShared {
    authorization: String,
    state: Mutex<DataState>,
}

/// A running fake of the data interface. Dropping it stops it.
#[derive(Debug)]
pub struct FakeDataConnector {
    endpoint: String,
    shared: Arc<DataShared>,
    _server: JoinSet<()>,
}

impl FakeDataConnector {
    /// Listens on a free loopback port for the bearer `token`.
    pub async fn start(token: &str) -> std::io::Result<Self> {
        let shared = Arc::new(DataShared {
            authorization: format!("Bearer {token}"),
            state: Mutex::default(),
        });
        let (endpoint, server) = listen(Arc::clone(&shared), data_answer).await?;
        Ok(Self {
            endpoint,
            shared,
            _server: server,
        })
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Queues what happens to a coming request; each entry is used once.
    pub async fn script(&self, script: DataScript) {
        self.shared.state.lock().await.script.push_back(script);
    }

    /// Holds `details` under its contract id.
    pub async fn contract(&self, details: ContractDetails) {
        let mut state = self.shared.state.lock().await;
        state.contracts.insert(details.conid, details);
    }

    /// Holds `hours` under their contract id.
    pub async fn hours(&self, hours: TradingHours) {
        self.shared.state.lock().await.hours.insert(hours.conid, hours);
    }

    /// Adds a day's bar of a contract.
    pub async fn bar(&self, conid: i32, bar: DailyBar) {
        self.shared
            .state
            .lock()
            .await
            .bars
            .entry(conid)
            .or_default()
            .push(bar);
    }

    /// The path and body of every request received.
    pub async fn requests(&self) -> Vec<(String, String)> {
        self.shared.state.lock().await.requests.clone()
    }
}

fn data_failure(error: &ApiError) -> Reply {
    json(error.status(), error)
}

async fn data_answer(shared: Arc<DataShared>, request: Request<Incoming>) -> Reply {
    if !authorised(&request, &shared.authorization) {
        return reply(401, Bytes::new());
    }
    if request.method() != Method::POST {
        return reply(404, Bytes::new());
    }
    let path = request.uri().path().to_owned();
    let body = Limited::new(request.into_body(), MAX_REQUEST);
    let body = body.collect().await.map_err(|_| Hangup)?.to_bytes();
    let mut state = shared.state.lock().await;
    state
        .requests
        .push((path.clone(), String::from_utf8_lossy(&body).into_owned()));
    match state.script.pop_front() {
        Some(DataScript::Busy(retry_after_ms)) => return data_failure(&ApiError::Busy { retry_after_ms }),
        Some(DataScript::Silent) => {
            drop(state);
            return std::future::pending().await;
        }
        Some(DataScript::Raw { status, body }) => return reply(status, body),
        None => {}
    }
    match path.as_str() {
        "/v1/contract-details" => {
            let Ok(ContractQuery::Conid { conid, .. }) = serde_json::from_slice(&body) else {
                return reply(400, Bytes::new());
            };
            match state.contracts.get(&conid) {
                Some(details) => json(200, &[details]),
                None => data_failure(&ApiError::NotFound {}),
            }
        }
        "/v1/trading-hours" => {
            let Ok(TradingHoursRequest { conid, .. }) = serde_json::from_slice(&body) else {
                return reply(400, Bytes::new());
            };
            match state.hours.get(&conid) {
                Some(hours) => json(200, hours),
                None => data_failure(&ApiError::NotFound {}),
            }
        }
        "/v1/daily-bars" => {
            let Ok(DailyBarsRequest { conid, from, to, .. }) = serde_json::from_slice(&body) else {
                return reply(400, Bytes::new());
            };
            let held = state.bars.get(&conid).map(Vec::as_slice).unwrap_or_default();
            let bars = held
                .iter()
                .filter(|bar| from <= bar.date && bar.date <= to)
                .cloned()
                .collect();
            json(200, &DailyBars { conid, bars })
        }
        _ => reply(404, Bytes::new()),
    }
}
