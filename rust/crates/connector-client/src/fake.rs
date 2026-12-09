//! An in-process connector for tests: the order interface on a loopback port, keeping what it
//! accepted in memory. It makes no broker call.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use connector_wire::orders::{AccessReport, CommandAccepted, CommandError, CommandRequest};
use contracts::{CommandId, RejectCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::AUTHORIZATION;
use hyper::{Method, Request, Response, StatusCode};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use venue_access::Access;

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

#[derive(Debug, Default)]
struct State {
    script: VecDeque<Script>,
    /// Every command id seen, with its body and answer.
    recorded: HashMap<CommandId, (CommandRequest, Result<(), CommandError>)>,
    /// The accepted commands, each once, in the order they came.
    accepted: Vec<CommandRequest>,
    /// Write requests received.
    writes: usize,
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
    _server: JoinSet<()>,
}

impl FakeConnector {
    /// Listens on a free loopback port, with `access`, for the bearer `token`.
    pub async fn start(access: Access, token: &str) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let shared = Arc::new(Shared {
            access,
            authorization: format!("Bearer {token}"),
            state: Mutex::default(),
        });
        let mut server = JoinSet::new();
        server.spawn(serve(listener, Arc::clone(&shared)));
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

    /// Queues what happens to a coming write; each entry is used once.
    pub async fn script(&self, script: Script) {
        self.shared.state.lock().await.script.push_back(script);
    }

    pub async fn accepted(&self) -> Vec<CommandRequest> {
        self.shared.state.lock().await.accepted.clone()
    }

    /// How many write requests arrived, repeats included.
    pub async fn writes(&self) -> usize {
        self.shared.state.lock().await.writes
    }
}

async fn serve(listener: TcpListener, shared: Arc<Shared>) {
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

async fn answer(shared: Arc<Shared>, request: Request<Incoming>) -> Reply {
    let authorised = request
        .headers()
        .get(AUTHORIZATION)
        .is_some_and(|value| value.as_bytes() == shared.authorization.as_bytes());
    if !authorised {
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
        _ => reply(404, Bytes::new()),
    }
}

async fn write(shared: &Shared, command: CommandRequest) -> Reply {
    let command_id = *command.command_id();
    let mut state = shared.state.lock().await;
    state.writes = state.writes.saturating_add(1);
    let script = state.script.pop_front();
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
