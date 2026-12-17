//! The shipped query client against the fake connector, as the source of a node's reports.

use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;

use clock::{SimulatedClock, Timestamp};
use connector_client::fake::FakeConnector;
use connector_client::{
    AccessSetting, Auth, BehaviourSetting, ContractSetting, DuplicateSendSetting, OrdersClientSettings,
    QueryClient, RetrySettings,
};
use connector_wire::execution::{AccountLedger, AccountValue, CurrencyLedger, Execution, Position, Side};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use money::Currency;
use node::{Query, VenueFact};
use node_runtime::VenueQueries as _;
use rust_decimal::Decimal;
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};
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
            query_limit: node_runtime::DEFAULT_QUERY_LIMIT,
            query_endpoint: None,
            query_retry: RetrySettings {
                max_attempts: 1,
                min_backoff: 1,
                max_backoff: 1,
            },
            left_out: Vec::new(),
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

    /// The cash of `account` in USD: its balance and, beside it, the total in its base currency.
    pub(crate) fn cash(&self, account: &str, amount: i64) {
        let value = AccountValue {
            account: account.to_owned(),
            tag: "TotalCashValue".to_owned(),
            amount: Decimal::from(amount),
            currency: "BASE".to_owned(),
        };
        let ledger = AccountLedger {
            account: account.to_owned(),
            base_currency: "USD".to_owned(),
            currencies: vec![CurrencyLedger {
                currency: "USD".to_owned(),
                cash: Decimal::from(amount),
                exchange_rate: Decimal::ONE,
            }],
        };
        self.runtime.block_on(async {
            self.fake.account_value(value).await;
            self.fake.account_ledger(ledger).await;
        });
    }

    /// The ledger of `account` in USD, with a balance for each `(code, balance)`, each currency
    /// worth one USD, and the total beside it.
    pub(crate) fn ledger(&self, account: &str, balances: &[(&str, &str)]) {
        let total = AccountValue {
            account: account.to_owned(),
            tag: "TotalCashValue".to_owned(),
            amount: Decimal::from(balances.len()),
            currency: "BASE".to_owned(),
        };
        let ledger = AccountLedger {
            account: account.to_owned(),
            base_currency: "USD".to_owned(),
            currencies: balances
                .iter()
                .map(|(code, cash)| CurrencyLedger {
                    currency: (*code).to_owned(),
                    cash: cash.parse().unwrap(),
                    exchange_rate: Decimal::ONE,
                })
                .collect(),
        };
        self.runtime.block_on(async {
            self.fake.account_value(total).await;
            self.fake.account_ledger(ledger).await;
        });
    }

    pub(crate) fn leave_out(&mut self, held: portfolio::LeftOut) {
        self.settings.left_out.push(connector_client::LeftOutSetting {
            conid: held.conid,
            book: connector_client::LeftOutBook {
                venue: ids::VenueId::new("V1").unwrap(),
                account: ids::AccountId::new("A1").unwrap(),
            },
            currency: held.currency.code().to_owned(),
            quantity: held.quantity.to_string(),
        });
    }

    pub(crate) fn position(&self, account: &str, quantity: i64) {
        self.holding(account, CONID, "USD", quantity);
    }

    pub(crate) fn holding(&self, account: &str, conid: i32, currency: &str, quantity: i64) {
        let position = Position {
            account: account.to_owned(),
            conid,
            symbol: "ACME".to_owned(),
            sec_type: "STK".to_owned(),
            currency: currency.to_owned(),
            quantity: Decimal::from(quantity),
            average_cost: Decimal::TEN,
        };
        self.runtime.block_on(self.fake.position(position));
    }

    /// A buy of ACME at 10.
    pub(crate) fn execution(&self, account: &str, order: &str, id: &str, quantity: i64, at: &str) {
        self.trade(account, order, id, quantity, at, CONID);
    }

    pub(crate) fn trade(&self, account: &str, order: &str, id: &str, quantity: i64, at: &str, conid: i32) {
        let execution = Execution {
            execution_id: id.to_owned(),
            client_order_id: order.to_owned(),
            broker_order_id: 1,
            perm_id: 1,
            account: account.to_owned(),
            conid,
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
        // EUR settles no instrument: the program lists it among the currencies of its books.
        let eur = Currency::new("EUR", 2).unwrap();
        self.runtime.block_on(async {
            let clock = Arc::new(SimulatedClock::new(now));
            let (mut client, _faults) =
                QueryClient::start(&self.settings, instruments, &[eur], clock).unwrap();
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
