#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration fixtures and assertions fail by panicking"
)]
//! Real PostgreSQL tests; see the crate README for the disposable database command.

mod composition;
mod script;

#[path = "../../controls-engine/tests/common/mod.rs"]
mod controls_fixtures;

use clock::Timestamp;
use contracts::{ClientOrderId, ExecutionId, OrderSide};
use ids::{CommandId, EvidenceId, FeeId, InstrumentId, PrincipalTag};
use journal::test_support::{MANIFEST, STREAM, manifest, seq};
use journal::{Append, Codec, Disposition, Journal, Limits, Record, Turn};
use journal_postgres::PostgresJournal;
use money::{Currency, Price, Quantity, Size};
use node::{
    Approval, Code, Correlation, Engine, Fact, FeeChange, HoldChange, HoldRequest, Input, InputData,
    LifecycleInput, Notice, OperatorCommand, OperatorInput, OrderChange, OutputData, PortfolioChange, Reason,
    Restriction, Scope, Severity, SourceTag, TradingState, VenueFact,
};
use node_runtime::Arrivals;
use orders::{Execution, Fill, Status};
use portfolio::{Balance, FeeStatus};
use projections_postgres::{
    AuditFinding, AuditMonitor, AuditProjector, AuditSettings, Error, Projector, Settings, Verification,
};
use rust_decimal::Decimal;
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, Executor, PgConnection};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::time::Duration;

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
        audit: AuditSettings::default(),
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
            projections_postgres::AUDIT_MIGRATION,
            projections_postgres::STRATEGY_RECORD_MIGRATION,
        ] {
            tx.execute(sqlx::raw_sql(migration)).await.unwrap();
        }
        tx.commit().await.unwrap();
        for role in [
            "projections_test_writer",
            "projections_test_reader",
            "projections_test_auditor",
        ] {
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
            "GRANT SELECT, INSERT, DELETE ON projection_strategy_record TO projections_test_reader",
            "GRANT SELECT ON projection_schema TO projections_test_reader",
            // The audit log's role, which can only add to the log.
            "GRANT SELECT ON journal_stream, journal_turn, projection_schema TO projections_test_auditor",
            "GRANT SELECT, INSERT ON projection_audit TO projections_test_auditor",
            "GRANT SELECT, INSERT, UPDATE ON projection_audit_head TO projections_test_auditor",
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
            "SELECT concat_ws('|', 'decision', encode(stream_id, 'hex'), seq, at_ns, strategy_tag, code, \
             coalesce(client_order_id, '-'), coalesce(instrument, '-'), coalesce(value_1::text, '-'), \
             coalesce(value_2::text, '-'), coalesce(value_3::text, '-'), coalesce(value_4::text, '-')) \
             FROM projection_strategy_record ORDER BY seq",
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

fn decisions() -> DurableTurn {
    turn(
        1,
        Input::Lifecycle(LifecycleInput::Start),
        vec![
            order(Status::Working, 0),
            OutputData::StrategyRecord(node::StrategyRecord {
                strategy: ids::StrategyTag(u16::MAX),
                decision: strategy_engine::DecisionRecord {
                    code: 7,
                    order: Some(ClientOrderId::new("order-1").unwrap()),
                    instrument: Some(InstrumentId::new("ACME").unwrap()),
                    values: [Some(i64::MIN), Some(-1), Some(0), Some(i64::MAX)],
                },
            }),
            hold(true, TradingState::Halted),
            OutputData::StrategyRecord(node::StrategyRecord {
                strategy: ids::StrategyTag(2),
                decision: strategy_engine::DecisionRecord {
                    code: u16::MAX,
                    order: None,
                    instrument: None,
                    values: [None, Some(12), None, None],
                },
            }),
        ],
    )
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn strategy_records_keep_their_positions_and_optional_values_on_replay_and_rebuild() {
    let mut env = Env::new("decisions").await;
    let mut journal = env.journal().await;
    append(&mut journal, &[decisions()], 0).await;
    let mut projector = env.projector(10).await.unwrap();
    assert_eq!(projector.step().await.unwrap(), 1);
    let once = env.snapshot().await;
    assert_eq!(
        once,
        [
            "order|order-1|working|0|2",
            "hold|controls|account:venue1/acct1|t|operator|halt|halted|4",
            "decision|01010101010101010101010101010101|3|1|65535|7|order-1|ACME|-9223372036854775808|-1|0|9223372036854775807",
            "decision|01010101010101010101010101010101|5|1|2|65535|-|-|-|12|-|-",
            "cursor|5",
        ]
    );
    env.admin.execute("DELETE FROM projection_cursor").await.unwrap();
    assert_eq!(projector.step().await.unwrap(), 1);
    assert_eq!(env.snapshot().await, once);
    // Rebuild must remove stale rows even though a repeated insert keeps the original.
    env.admin
        .execute("UPDATE projection_strategy_record SET code = 0")
        .await
        .unwrap();
    assert_eq!(projector.rebuild().await.unwrap(), 1);
    assert_eq!(env.snapshot().await, once);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn upgrading_from_three_backfills_strategy_records_and_preserves_the_audit_chain() {
    let mut env = Env::new("decision_upgrade").await;
    let mut journal = env.journal().await;
    append(&mut journal, &[decisions()], 0).await;
    let mut audit = env
        .audit("projections_test_auditor", audit_settings(10, 100))
        .await;
    audit.catch_up().await.unwrap();
    let chain = audit.verify().await.unwrap();
    // Only the manifest and hold enter the chain.
    assert!(matches!(chain, Verification::Intact { entries: 2, .. }));
    env.projector(10).await.unwrap().catch_up().await.unwrap();
    let expected = env.snapshot().await;
    // Recreate version 3 with the current cursor already past both decisions.
    env.admin
        .execute("DROP TABLE projection_strategy_record; UPDATE projection_schema SET version = 3")
        .await
        .unwrap();
    assert!(matches!(env.projector(10).await, Err(Error::SchemaVersion)));
    env.admin
        .execute(projections_postgres::STRATEGY_RECORD_MIGRATION)
        .await
        .unwrap();
    env.admin
        .execute("GRANT SELECT, INSERT ON projection_strategy_record TO projections_test_reader")
        .await
        .unwrap();
    assert_eq!(env.projector(10).await.unwrap().catch_up().await.unwrap(), 1);
    assert_eq!(env.snapshot().await, expected);
    assert_eq!(audit.verify().await.unwrap(), chain);
    assert_eq!(audit.catch_up().await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn missing_strategy_record_rights_roll_back_the_order_and_cursor() {
    let mut env = Env::new("decision_rights").await;
    let mut journal = env.journal().await;
    append(&mut journal, &[decisions()], 0).await;
    env.admin
        .execute("REVOKE ALL ON projection_strategy_record FROM projections_test_reader")
        .await
        .unwrap();
    let error = env.projector(10).await.unwrap().step().await.unwrap_err();
    assert!(
        error.to_string().contains("projection_strategy_record"),
        "{error}"
    );
    assert!(env.snapshot().await.is_empty());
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
            audit: AuditSettings::default(),
        },
    )
    .await;
    assert!(matches!(result, Err(Error::Timeout)));
}

/// An operator's halt with its hold and notice, an approval, then a release. The order and
/// portfolio records between them are not the audit log's.
fn audited() -> Vec<DurableTurn> {
    let operator = |command| {
        Input::Operator(OperatorInput {
            command_id: CommandId::new("command-1").unwrap(),
            principal: PrincipalTag(3),
            expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
            command,
        })
    };
    vec![
        turn(
            1,
            operator(OperatorCommand::Halt { scope: Scope::Node }),
            vec![
                hold(true, TradingState::Halted),
                order(Status::Working, 0),
                OutputData::Notice(Notice {
                    hold_reason: None,
                    source: Engine::Controls,
                    severity: Severity::Warning,
                    code: Code::InvalidInput,
                    scope: Scope::Node,
                    correlation: Correlation::default(),
                }),
            ],
        ),
        turn(
            5,
            Input::Approval(Approval {
                request_id: CommandId::new("command-2").unwrap(),
                approved: true,
                scope: Scope::Account(scope()),
                principal: PrincipalTag(4),
                expires_at: Timestamp::from_unix_nanos(9),
            }),
            vec![booked("e1", 10)],
        ),
        turn(
            7,
            operator(OperatorCommand::ReleaseHold {
                source: Engine::Controls,
                scope: Scope::Node,
                reason: Reason::Startup,
            }),
            vec![hold(false, TradingState::Active)],
        ),
    ]
}

fn audit_settings(batch: usize, max_lag: u64) -> Settings {
    Settings {
        audit: AuditSettings {
            enabled: true,
            max_lag: NonZeroU64::new(max_lag),
            ..AuditSettings::default()
        },
        ..settings(batch)
    }
}

impl Env {
    async fn audit(&self, role: &str, settings: Settings) -> AuditProjector {
        AuditProjector::open(self.connection(role).await, codec(), STREAM, settings)
            .await
            .unwrap()
    }

    async fn audit_rows(&mut self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT concat_ws('|', position, seq, kind, coalesce(principal::text, '-'), coalesce(scope, \
             '-'), encode(hash, 'hex')) FROM projection_audit ORDER BY position",
        )
        .fetch_all(&mut self.admin)
        .await
        .unwrap()
    }
}

/// Runs the `audit-verify` command as the auditor and returns its exit status and output.
fn audit_verify(env: &Env) -> (Option<i32>, String) {
    let mut url: url::Url = std::env::var("PROJECTIONS_TEST_DATABASE_URL")
        .unwrap()
        .parse()
        .unwrap();
    url.query_pairs_mut()
        .append_pair("options[search_path]", &env.schema)
        .append_pair("options[role]", "projections_test_auditor");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_audit-verify"))
        .arg("01".repeat(16))
        .env("PROJECTIONS_DATABASE_URL", url.as_str())
        .output()
        .unwrap();
    (output.status.code(), String::from_utf8(output.stdout).unwrap())
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn the_verify_command_exits_with_the_state_of_the_chain() {
    let mut env = Env::new("command").await;
    let mut journal = env.journal().await;
    append(&mut journal, &audited(), 0).await;
    let mut audit = env
        .audit("projections_test_auditor", audit_settings(500, 100))
        .await;
    audit.catch_up().await.unwrap();
    let Verification::Intact { head, .. } = audit.verify().await.unwrap() else {
        panic!("the chain is intact");
    };
    let head: String = head.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        audit_verify(&env),
        (Some(0), format!("intact: 7 rows, head {head}\n"))
    );
    env.admin
        .execute("UPDATE projection_audit SET principal = 9 WHERE position = 3")
        .await
        .unwrap();
    assert_eq!(
        audit_verify(&env),
        (Some(1), "broken: the first bad row is position 3\n".to_owned())
    );
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn the_log_of_a_replayed_run_equals_the_live_log() {
    let live_turns = script::live();
    let replayed_turns = script::replayed(&live_turns);
    let mut logs = Vec::new();
    for (schema, turns, batch) in [
        ("replay_live", &live_turns, 1),
        ("replay_again", &replayed_turns, 500),
    ] {
        let mut env = Env::new(schema).await;
        let mut journal = env.journal().await;
        append(&mut journal, turns, 0).await;
        env.audit("projections_test_auditor", audit_settings(batch, 100))
            .await
            .catch_up()
            .await
            .unwrap();
        logs.push(env.audit_rows().await);
    }
    let kinds: std::collections::BTreeSet<&str> =
        logs[0].iter().map(|row| row.split('|').nth(2).unwrap()).collect();
    let every_kind = [
        "approval",
        "approval_disposition",
        "control_decision",
        "control_finding",
        "hold",
        "manifest",
        "notice",
        "operator_command",
    ];
    assert_eq!(kinds.into_iter().collect::<Vec<_>>(), every_kind);
    // Rows and hashes alike.
    assert_eq!(logs[1], logs[0]);
}

fn without_hashes(rows: &[String]) -> Vec<&str> {
    rows.iter().map(|row| row.rsplit_once('|').unwrap().0).collect()
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn the_audit_log_holds_the_listed_kinds_and_rebuilds_to_the_same_hashes() {
    let mut env = Env::new("audit").await;
    let mut journal = env.journal().await;
    let turns = audited();
    let head = std::env::temp_dir().join(format!("projections-audit-head-{}", std::process::id()));
    let mut settings = audit_settings(1, 100);
    settings.audit.export_head = Some(head.clone());
    let mut audit = env.audit("projections_test_auditor", settings).await;
    append(&mut journal, &turns[..2], 0).await;
    assert_eq!(audit.catch_up().await.unwrap(), 2);
    append(&mut journal, &turns[2..], 6).await;
    assert_eq!(audit.catch_up().await.unwrap(), 1);
    let live = env.audit_rows().await;
    assert_eq!(
        without_hashes(&live),
        [
            "1|1|manifest|-|-",
            "2|1|operator_command|3|node",
            "3|2|hold|3|account:venue1/acct1",
            "4|4|notice|3|node",
            "5|5|approval|4|account:venue1/acct1",
            "6|7|operator_command|3|node",
            "7|8|hold|3|account:venue1/acct1",
        ]
    );
    let Verification::Intact {
        entries: 7,
        head: last,
    } = audit.verify().await.unwrap()
    else {
        panic!("the chain is intact");
    };
    let exported = std::fs::read_to_string(&head).unwrap();
    std::fs::remove_file(&head).unwrap();
    let last: String = last.iter().map(|byte| format!("{byte:02x}")).collect();
    assert!(exported.ends_with(&format!("{} 7 {last}\n", "01".repeat(16))));
    // The running role cannot rewrite the log; the owner rebuilds it.
    let mut connection = env.connection("projections_test_auditor").await;
    assert!(connection.execute("DELETE FROM projection_audit").await.is_err());
    assert!(
        connection
            .execute("UPDATE projection_audit SET kind = 'hold'")
            .await
            .is_err()
    );
    let mut owner = AuditProjector::open(
        {
            let mut connection = PgConnection::connect_with(&env.options).await.unwrap();
            connection
                .execute(format!("SET search_path = {}", env.schema).as_str())
                .await
                .unwrap();
            connection
        },
        codec(),
        STREAM,
        audit_settings(500, 100),
    )
    .await
    .unwrap();
    assert_eq!(owner.rebuild().await.unwrap(), 3);
    assert_eq!(env.audit_rows().await, live);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_changed_removed_or_swapped_audit_row_is_found() {
    let mut env = Env::new("tamper").await;
    let mut journal = env.journal().await;
    append(&mut journal, &audited(), 0).await;
    let mut audit = env
        .audit("projections_test_auditor", audit_settings(500, 100))
        .await;
    audit.catch_up().await.unwrap();
    env.admin
        .execute("CREATE TABLE saved AS TABLE projection_audit; CREATE TABLE saved_head AS TABLE projection_audit_head")
        .await
        .unwrap();
    for (damage, first_bad) in [
        ("UPDATE projection_audit SET principal = 9 WHERE position = 3", 3),
        ("DELETE FROM projection_audit WHERE position = 3", 3),
        ("DELETE FROM projection_audit WHERE position = 7", 7),
        (
            "UPDATE projection_audit SET position = 100 WHERE position = 2; \
             UPDATE projection_audit SET position = 2 WHERE position = 3; \
             UPDATE projection_audit SET position = 3 WHERE position = 100",
            2,
        ),
        ("DELETE FROM projection_audit_head", 1),
    ] {
        env.admin.execute(damage).await.unwrap();
        assert_eq!(
            audit.verify().await.unwrap(),
            Verification::Broken {
                position: first_bad,
                recorded: true
            },
            "{damage}"
        );
        assert_eq!(
            audit.finding().await,
            Some(AuditFinding::ChainBroken { position: first_bad })
        );
        assert!(matches!(
            audit.step().await,
            Err(Error::BrokenChain { position }) if position == first_bad
        ));
        env.admin
            .execute(
                "DELETE FROM projection_audit; INSERT INTO projection_audit TABLE saved; \
                 DELETE FROM projection_audit_head; INSERT INTO projection_audit_head TABLE saved_head",
            )
            .await
            .unwrap();
        assert_eq!(audit.step().await.unwrap(), 0);
        assert_eq!(audit.finding().await, None);
    }
    // A shortened end is found by the next step, without a check of the whole chain.
    env.admin
        .execute("DELETE FROM projection_audit WHERE position = 7")
        .await
        .unwrap();
    assert!(matches!(
        audit.step().await,
        Err(Error::BrokenChain { position: 7 })
    ));
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_stopped_or_lagging_audit_log_is_a_finding_until_the_cause_is_gone() {
    let mut env = Env::new("lag").await;
    let mut journal = env.journal().await;
    append(&mut journal, &audited(), 0).await;
    let mut audit = env
        .audit("projections_test_auditor", audit_settings(500, 7))
        .await;
    assert_eq!(audit.finding().await, Some(AuditFinding::Behind { lag: 8 }));
    env.admin
        .execute("REVOKE INSERT ON projection_audit FROM projections_test_auditor")
        .await
        .unwrap();
    assert!(audit.step().await.is_err());
    assert_eq!(audit.finding().await, Some(AuditFinding::Stopped));
    env.admin
        .execute("GRANT INSERT ON projection_audit TO projections_test_auditor")
        .await
        .unwrap();
    audit.catch_up().await.unwrap();
    assert_eq!(audit.finding().await, None);

    let mut unbounded = audit_settings(1, 1);
    unbounded.audit.max_lag = None;
    let opened = AuditProjector::open(
        env.connection("projections_test_auditor").await,
        codec(),
        STREAM,
        unbounded,
    )
    .await;
    assert!(matches!(opened, Err(Error::MaxLag)));
}

/// The audit log's monitor and a node it reports to.
struct Watched {
    monitor: AuditMonitor,
    node: composition::Composed,
}

const MONITOR: SourceTag = SourceTag::new(9);

impl Watched {
    async fn start(env: &Env, settings: Settings) -> Self {
        let projector = env.audit("projections_test_auditor", settings).await;
        Self {
            monitor: AuditMonitor::start(projector, MONITOR).unwrap(),
            node: composition::Composed::new(MONITOR),
        }
    }

    /// Takes the monitor's next reading through a turn of the node, and says whether the audit
    /// log's hold is then in force.
    async fn next(&mut self) -> bool {
        let reading = std::future::poll_fn(|context| self.monitor.poll_input(context));
        let external = tokio::time::timeout(Duration::from_secs(20), reading)
            .await
            .expect("a reading");
        self.node.take(external.source(), external.input().clone());
        self.held()
    }

    fn held(&self) -> bool {
        self.node.audit_held()
    }

    /// While the cause stands, nothing says it is gone.
    async fn stays_held(&mut self) {
        let reading = std::future::poll_fn(|context| self.monitor.poll_input(context));
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), reading)
                .await
                .is_err()
        );
        assert!(self.held());
    }
}

/// `count` further turns after [`audited`], each one row of the audit log.
fn halts(count: usize) -> Vec<DurableTurn> {
    (9..)
        .take(count)
        .map(|position| {
            let halt = OperatorInput {
                command_id: CommandId::new("halt").unwrap(),
                principal: PrincipalTag(3),
                expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
                command: OperatorCommand::Halt { scope: Scope::Node },
            };
            turn(position, Input::Operator(halt), vec![])
        })
        .collect()
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_stopped_audit_log_holds_trading_until_it_writes_again() {
    let mut env = Env::new("hold_stopped").await;
    let mut journal = env.journal().await;
    append(&mut journal, &audited(), 0).await;
    let mut watched = Watched::start(&env, audit_settings(500, 100)).await;
    assert!(!watched.next().await);
    env.admin
        .execute("REVOKE INSERT ON projection_audit FROM projections_test_auditor")
        .await
        .unwrap();
    append(&mut journal, &halts(1), 8).await;
    assert!(watched.next().await);
    watched.stays_held().await;
    env.admin
        .execute("GRANT INSERT ON projection_audit TO projections_test_auditor")
        .await
        .unwrap();
    assert!(!watched.next().await);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_broken_audit_chain_holds_trading_until_it_is_repaired() {
    let mut env = Env::new("hold_broken").await;
    let mut journal = env.journal().await;
    append(&mut journal, &audited(), 0).await;
    let mut watched = Watched::start(&env, audit_settings(500, 100)).await;
    assert!(!watched.next().await);
    // The first reading follows the first step, which has written the whole log.
    env.admin
        .execute(
            "CREATE TABLE saved AS TABLE projection_audit; CREATE TABLE saved_head AS TABLE \
             projection_audit_head; DELETE FROM projection_audit WHERE position = 7",
        )
        .await
        .unwrap();
    assert!(watched.next().await);
    watched.stays_held().await;
    env.admin
        .execute(
            "BEGIN; DELETE FROM projection_audit; INSERT INTO projection_audit TABLE saved; DELETE FROM \
             projection_audit_head; INSERT INTO projection_audit_head TABLE saved_head; COMMIT",
        )
        .await
        .unwrap();
    assert!(!watched.next().await);
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_lagging_audit_log_holds_trading_until_it_has_caught_up() {
    let mut env = Env::new("hold_lag").await;
    let mut journal = env.journal().await;
    append(&mut journal, &audited(), 0).await;
    append(&mut journal, &halts(200), 8).await;
    // One batch catches the whole log up, long before the node asks.
    let mut watched = Watched::start(&env, audit_settings(500, 1)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(watched.next().await);
    assert!(!watched.next().await);
    let written: i64 = sqlx::query_scalar("SELECT applied_end FROM projection_audit_head")
        .fetch_one(&mut env.admin)
        .await
        .unwrap();
    assert!(written >= 207, "released only within max_lag, at {written}");
}

#[tokio::test]
#[ignore = "needs PROJECTIONS_TEST_DATABASE_URL"]
async fn a_lag_that_persists_keeps_the_hold() {
    let mut env = Env::new("hold_lagging").await;
    let mut journal = env.journal().await;
    append(&mut journal, &audited(), 0).await;
    append(&mut journal, &halts(200), 8).await;
    // An uncommitted row at position 101 makes the batch that reaches it wait, with the batches
    // before it committed.
    env.admin.execute("BEGIN").await.unwrap();
    sqlx::query(
        "INSERT INTO projection_audit (stream_id, position, seq, kind, at_ns, source, detail, \
         prev_hash, hash) VALUES ($1, 101, 0, '', 0, 0, '', $2, $2)",
    )
    .bind(STREAM.bytes().as_slice())
    .bind([0_u8; 32].as_slice())
    .execute(&mut env.admin)
    .await
    .unwrap();
    let mut watched = Watched::start(&env, audit_settings(50, 1)).await;
    assert!(watched.next().await);
    watched.stays_held().await;
    let mut other = env.connection("projections_test_auditor").await;
    let written: i64 = sqlx::query_scalar("SELECT applied_end FROM projection_audit_head")
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert!(written < 206, "still beyond max_lag, at {written}");
    env.admin.execute("ROLLBACK").await.unwrap();
    assert!(!watched.next().await);
}
