//! The shipped query client against the fake connector, as the source of a node's reports.

use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use clock::{SimulatedClock, Timestamp};
use connector_client::fake::FakeConnector;
use connector_client::fake::session_acceptor;
use connector_client::{
    AccessSetting, Auth, BehaviourSetting, ContractSetting, DuplicateSendSetting, LivenessClient,
    OrdersClientSettings, QueryClient, RetrySettings, SessionSettings,
};
use connector_wire::execution::{AccountValue, Execution, Position, Side};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use node::{Input, Query, VenueFact};
use node_runtime::{Arrivals as _, VenueQueries as _};
use rust_decimal::Decimal;
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use tokio::task::JoinSet;
use venue_access::Access;

use crate::chain::common::instrument;
use crate::chain::usd;

const TOKEN: &str = "made-up-token";
const CONID: i32 = 1001;

pub(crate) struct Connector {
    runtime: Runtime,
    fake: FakeConnector,
    settings: OrdersClientSettings,
    _dir: TempDir,
}

impl Connector {
    pub(crate) fn start() -> Self {
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        let fake = runtime
            .block_on(FakeConnector::start(Access::ReadOnly, TOKEN))
            .unwrap();
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, TOKEN).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let settings = OrdersClientSettings {
            endpoint: fake.endpoint().to_owned(),
            auth: Auth {
                token_file: path.to_str().unwrap().to_owned(),
            },
            send_timeout: 2000,
            access: AccessSetting::ReadOnly,
            query_timeout: 2000,
            query_endpoint: None,
            query_retry: RetrySettings {
                max_attempts: 1,
                min_backoff: 1,
                max_backoff: 1,
            },
            contracts: vec![ContractSetting {
                conid: CONID,
                instrument: instrument("ACME"),
            }],
            behaviour: BehaviourSetting {
                duplicate_send: DuplicateSendSetting::Idempotent,
                absence_is_final: false,
            },
        };
        Self {
            runtime,
            fake,
            settings,
            _dir: dir,
        }
    }

    /// The cash of `account`: its balance and, beside it, the total in its base currency.
    pub(crate) fn cash(&self, account: &str, amount: i64) {
        for currency in ["USD", "BASE"] {
            let value = AccountValue {
                account: account.to_owned(),
                tag: "TotalCashValue".to_owned(),
                amount: Decimal::from(amount),
                currency: currency.to_owned(),
            };
            self.runtime.block_on(self.fake.account_value(value));
        }
    }

    pub(crate) fn position(&self, account: &str, quantity: i64) {
        let position = Position {
            account: account.to_owned(),
            conid: CONID,
            symbol: "ACME".to_owned(),
            sec_type: "STK".to_owned(),
            currency: "USD".to_owned(),
            quantity: Decimal::from(quantity),
            average_cost: Decimal::TEN,
        };
        self.runtime.block_on(self.fake.position(position));
    }

    /// A buy of ACME at 10.
    pub(crate) fn execution(&self, account: &str, order: &str, id: &str, quantity: i64, at: &str) {
        let execution = Execution {
            execution_id: id.to_owned(),
            client_order_id: order.to_owned(),
            broker_order_id: 1,
            perm_id: 1,
            account: account.to_owned(),
            conid: CONID,
            symbol: "ACME".to_owned(),
            side: Some(Side::Buy),
            shares: Decimal::from(quantity),
            price: Decimal::TEN,
            exchange: "V1".to_owned(),
            time: "made up".to_owned(),
            commission: None,
            commission_currency: None,
            instrument: Some(instrument("ACME")),
            executed_at: Some(at.parse().unwrap()),
        };
        self.runtime.block_on(self.fake.execution(execution));
    }

    /// Makes the next read of `path` fail.
    pub(crate) fn fail(&self, path: &str) {
        let script = connector_client::fake::DataScript::Raw {
            status: 502,
            body: String::new(),
        };
        self.runtime.block_on(self.fake.path_script(path, script));
    }

    /// The client's whole answer to a report question, observed at `now`.
    pub(crate) fn answer(&self, query: Query, now: Timestamp) -> Vec<VenueFact> {
        let tick = Decimal::new(1, 2);
        let spec =
            InstrumentSpec::new(tick, Decimal::ONE, Decimal::ZERO, usd(), PriceSign::Positive).unwrap();
        let acme = Instrument {
            id: instrument("ACME"),
            spec,
            tick_table: TickTable::new(vec![(Decimal::ZERO, tick)]).unwrap(),
        };
        let instruments = Arc::new(InstrumentSet::new(vec![acme]).unwrap());
        self.runtime.block_on(async {
            let clock = Arc::new(SimulatedClock::new(now));
            let (mut client, _faults) = QueryClient::start(&self.settings, instruments, clock).unwrap();
            client.ask(query);
            let mut facts = Vec::new();
            loop {
                let next = poll_fn(|context| client.poll_answer(context));
                let answer = tokio::time::timeout(Duration::from_secs(5), next).await.unwrap();
                let end = matches!(answer.fact, VenueFact::ReconciliationEnd { .. });
                facts.push(answer.fact);
                if end {
                    return facts;
                }
            }
        })
    }
}

/// What the shipped liveness client says of a session that comes up and whose task then ends
/// without a word: its runtime is shut down. The facts are the up and the down.
pub(crate) fn session_whose_task_ends() -> (VenueFact, VenueFact) {
    // A Unix socket address must be short, which `TMPDIR` may not be.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("session.sock");
    let settings = SessionSettings {
        endpoint: socket.to_str().unwrap().to_owned(),
        heartbeat: 1000,
        timeout: 1000,
        venue: "V1".to_owned(),
        source: 1,
        node_id: "node".to_owned(),
        connector_id: "connector".to_owned(),
    };
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let (_stop, stopped) = watch::channel(false);
    let mut acceptor = JoinSet::new();
    let mut client = runtime.block_on(async {
        acceptor.spawn(session_acceptor(&socket, stopped));
        LivenessClient::start(&settings).unwrap()
    });
    let up = runtime.block_on(async {
        loop {
            // The first attempt may come before the connector listens.
            let external = poll_fn(|context| client.poll_input(context)).await;
            if let Input::Venue(fact @ VenueFact::SessionStatus { connected: true, .. }) = external.input() {
                break fact.clone();
            }
        }
    });
    drop(runtime);
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(external) = client.poll_input(&mut context) else {
        panic!("the end of the task is not told");
    };
    let Input::Venue(down) = external.input() else {
        panic!("not a venue fact: {external:?}");
    };
    assert!(client.poll_input(&mut context).is_pending());
    (up, down.clone())
}
