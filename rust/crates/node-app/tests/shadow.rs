//! The full profile in shadow: what startup refuses, and what becomes of an order that the
//! production chain clears.

use std::time::Duration;

use clock::{Clock as _, RealClock};
use connector_client::fake::{FakeConnector, FakeDataConnector};
use connector_wire::data::DailyBar;
use connector_wire::execution::{AccountLedger, CurrencyLedger};
use ids::StrategyTag;
use risk_engine::{Check, RiskScope};
use strategy_engine::Trading;
use tokio::net::UnixListener;
use venue_access::Access;

use super::jetstream::{Jet, settle};
use super::*;
use crate::logon;

const LIMIT: Duration = Duration::from_secs(60);
const TOKEN: &str = "example";

/// A connector that would take and count a command request. The fake does either only with write
/// access, which the node is never configured with; its venue queries ask for none.
async fn writable() -> FakeConnector {
    FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap()
}

async fn nothing_written(connector: &FakeConnector) {
    assert_eq!(connector.writes().await, 0);
    assert_eq!(connector.accepted().await, []);
}

/// The control of `nothing_written`: the same connector sees a command request that is sent.
#[tokio::test]
async fn the_connector_counts_and_accepts_a_command_request() {
    let connector = writable().await;
    let cancel = json!({"type": "cancel", "command_id": "command-1",
        "client_order_id": "order-1", "deadline_ms": 1_000_000});
    let answer = reqwest::Client::new()
        .post(format!("{}/v1/commands", connector.endpoint()))
        .bearer_auth(TOKEN)
        .body(cancel.to_string())
        .timeout(LIMIT)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status().as_u16(), 200);
    assert_eq!(connector.writes().await, 1);
    assert_eq!(connector.accepted().await.len(), 1);
}

/// Proposes one order for one account, once its timer fires while it is not halted.
struct Proposer {
    account: &'static str,
    side: OrderSide,
}

impl Strategy for Proposer {
    fn on_event<O: Output>(
        &self,
        context: &StrategyContext<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let soon = Timestamp::from_unix_nanos(context.now.unix_nanos() + 500_000_000);
        match context.event {
            StrategyEvent::Observation(_) if state[0] == 0 => {
                out.schedule_timer(0, soon)?;
            }
            StrategyEvent::Timer { .. } if state[0] == 0 => {
                if context.trading == Trading::Halted {
                    out.schedule_timer(0, soon)?;
                    return Ok(());
                }
                state[0] = 1;
                out.place(Proposal {
                    client_order_id: ClientOrderId::new(format!("order-{}", self.account)).unwrap(),
                    account: orders::Scope::new("XNAS", self.account).unwrap(),
                    instrument: InstrumentId::new("ACME").unwrap(),
                    side: self.side,
                    quantity: Quantity::from_decimal(Decimal::from(4)).unwrap(),
                    limit: Price::from_decimal(Decimal::from(10)).unwrap(),
                    phase: PhaseId {
                        session: SessionId::new(1),
                        occurrence: 2,
                        phase: ExecutionPhase::Continuous,
                    },
                    deadline: Timestamp::from_unix_nanos(context.now.unix_nanos() + 600_000_000_000),
                })?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn implementation<S>(tag: u16, strategy: S) -> Implementation<S> {
    Implementation {
        tag,
        implementation: "mean-reversion".into(),
        version: 1,
        state_schema_version: 1,
        strategy,
    }
}

/// The document with a second account and its book.
fn second_book(document: &mut Value) {
    let mut book = document["portfolio"]["books"][0].clone();
    book["account"] = json!("second");
    book["accounting_sources"] = json!([{"source": CONNECTOR, "kinds": ["fee"]}]);
    document["portfolio"]["books"].as_array_mut().unwrap().push(book);
}

fn account(name: &str) -> Value {
    json!({"venue": "XNAS", "account": name})
}

fn refused_at<T>(started: Result<T, crate::Error>, setting: &str) {
    let error = started.err().unwrap_or_else(|| panic!("started: {setting}"));
    assert_eq!(
        error.to_string(),
        format!("invalid or inconsistent setting: {setting}")
    );
}

/// No stream was opened, so nothing was journalled.
async fn nothing_stored(node: &mut Node<Jet>, case: &str) {
    assert_eq!(node.count("journal_stream").await, 0, "{case}");
    assert_eq!(node.count("journal_turn").await, 0, "{case}");
}

#[test]
fn a_phase_the_calendar_cannot_take_is_refused_by_its_setting() {
    let secret = tempfile::NamedTempFile::new().unwrap();
    fs::write(secret.path(), "postgres://localhost/example").unwrap();
    let secrets = tempfile::tempdir().unwrap();
    let mut document = full_profile(&minimal(secret.path()), secrets.path());
    let session = json!({"start": 118_800_000_000_000_i64, "end": 144_000_000_000_000_i64});
    let schedule = &mut document["node"]["calendars"][0]["schedules"][0];
    schedule["phases"] = json!([{
        "occurrence": 2, "phase": "continuous",
        "execution": session, "entry": session, "cut_off": 144_000_000_000_000_i64,
    }]);
    load(&document);
    // A cut-off outside the entry time.
    document["node"]["calendars"][0]["schedules"][0]["phases"][0]["cut_off"] = json!(1);
    let loaded = Config::from_document(&serde_json::to_vec(&document).unwrap());
    assert_eq!(
        loaded.err(),
        Some(ConfigError::Invalid("node.calendars.schedules.phases"))
    );
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn startup_refuses_what_shadow_does_not_run() {
    let mut node = Node::jetstream(30_000).await;
    let start = async |document: &Value, strategies: Vec<Implementation<BuyOnce>>| {
        crate::start_full_with_poster(load(document), strategies, Accept).await
    };
    let own = || vec![implementation(1, BuyOnce)];

    let missing = start(&node.document, vec![]).await;
    refused_at(missing, "strategy.registrations");
    let mismatched = vec![Implementation {
        version: 2,
        ..implementation(1, BuyOnce)
    }];
    refused_at(start(&node.document, mismatched).await, "strategy.registrations");

    // Write access in shadow is no configuration at all, and sending is one that no start takes.
    let mut writing = node.document.clone();
    writing["orders_client"]["access"] = json!("read_write");
    let loaded = Config::from_document(&serde_json::to_vec(&writing).unwrap());
    assert_eq!(
        loaded.err(),
        Some(ConfigError::Invalid("node.orders/orders_client.access"))
    );
    writing["node"]["orders"] = json!("send");
    refused_at(start(&writing, own()).await, "strategy.registrations/node.orders");

    // The data-only profile has its own entry points.
    let data = data_only().await;
    refused_at(start(&data.2, vec![]).await, "strategy.registrations");
    data.0.close().await;

    // The destination binds as in the data-only entry points.
    refused_at(crate::start_full(load(&node.document), own()).await, "notify");
    let mut notified = node.document.clone();
    notified["notify"] = json!({"url": "http://127.0.0.1:8080/notices", "timeout": 5000,
        "min_severity": "warning"});
    refused_at(start(&notified, own()).await, "notify");

    nothing_stored(&mut node, "refusals").await;
    node.close().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_registration_of_two_accounts_is_refused_before_it_can_reduce_anothers_lots() {
    let mut node = Node::jetstream(30_000).await;
    // One book adopts lots, and the strategy would sell them from the other account.
    node.adoptions("opening-1,ACME,10,12.50,1\n");
    second_book(&mut node.document);
    node.document["strategy"]["registrations"][0]["accounts"] = json!([account("main"), account("second")]);
    let strategy = Proposer {
        account: "second",
        side: OrderSide::Sell,
    };
    refused_at(
        crate::start_full_with_poster(node.config(), vec![implementation(1, strategy)], Accept).await,
        "strategy.registrations.accounts",
    );
    nothing_stored(&mut node, "two accounts").await;
    node.close().await;
}

/// The operator asks for a report of the account `second`, and the venue answers with its
/// opening cash.
async fn reconciled(node: &Node<Jet>, driver: &mut Driver<Proposer, super::jetstream::Tapped>, id: &str) {
    let scope = orders::Scope::new("XNAS", "second").unwrap();
    let command = OperatorCommand::Reconcile {
        scope: contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new("second").unwrap(),
        },
    };
    node.stream
        .publish("facts.operators", operator(id, command))
        .await;
    next_delivery(driver).await;
    let request_id = CommandId::new(id).unwrap();
    let usd = Currency::new("USD", 2).unwrap();
    let row = Input::Venue(VenueFact::ReconciliationRow {
        request_id,
        scope,
        row: ReconciliationRow::Cash(Balance::new(Decimal::from(10_000), usd)),
    });
    let end = Input::Venue(VenueFact::ReconciliationEnd {
        request_id,
        scope,
        rows: 1,
        cutoff: node.clock.now(),
        complete: node::Completeness::ALL,
    });
    let mut sources = Sources::default();
    sources.sources.push(local(12, [row, end]));
    run(driver, &mut sources).await;
}

/// Run the node until the one delivery just published is acknowledged.
async fn next_delivery(driver: &mut Driver<Proposer, super::jetstream::Tapped>) {
    let count = outcomes(driver).len() + 1;
    settle(driver, count).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn separate_registrations_share_a_node_and_neither_reduces_the_others_lots() {
    // Both sales of four fit the node's long-only rule over the ten adopted lots. A long-only
    // rule of the second registration's own, on its account or on its strategy, therefore
    // decides whether it may sell lots that only the first one holds.
    let second = orders::Scope::new("XNAS", "second").unwrap();
    let narrow_rules = [
        (
            json!({"scope": "account", "venue": "XNAS", "account": "second"}),
            RiskScope::Account(second),
        ),
        (
            json!({"scope": "strategy", "strategy": 2}),
            RiskScope::Strategy(StrategyTag(2)),
        ),
    ];
    for (keys, narrow) in narrow_rules {
        neither_sells_the_others_lots(&keys, narrow).await;
    }
}

/// `keys` are the scope keys of the long-only rule `narrow`, as the document writes them.
async fn neither_sells_the_others_lots(keys: &Value, narrow: RiskScope) {
    let mut node = Node::jetstream(30_000).await;
    node.adoptions("opening-1,ACME,10,12.50,1\n");
    second_book(&mut node.document);
    let mut other = node.document["strategy"]["registrations"][0].clone();
    other["tag"] = json!(2);
    other["accounts"] = json!([account("second")]);
    node.document["strategy"]["registrations"]
        .as_array_mut()
        .unwrap()
        .push(other);
    let mut rule = node.document["risk"]["policies"][0].clone();
    let mut window = json!({"retention": 60_000_000_000_i64, "entries": 32});
    rule["rule"] = json!(2);
    for (key, value) in keys.as_object().unwrap() {
        rule[key] = value.clone();
        window[key] = value.clone();
    }
    node.document["risk"]["policies"]
        .as_array_mut()
        .unwrap()
        .push(rule);
    node.document["risk"]["capacity"]["windows"]
        .as_array_mut()
        .unwrap()
        .push(window);
    // Every risk rule has its entry in the controls register.
    let register = node.document["controls"]["register"].as_array_mut().unwrap();
    let mut control = register
        .iter()
        .find(|control| control["risk_rule"] == json!(1))
        .unwrap()
        .clone();
    control["id"] = json!(11);
    control["risk_rule"] = json!(2);
    register.push(control);

    let config = node.config();
    config.full().unwrap();
    let writer = store::connect(&config).await.unwrap();
    let nats = crate::facts::connect(config.inbound().unwrap()).await.unwrap();
    let selling = |account| Proposer {
        account,
        side: OrderSide::Sell,
    };
    let strategies = vec![
        implementation(1, selling("main")),
        implementation(2, selling("second")),
    ];
    let clock = SharedClock(node.clock.clone());
    let mut driver = Driver::restore_on(writer, &config, clock, strategies, Some(node.tapped(nats)))
        .await
        .unwrap();
    // The books open with the adoption.
    run(&mut driver, &mut Sources::default()).await;
    // After the start-up hold was placed, so that the reports count towards its release.
    node.clock.0.store(NOW + 500_000, Ordering::SeqCst);
    reconciled(&node, &mut driver, "report-second").await;

    let mut sources = Sources::default();
    sources.sources.push(local(4, [session("XNAS")]));
    sources.sources.push(local(11, [session("audit-log")]));
    run(&mut driver, &mut sources).await;
    let observation = Input::Market(MarketData::Recovery(bar(
        32_400_000_000_000,
        57_600_000_000_000,
        NOW,
        2,
        1,
    )));
    let mut sources = Sources::default();
    sources.sources.push(local(1, [observation]));
    run(&mut driver, &mut sources).await;
    node.clock.0.store(NOW + 1_000_000, Ordering::SeqCst);
    let main = OperatorCommand::Reconcile {
        scope: contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new("main").unwrap(),
        },
    };
    node.stream
        .publish("facts.operators", operator("report-main", main))
        .await;
    next_delivery(&mut driver).await;
    let usd = Currency::new("USD", 2).unwrap();
    let request_id = CommandId::new("report-main").unwrap();
    let scope = orders::Scope::new("XNAS", "main").unwrap();
    let row = |row| {
        Input::Venue(VenueFact::ReconciliationRow {
            request_id,
            scope,
            row,
        })
    };
    let end = Input::Venue(VenueFact::ReconciliationEnd {
        request_id,
        scope,
        rows: 2,
        cutoff: node.clock.now(),
        complete: node::Completeness::ALL,
    });
    let mut sources = Sources::default();
    sources.sources.push(local(
        12,
        [
            row(ReconciliationRow::Cash(Balance::new(Decimal::from(10_000), usd))),
            row(ReconciliationRow::Position(ReportedPosition {
                instrument: InstrumentId::new("ACME").unwrap(),
                quantity: Decimal::from(10),
                currency: usd,
            })),
            end,
        ],
    ));
    run(&mut driver, &mut sources).await;
    // The adopted lots had no price when the books opened, which raised the breach holds.
    let breach = HoldReason::Breach { rule: Some(1) };
    let releases = [
        (
            "release-breach",
            HoldSource::Risk,
            OperatorScope::Node,
            breach.clone(),
        ),
        (
            "release-breach-instrument",
            HoldSource::Risk,
            OperatorScope::Instrument(InstrumentId::new("ACME").unwrap()),
            breach,
        ),
        (
            "release-instrument",
            HoldSource::Controls,
            OperatorScope::Instrument(InstrumentId::new("ACME").unwrap()),
            HoldReason::Finding {
                control: 4,
                number: Some(3),
            },
        ),
        (
            "release-startup",
            HoldSource::Kernel,
            OperatorScope::Node,
            HoldReason::Startup,
        ),
    ];
    for (id, source, scope, reason) in releases {
        let release = OperatorCommand::ReleaseHold {
            source,
            scope,
            reason,
        };
        node.stream
            .publish("facts.operators", operator(id, release))
            .await;
        next_delivery(&mut driver).await;
    }
    assert!(!holds(&driver, Reason::Startup));
    let restrictions = driver.runner.node().read(|state| {
        let controls = state.get().views().controls;
        controls.get().holds().count()
    });
    assert_eq!(restrictions, 0);
    node.clock.0.store(NOW + 3_000_000_000, Ordering::SeqCst);
    run(&mut driver, &mut Sources::default()).await;

    let turns = journal(&node, &mut driver).await;
    let outputs = || turns.iter().flat_map(|turn| turn.outputs()).map(|o| o.payload());
    // The owner of the lots may sell them and waits for an approval.
    let requests: Vec<_> = outputs()
        .filter_map(|output| match output {
            OutputData::Fact(Fact::Approval(request)) => Some(request.scope),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 1, "{requests:?}");
    // The other strategy holds none of them: its own rule refuses its sale.
    let refused: Vec<_> = outputs()
        .filter_map(|output| match output {
            OutputData::Fact(Fact::RiskRefused {
                strategy,
                client_order_id,
                refusal,
            }) => Some((*strategy, *client_order_id, refusal.check, refusal.scope)),
            _ => None,
        })
        .collect();
    let order = ClientOrderId::new("order-second").unwrap();
    assert_eq!(
        refused,
        [(StrategyTag(2), order, Check::PositionRule, Some(narrow))]
    );
    let reserved: Vec<_> = driver.runner.node().read(|state| {
        let risk = state.get().views().risk;
        risk.get().reservations().map(|r| r.owner().account).collect()
    });
    assert_eq!(reserved, [scope]);
    assert!(!outputs().any(|output| matches!(output, OutputData::Command(_))));
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

fn reservations<B: Broker>(driver: &Full<B>) -> usize {
    driver
        .runner
        .node()
        .read(|state| state.get().views().risk.get().reservations().len())
}

/// The command and code of every turn that says a command was not sent, and of every one that
/// says its outcome is unknown.
fn returned(turns: &[DurableTurn<CommandData>]) -> [Vec<(CommandId, node::Code)>; 2] {
    let mut found: [Vec<_>; 2] = Default::default();
    for turn in turns {
        let at = match turn.input().payload().0 {
            Input::Lifecycle(LifecycleInput::DeliveryCheck { command_id, code, .. }) => {
                Some((0, command_id, code))
            }
            Input::Lifecycle(LifecycleInput::DeliveryFailed { command_id, code, .. }) => {
                Some((1, command_id, code))
            }
            _ => None,
        };
        if let Some((list, command_id, code)) = at {
            assert_eq!(turn.footer().disposition, journal::Disposition::Applied);
            found[list].push((command_id, code));
        }
    }
    found
}

/// The orders that the journal closes as never sent in the turn that says `command_id` was
/// withheld.
fn never_sent(turns: &[DurableTurn<CommandData>], command_id: CommandId) -> Vec<ClientOrderId> {
    turns
        .iter()
        .filter(|turn| {
            matches!(
                turn.input().payload().0,
                Input::Lifecycle(LifecycleInput::DeliveryCheck {
                    command_id: checked,
                    code: node::Code::ShadowWithheld,
                    ..
                }) if checked == command_id
            )
        })
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(Fact::Order(change)) if change.status == orders::Status::NeverSent => {
                Some(change.client_order_id)
            }
            _ => None,
        })
        .collect()
}

/// A node whose orders client is `connector`, with its order committed and not yet dispatched.
async fn cleared(connector: &FakeConnector) -> (Node<Jet>, Full<super::jetstream::Tapped>) {
    let mut node = Node::jetstream(30_000).await;
    node.document["orders_client"]["endpoint"] = json!(connector.endpoint());
    node.document["orders_client"]["query_endpoint"] = json!(connector.endpoint());
    let driver = node.trading().await;
    (node, driver)
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_cleared_place_is_withheld_closed_as_never_sent_and_freed() {
    for cancelled in [false, true] {
        let connector = writable().await;
        let (node, mut driver) = cleared(&connector).await;
        assert_eq!(reservations(&driver), 1);
        if cancelled {
            // The cancel's turn comes before the place is dispatched.
            let cancel = OperatorCommand::Cancel {
                client_order_id: ClientOrderId::new("order-1").unwrap(),
            };
            let event = Event::OperatorCommand(OperatorCommanded {
                command_id: CommandId::new("cancel-1").unwrap(),
                principal: 1,
                expires_at_ms: NOW / 1_000_000 + 60_000,
                command: cancel,
            });
            let delivery = envelope("cancel-1", "operators", event);
            node.stream.admit(&mut driver, "facts.operators", delivery).await;
        }
        // The first run ends with the dispatch, the second takes what the port answered.
        for _ in 0..2 {
            run(&mut driver, &mut Sources::default()).await;
        }

        let turns = journal(&node, &mut driver).await;
        let issued = issued(&turns);
        assert_eq!(issued.len(), 1 + usize::from(cancelled));
        let [withheld, unknown] = returned(&turns);
        assert_eq!(withheld, [(issued[0], node::Code::ShadowWithheld)]);
        let closed = never_sent(&turns, issued[0]);
        assert_eq!(closed, [ClientOrderId::new("order-1").unwrap()]);
        let cancels: Vec<_> = unknown.iter().map(|(command, _)| *command).collect();
        assert_eq!(cancels, issued[1..]);
        assert_eq!(order_status(&driver), Some(orders::Status::NeverSent));
        assert_eq!(reservations(&driver), 0);
        assert_eq!(driver.runner.release_mut().port_mut().given, issued);
        nothing_written(&connector).await;
        driver.runner.into_journal().close().await.unwrap();
        node.close().await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_place_owed_when_the_process_ends_returns_as_unknown() {
    let connector = writable().await;
    let (node, driver) = cleared(&connector).await;
    driver.runner.into_journal().close().await.unwrap();
    drop(driver.inbound);

    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    let turns = journal(&node, &mut driver).await;
    let issued = issued(&turns);
    let [withheld, unknown] = returned(&turns);
    assert_eq!(withheld, []);
    assert_eq!(unknown, [(issued[0], node::Code::DeliveryUnknown)]);
    // Its outcome is unknown, so the order stays open and keeps its reservation.
    assert_eq!(order_status(&driver), Some(orders::Status::PendingNew));
    assert_eq!(reservations(&driver), 1);
    assert_eq!(driver.runner.release_mut().port_mut().given, []);
    nothing_written(&connector).await;
    driver.runner.into_journal().close().await.unwrap();
    node.close().await;
}

/// Every committed turn, read beside the running node.
async fn committed(db: &mut PgConnection) -> Vec<DurableTurn<CommandData>> {
    let mut transaction = db.begin().await.unwrap();
    // Row security shows the turns to a writer only.
    transaction
        .execute("SET LOCAL journal.writer = 'on'")
        .await
        .unwrap();
    let documents: Vec<Vec<u8>> = sqlx::query_scalar("SELECT document FROM journal_turn ORDER BY first_seq")
        .fetch_all(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    let codec = Codec::new(journal::Limits::new(256, 1, 1).unwrap());
    documents
        .into_iter()
        .map(|bytes| decode_turn(codec, &bytes, &mut vec![0; bytes.len()]).unwrap())
        .collect()
}

async fn wait_until(
    db: &mut PgConnection,
    what: &str,
    done: impl Fn(&[DurableTurn<CommandData>]) -> bool,
) -> Vec<DurableTurn<CommandData>> {
    tokio::time::timeout(LIMIT, async {
        loop {
            let turns = committed(db).await;
            if done(&turns) {
                return turns;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the node never committed {what}"))
}

/// The document around the present: yesterday's bar, which the data client has, and a session
/// that is open now.
async fn present(node: &mut Node<Jet>, data: &FakeDataConnector, orders: &FakeConnector) {
    const DAY: i64 = 86_400_000_000_000;
    const MINUTE: i64 = 60_000_000_000;
    let now = RealClock::new().now().unix_nanos();
    let yesterday = now - DAY;
    let date = jiff::Timestamp::from_nanosecond(yesterday.into())
        .unwrap()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date()
        .to_string();
    let contract = json!({
        "conid": 1001, "symbol": "ACME", "sec_type": "STK", "long_name": "Acme",
        "primary_exchange": "XNAS", "currency": "USD", "local_symbol": "ACME",
        "trading_class": "ACME", "min_tick": "0.01", "valid_exchanges": ["SMART"],
        "time_zone": "UTC", "trading_hours": "", "liquid_hours": ""
    });
    data.contract(serde_json::from_value(contract).unwrap()).await;
    let hours = json!({"conid": 1001, "time_zone": "UTC", "sessions": []});
    data.hours(serde_json::from_value(hours).unwrap()).await;
    let daily: DailyBar = serde_json::from_value(json!({
        "date": date, "open": "10", "high": "11", "low": "9", "close": "10", "volume": "5"
    }))
    .unwrap();
    data.bar(1001, daily).await;
    orders
        .account_ledger(AccountLedger {
            account: "main".into(),
            base_currency: "USD".into(),
            currencies: vec![CurrencyLedger {
                currency: "USD".into(),
                cash: Decimal::from(10_000),
                exchange_rate: Decimal::ONE,
            }],
        })
        .await;

    let open = json!({"start": now - MINUTE, "end": now + 60 * MINUTE});
    let calendar = &mut node.document["node"]["calendars"][0];
    calendar["coverage"] = json!({"start": now - 2 * DAY, "end": now + 2 * DAY});
    let schedule = &mut calendar["schedules"][0];
    schedule["bars"] = json!([{"start": yesterday - 60 * MINUTE, "end": yesterday}, open]);
    schedule["phases"] = json!([{
        "occurrence": 2, "phase": "continuous",
        "execution": open, "entry": open, "cut_off": now + 60 * MINUTE,
    }]);
    let client = &mut node.document["data_client"];
    client["endpoint"] = json!(data.endpoint());
    client["streams"][0]["delay"] = json!(0);
    client["streams"][0]["date_offset_minutes"] = json!(0);
    let client = &mut node.document["orders_client"];
    client["endpoint"] = json!(orders.endpoint());
    client["query_endpoint"] = json!(orders.endpoint());
    node.document["session"]["heartbeat"] = json!(60_000);
}

/// The same run through the public entry point, with the node's own clock, adapters and venue
/// queries.
#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn a_started_full_node_runs_its_strategy_and_sends_nothing() {
    let data = FakeDataConnector::start(TOKEN).await.unwrap();
    let orders = writable().await;
    let mut node = Node::jetstream(30_000).await;
    present(&mut node, &data, &orders).await;
    let socket = tempfile::tempdir_in("/tmp").unwrap();
    let path = socket.path().join("session.sock");
    node.document["session"]["endpoint"] = json!(path);
    // The connector's session runs as this test does.
    node.document["node"]
        .as_object_mut()
        .unwrap()
        .remove("session_peer_uid");
    let listener = UnixListener::bind(&path).unwrap();

    let buying = Proposer {
        account: "main",
        side: OrderSide::Buy,
    };
    let config = load(&node.document);
    let running = crate::start_full_with_poster(config, vec![implementation(1, buying)], Accept)
        .await
        .unwrap();
    let mut status = running.status();
    let mut db = PgConnection::connect(node.db.url("current").as_str())
        .await
        .unwrap();
    let publish = async |id: &str, event: Event| {
        let (subject, publisher) = match &event {
            Event::ApprovalDecided(_) => ("facts.approvals", "approvals"),
            _ => ("facts.operators", "operators"),
        };
        node.stream.publish(subject, envelope(id, publisher, event)).await;
    };
    let operator_command = |id: &str, command| {
        Event::OperatorCommand(OperatorCommanded {
            command_id: CommandId::new(id).unwrap(),
            principal: 1,
            expires_at_ms: RealClock::new().now().unix_nanos() / 1_000_000 + 60_000,
            command,
        })
    };
    let trade = async {
        let _peer = logon::accept(&listener).await;
        status.wait_for(crate::Status::ready).await.unwrap();
        wait_until(&mut db, "yesterday's bar", |turns| {
            turns
                .iter()
                .any(|turn| matches!(turn.input().payload().0, Input::Market(MarketData::Recovery(_))))
        })
        .await;
        let account = contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new("main").unwrap(),
        };
        let report = OperatorCommand::Reconcile { scope: account };
        publish("report-1", operator_command("report-1", report)).await;
        wait_until(&mut db, "the report", |turns| {
            turns.iter().any(|turn| {
                matches!(
                    turn.input().payload().0,
                    Input::Venue(VenueFact::ReconciliationEnd { .. })
                )
            })
        })
        .await;
        // The instrument is held if its bar was looked for before the history came.
        let instrument = OperatorCommand::ReleaseHold {
            source: HoldSource::Controls,
            scope: OperatorScope::Instrument(InstrumentId::new("ACME").unwrap()),
            reason: HoldReason::Finding {
                control: 4,
                number: Some(3),
            },
        };
        publish("release-1", operator_command("release-1", instrument)).await;
        let startup = OperatorCommand::ReleaseHold {
            source: HoldSource::Kernel,
            scope: OperatorScope::Node,
            reason: HoldReason::Startup,
        };
        publish("release-2", operator_command("release-2", startup)).await;
        let requested = |turns: &[DurableTurn<CommandData>]| {
            turns
                .iter()
                .flat_map(|turn| turn.outputs())
                .find_map(|output| match output.payload() {
                    OutputData::Fact(Fact::Approval(request)) => Some(*request),
                    _ => None,
                })
        };
        let turns = wait_until(&mut db, "an approval request", |turns| requested(turns).is_some()).await;
        let request = requested(&turns).unwrap();
        let decision = Event::ApprovalDecided(ApprovalDecided {
            request_id: request.request_id,
            approved: true,
            scope: approval_scope(request.scope),
            principal: 2,
            expires_at_ns: RealClock::new().now().unix_nanos() + 60_000_000_000,
        });
        publish("approval-1", decision).await;
        wait_until(&mut db, "the withholding", |turns| {
            issued(turns)
                .first()
                .is_some_and(|place| returned(turns)[0].contains(&(*place, node::Code::ShadowWithheld)))
        })
        .await;
    };
    tokio::time::timeout(LIMIT, running.run_until(trade))
        .await
        .unwrap()
        .unwrap();

    let turns = committed(&mut db).await;
    let issued = issued(&turns);
    assert_eq!(issued.len(), 1);
    let [withheld, unknown] = returned(&turns);
    assert_eq!(withheld, [(issued[0], node::Code::ShadowWithheld)]);
    assert_eq!(unknown, []);
    let closed = never_sent(&turns, issued[0]);
    assert_eq!(closed, [ClientOrderId::new("order-main").unwrap()]);
    // The venue was asked over the read path, and no command reached it.
    assert!(!orders.reads().await.is_empty());
    nothing_written(&orders).await;
    node.close().await;
}
