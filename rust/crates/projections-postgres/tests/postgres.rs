#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration fixtures and assertions fail by panicking"
)]
//! Real PostgreSQL tests; see the crate README for the disposable database command.

use clock::Timestamp;
use contracts::{ClientOrderId, ExecutionId, OrderSide};
use ids::{EvidenceId, FeeId, InstrumentId};
use journal::test_support::{MANIFEST, STREAM, manifest, seq};
use journal::{Append, Codec, Disposition, Journal, Limits, Record, Turn};
use journal_postgres::PostgresJournal;
use money::{Currency, Price, Quantity, Size};
use node::{
    Engine, Fact, FeeChange, HoldChange, HoldRequest, Input, InputData, LifecycleInput, OrderChange,
    OutputData, PortfolioChange, Reason, Restriction, Scope, SourceTag, TradingState, VenueFact,
};
use orders::{Execution, Fill, Status};
use portfolio::{Balance, FeeStatus};
use projections_postgres::{Error, Projector, Settings};
use rust_decimal::Decimal;
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, Executor, PgConnection};
use std::num::{NonZeroU32, NonZeroUsize};

type Output = OutputData<serde_json::Value>;
type DurableTurn = Turn<InputData, Output>;

fn codec() -> Codec {
    Codec::new(Limits::new(4, 4096, 4096).unwrap())
}

fn settings(batch: usize) -> Settings {
    Settings {
        enabled: true,
        batch: NonZeroUsize::new(batch).unwrap(),
        statement_timeout_ms: NonZeroU32::new(10_000).unwrap(),
    }
}

struct Env {
    options: PgConnectOptions,
    schema: String,
    admin: PgConnection,
}

impl Env {
    async fn new(name: &str) -> Self {
        let options: PgConnectOptions = std::env::var("PROJECTIONS_TEST_DATABASE_URL")
            .expect("PROJECTIONS_TEST_DATABASE_URL")
            .parse()
            .unwrap();
        let mut admin = PgConnection::connect_with(&options).await.unwrap();
        let schema = format!("projections_test_{name}");
        admin
            .execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str())
            .await
            .unwrap();
        admin
            .execute(format!("CREATE SCHEMA {schema}").as_str())
            .await
            .unwrap();
        admin
            .execute(format!("SET search_path = {schema}").as_str())
            .await
            .unwrap();
        let mut tx = admin.begin().await.unwrap();
        for migration in [
            inbox::MIGRATION,
            journal_postgres::MIGRATION,
            journal_postgres::SNAPSHOT_MIGRATION,
            journal_postgres::DELIVERY_MIGRATION,
            outbox_migration(),
            projections_postgres::MIGRATION,
            projections_postgres::FEE_MIGRATION,
        ] {
            tx.execute(sqlx::raw_sql(migration)).await.unwrap();
        }
        tx.commit().await.unwrap();
        for role in ["projections_test_writer", "projections_test_reader"] {
            admin
                .execute(
                    format!(
                        "DO $$ BEGIN CREATE ROLE {role} NOSUPERUSER NOBYPASSRLS; EXCEPTION WHEN \
                         duplicate_object THEN NULL; END $$"
                    )
                    .as_str(),
                )
                .await
                .unwrap();
            admin
                .execute(format!("GRANT USAGE ON SCHEMA {schema} TO {role}").as_str())
                .await
                .unwrap();
        }
        // The node's journal role, then the projector's: read-only on the journal.
        for grant in [
            "GRANT SELECT, INSERT ON journal_stream, journal_turn, inbox_receipt, journal_obligation TO \
             projections_test_writer",
            "GRANT SELECT ON journal_schema TO projections_test_writer",
            "GRANT UPDATE (committed_end, publication) ON journal_stream TO projections_test_writer",
            "GRANT UPDATE (acknowledged, suppressed_by) ON journal_obligation TO projections_test_writer",
            "GRANT USAGE ON SEQUENCE journal_stream_writer_key_seq TO projections_test_writer",
            "GRANT SELECT ON journal_stream, journal_turn TO projections_test_reader",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON projection_position, projection_order, \
             projection_execution, projection_fee, \
             projection_hold, projection_cursor TO projections_test_reader",
            "GRANT SELECT ON projection_schema TO projections_test_reader",
        ] {
            admin.execute(grant).await.unwrap();
        }
        Self {
            options,
            schema,
            admin,
        }
    }

    async fn connection(&self, role: &str) -> PgConnection {
        let mut connection = PgConnection::connect_with(&self.options).await.unwrap();
        connection
            .execute(format!("SET search_path = {}", self.schema).as_str())
            .await
            .unwrap();
        connection
            .execute(format!("SET ROLE {role}").as_str())
            .await
            .unwrap();
        connection
    }

    async fn journal(&self) -> PostgresJournal {
        PostgresJournal::open(
            self.connection("projections_test_writer").await,
            codec(),
            &manifest(),
        )
        .await
        .unwrap()
    }

    async fn projector(&self, batch: usize) -> Result<Projector, Error> {
        Projector::open(
            self.connection("projections_test_reader").await,
            codec(),
            STREAM,
            settings(batch),
        )
        .await
    }

    /// Every projected row, as text, in a fixed order.
    async fn snapshot(&mut self) -> Vec<String> {
        let mut rows = Vec::new();
        for query in [
            "SELECT concat_ws('|', 'position', venue, account, instrument, quantity, seq) FROM \
             projection_position ORDER BY 1",
            "SELECT concat_ws('|', 'order', client_order_id, status, filled, seq) FROM projection_order \
             ORDER BY 1",
            "SELECT concat_ws('|', 'execution', venue, account, execution_id, instrument, \
             client_order_id, side, quantity, price, executed_at_ns, seq) FROM projection_execution ORDER \
             BY 1",
            "SELECT concat_ws('|', 'fee', venue, account, fee_id, execution_id, currency, amount, status, \
             coalesce(deadline_ns::text, '-'), evidence, seq) FROM projection_fee ORDER BY 1",
            "SELECT concat_ws('|', 'hold', source, scope, placed, reason, restriction, state, seq) FROM \
             projection_hold ORDER BY 1",
            "SELECT concat_ws('|', 'cursor', applied_end) FROM projection_cursor",
        ] {
            let found: Vec<String> = sqlx::query_scalar(query)
                .fetch_all(&mut self.admin)
                .await
                .unwrap();
            rows.extend(found);
        }
        rows
    }
}

fn outbox_migration() -> &'static str {
    outbox::MIGRATION
}

fn scope() -> orders::Scope {
    orders::Scope::new("venue1", "acct1").unwrap()
}

fn execution(id: &str, side: OrderSide, quantity: i64, price: i64) -> Execution {
    Execution {
        scope: scope(),
        instrument: InstrumentId::new("ACME").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side,
        fill: Fill {
            execution_id: ExecutionId::new(id).unwrap(),
            quantity: Quantity::from_decimal(Decimal::from(quantity)).unwrap(),
            price: Price::from_decimal(Decimal::from(price)).unwrap(),
            executed_at: Timestamp::from_unix_nanos(5),
        },
        currency: Currency::new("USD", 2).unwrap(),
    }
}

fn booked(id: &str, position: i64) -> Output {
    OutputData::Fact(Fact::Portfolio(PortfolioChange {
        scope: scope(),
        instrument: InstrumentId::new("ACME").unwrap(),
        execution_id: ExecutionId::new(id).unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        side: OrderSide::Buy,
        filled: Quantity::from_decimal(Decimal::ONE).unwrap(),
        price: Price::from_decimal(Decimal::TEN).unwrap(),
        quantity: Decimal::from(position),
        cash: Balance::new(Decimal::from(1000), Currency::new("USD", 2).unwrap()),
        realized: Balance::new(Decimal::ZERO, Currency::new("USD", 2).unwrap()),
        revision: 1,
    }))
}

fn order(status: Status, filled: i64) -> Output {
    OutputData::Fact(Fact::Order(OrderChange {
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        status,
        filled: Size::from_decimal(Decimal::from(filled)).unwrap(),
    }))
}

fn fee(id: &str, execution: &str, status: FeeStatus) -> Output {
    let usd = Currency::new("USD", 2).unwrap();
    let applied = status == FeeStatus::Applied;
    OutputData::Fact(Fact::Fee(FeeChange {
        scope: scope(),
        id: FeeId::new(id).unwrap(),
        execution: ExecutionId::new(execution).unwrap(),
        order: None,
        evidence: EvidenceId::new("statement-1").unwrap(),
        amount: Balance::new(Decimal::new(125, 2), usd),
        status,
        deadline: (!applied).then(|| Timestamp::from_unix_nanos(9)),
        cash_delta: Decimal::ZERO,
        cash: Decimal::from(1000),
        applied_fees: Decimal::ZERO,
        waiting: Decimal::ZERO,
        net_income: Decimal::ZERO,
        revision: 1,
    }))
}

fn hold(placed: bool, state: TradingState) -> Output {
    hold_with(Scope::Account(scope()), Reason::Operator, placed, state)
}

fn hold_with(scope: Scope, reason: Reason, placed: bool, state: TradingState) -> Output {
    OutputData::Fact(Fact::Hold(HoldChange {
        hold: HoldRequest {
            source: Engine::Controls,
            scope,
            reason,
            restriction: Restriction::Halt,
        },
        placed,
        state,
    }))
}

fn turn(first: u64, input: Input, outputs: Vec<Output>) -> DurableTurn {
    let input = Record::input(
        STREAM,
        seq(first),
        Timestamp::from_unix_nanos(1),
        SourceTag::new(7),
        None,
        InputData(input),
    )
    .unwrap();
    let outputs = outputs
        .into_iter()
        .enumerate()
        .map(|(index, payload)| {
            Record::output(&input, u64::try_from(index).unwrap(), SourceTag::new(0), payload).unwrap()
        })
        .collect();
    Turn::new(MANIFEST, input, outputs, Disposition::Applied).unwrap()
}

/// Four turns: a booked buy and a booked sell, a refused repeat of the sell, a hold released.
/// A fee waits for the sell and is applied with it; another becomes overdue.
fn history() -> Vec<DurableTurn> {
    vec![
        turn(
            1,
            Input::Venue(VenueFact::Execution(execution("e1", OrderSide::Buy, 10, 100))),
            vec![
                order(Status::PartiallyFilled, 10),
                booked("e1", 10),
                fee("f1", "e2", FeeStatus::Waiting),
                fee("f2", "e9", FeeStatus::Waiting),
            ],
        ),
        turn(
            6,
            Input::Venue(VenueFact::Execution(execution("e2", OrderSide::Sell, 4, 101))),
            vec![
                order(Status::Filled, 14),
                booked("e2", 6),
                fee("f1", "e2", FeeStatus::Applied),
                hold(true, TradingState::Halted),
            ],
        ),
        // The same execution again: nothing is booked, so no row.
        turn(
            11,
            Input::Venue(VenueFact::Execution(execution("e2", OrderSide::Sell, 4, 101))),
            vec![],
        ),
        turn(
            12,
            Input::Lifecycle(LifecycleInput::Start),
            vec![
                fee("f2", "e9", FeeStatus::Overdue),
                hold(false, TradingState::Active),
            ],
        ),
    ]
}

async fn append(journal: &mut PostgresJournal, turns: &[DurableTurn], expected_end: u64) {
    journal
        .append(Append {
            expected_end: seq(expected_end),
            turns,
            obligations: &[],
        })
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn projects_the_current_state() {
    let mut env = Env::new("current").await;
    let mut journal = env.journal().await;
    append(&mut journal, &history(), 0).await;
    let mut projector = env.projector(2).await.unwrap();
    assert_eq!(projector.lag().await.unwrap(), 14);
    assert_eq!(projector.catch_up().await.unwrap(), 4);
    assert_eq!(projector.lag().await.unwrap(), 0);
    assert_eq!(
        env.snapshot().await,
        [
            "position|venue1|acct1|ACME|6|8",
            "order|order-1|filled|14|7",
            "execution|venue1|acct1|e1|ACME|order-1|buy|10|100|5|1",
            "execution|venue1|acct1|e2|ACME|order-1|sell|4|101|5|6",
            "fee|venue1|acct1|f1|e2|USD|1.25|applied|-|statement-1|9",
            "fee|venue1|acct1|f2|e9|USD|1.25|overdue|9|statement-1|13",
            "hold|controls|account:venue1/acct1|f|operator|halt|active|14",
            "cursor|14",
        ]
        .map(str::to_owned)
    );
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn rebuild_equals_incremental() {
    let mut env = Env::new("rebuild").await;
    let mut journal = env.journal().await;
    let turns = history();
    let mut projector = env.projector(1).await.unwrap();
    // Incrementally, as the journal grows.
    append(&mut journal, &turns[..2], 0).await;
    assert_eq!(projector.catch_up().await.unwrap(), 2);
    append(&mut journal, &turns[2..], 10).await;
    assert_eq!(projector.catch_up().await.unwrap(), 2);
    let incremental = env.snapshot().await;
    assert_eq!(projector.rebuild().await.unwrap(), 4);
    assert_eq!(env.snapshot().await, incremental);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn applying_a_record_twice_changes_nothing() {
    let mut env = Env::new("duplicate").await;
    let mut journal = env.journal().await;
    append(&mut journal, &history(), 0).await;
    let mut projector = env.projector(10).await.unwrap();
    projector.catch_up().await.unwrap();
    let once = env.snapshot().await;
    // A crash after the rows but before the cursor cannot happen (one transaction); losing the
    // cursor alone has the same effect on the rows: every turn is applied again.
    env.admin.execute("DELETE FROM projection_cursor").await.unwrap();
    assert_eq!(projector.catch_up().await.unwrap(), 4);
    assert_eq!(env.snapshot().await, once);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_failed_batch_leaves_rows_and_cursor_together() {
    let mut env = Env::new("atomic").await;
    let mut journal = env.journal().await;
    append(&mut journal, &history(), 0).await;
    // A turn this version does not understand, in the second place of the first batch.
    env.admin
        .execute("UPDATE journal_turn SET document = '{\"unknown\":1}'::text::bytea WHERE first_seq = 6")
        .await
        .unwrap();
    let mut projector = env.projector(10).await.unwrap();
    assert!(matches!(projector.step().await, Err(Error::Unrecognised(_))));
    // Nothing of the first turn stayed behind either.
    assert!(env.snapshot().await.is_empty());
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn the_fee_migration_fills_the_table_from_records_already_applied() {
    let mut env = Env::new("upgrade").await;
    let mut journal = env.journal().await;
    append(&mut journal, &history(), 0).await;
    let mut projector = env.projector(10).await.unwrap();
    projector.catch_up().await.unwrap();
    let whole = env.snapshot().await;
    // Back to the tables of version 1, with every record already applied.
    env.admin
        .execute("DROP TABLE projection_fee; UPDATE projection_schema SET version = 1")
        .await
        .unwrap();
    env.admin
        .execute(projections_postgres::FEE_MIGRATION)
        .await
        .unwrap();
    env.admin
        .execute("GRANT SELECT, INSERT, UPDATE, DELETE ON projection_fee TO projections_test_reader")
        .await
        .unwrap();
    assert_eq!(projector.catch_up().await.unwrap(), 4);
    assert_eq!(env.snapshot().await, whole);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn an_unknown_schema_version_is_refused() {
    let mut env = Env::new("version").await;
    let _journal = env.journal().await;
    env.admin
        .execute("UPDATE projection_schema SET version = 1")
        .await
        .unwrap();
    assert!(matches!(env.projector(1).await, Err(Error::SchemaVersion)));
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn the_projector_role_cannot_change_the_schema() {
    let env = Env::new("rights").await;
    let _journal = env.journal().await;
    let mut projector = env.projector(1).await.unwrap();
    projector.catch_up().await.unwrap();
    let mut connection = env.connection("projections_test_reader").await;
    assert!(connection.execute("CREATE TABLE intruder (a int)").await.is_err());
    assert!(connection.execute("DROP TABLE projection_hold").await.is_err());
    assert!(connection.execute("DELETE FROM journal_turn").await.is_err());
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn holds_differing_in_reason_or_account_stay_separate() {
    let mut env = Env::new("holds").await;
    let mut journal = env.journal().await;
    let slashed = |venue: &str, account: &str| Scope::Account(orders::Scope::new(venue, account).unwrap());
    let turns = [
        turn(
            1,
            Input::Lifecycle(LifecycleInput::Start),
            vec![
                hold_with(Scope::Node, Reason::Operator, true, TradingState::Halted),
                hold_with(Scope::Node, Reason::Startup, true, TradingState::Halted),
                hold_with(slashed("a/b", "c"), Reason::Operator, true, TradingState::Halted),
            ],
        ),
        turn(
            5,
            Input::Lifecycle(LifecycleInput::Start),
            vec![
                hold_with(slashed("a", "b/c"), Reason::Operator, true, TradingState::Halted),
                hold_with(Scope::Node, Reason::Operator, false, TradingState::Halted),
            ],
        ),
    ];
    append(&mut journal, &turns, 0).await;
    env.projector(10).await.unwrap().catch_up().await.unwrap();
    let placed: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws('|', scope, reason) FROM projection_hold WHERE placed ORDER BY 1",
    )
    .fetch_all(&mut env.admin)
    .await
    .unwrap();
    assert_eq!(
        placed,
        [
            "account:a%2Fb/c|operator",
            "account:a/b%2Fc|operator",
            "node|startup"
        ]
        .map(str::to_owned)
    );
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_batch_is_bounded_in_records_not_turns() {
    let env = Env::new("records").await;
    let mut journal = env.journal().await;
    append(&mut journal, &history(), 0).await;
    // The first turn has five records, the second five: five plus five exceeds 6.
    let mut projector = env.projector(6).await.unwrap();
    assert_eq!(projector.step().await.unwrap(), 1);
    assert_eq!(projector.lag().await.unwrap(), 9);
    // A turn larger than the bound is still applied, alone.
    let mut projector = env.projector(1).await.unwrap();
    assert_eq!(projector.step().await.unwrap(), 1);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_timeout_beyond_what_postgres_accepts_is_refused() {
    let env = Env::new("timeout").await;
    let _journal = env.journal().await;
    let result = Projector::open(
        env.connection("projections_test_reader").await,
        codec(),
        STREAM,
        Settings {
            enabled: true,
            batch: NonZeroUsize::MIN,
            statement_timeout_ms: NonZeroU32::new(u32::MAX).unwrap(),
        },
    )
    .await;
    assert!(matches!(result, Err(Error::Timeout)));
}
