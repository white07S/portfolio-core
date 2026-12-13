use clock::Timestamp;
use journal::{
    Append, Appended, BuildId, Disposition, Journal, Limits, Manifest, ManifestData, ManifestId, Record,
    StreamId, Turn,
};
use node::{
    Code, Correlation, DurableTurn, Engine, HoldRequest, Input, InputData, LifecycleInput, Scope, Severity,
    SourceTag,
};
use node_runtime::Release;
use notify_http::{MinSeverity, Settings, notice_id};
use sqlx::{Connection, Executor, PgConnection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::*;
use crate::store::Committed;

const STREAM: StreamId = StreamId::new([7; 16]);
const MANIFEST: ManifestId = ManifestId::new([8; 16]);
const LIMIT: Duration = Duration::from_secs(10);

fn codec() -> Codec {
    Codec::new(Limits::new(4, 4096, 4096).unwrap())
}

fn turn(after: RecordSeq, severity: Severity) -> DurableTurn<CommandData> {
    let source = SourceTag::new(1);
    let input = Record::input(
        STREAM,
        after.next().unwrap(),
        Timestamp::from_unix_nanos(1),
        source,
        None,
        InputData(Input::Lifecycle(LifecycleInput::Start)),
    )
    .unwrap();
    let other = OutputData::HoldRequest(HoldRequest::fault(Code::TimerLate));
    let outputs = vec![
        Record::output(&input, 0, source, other).unwrap(),
        Record::output(&input, 1, source, OutputData::Notice(notice(severity))).unwrap(),
    ];
    Turn::new(MANIFEST, input, outputs, Disposition::Applied).unwrap()
}

fn notice(severity: Severity) -> Notice {
    Notice {
        hold_reason: None,
        source: Engine::Kernel,
        severity,
        code: Code::TimerLate,
        scope: Scope::Node,
        correlation: Correlation::default(),
    }
}

#[test]
fn rejects_a_different_output_and_an_absent_position() {
    let turn = turn(RecordSeq::BEFORE_FIRST, Severity::Info);
    let mut bytes = vec![0; codec().limits().turn_bytes()];
    let len = codec().encode_turn(&turn, &mut bytes).unwrap();
    bytes.truncate(len);
    for seq in [turn.outputs()[0].seq(), turn.footer().end.next().unwrap()] {
        assert!(matches!(selected(codec(), &bytes, seq), Err(StoreError::Corrupt)));
    }
    bytes.push(b' ');
    assert!(matches!(
        selected(codec(), &bytes, turn.footer().end),
        Err(StoreError::Corrupt)
    ));
}

async fn open(url: &str, schema: &str) -> PostgresJournal {
    let id = BuildId::new("example").unwrap();
    let manifest = Manifest::new(
        STREAM,
        MANIFEST,
        ManifestData {
            configuration: (),
            definitions: (),
            calendar: (),
            initial_balances: (),
            strategy_id: id,
            build_id: id,
            initial_counters: (),
        },
    );
    let mut connection = PgConnection::connect(url).await.unwrap();
    connection
        .execute(format!("SET search_path = {schema}").as_str())
        .await
        .unwrap();
    PostgresJournal::open(connection, codec(), &manifest)
        .await
        .unwrap()
}

async fn commit(writer: &mut PostgresJournal, release: &mut Committed, severity: Severity) -> RecordSeq {
    let expected_end = *release.wake.borrow();
    let turn = turn(expected_end, severity);
    let end = turn.footer().end;
    let destination = release.destination(turn.outputs()[1].payload()).unwrap();
    let result = writer
        .append(Append {
            expected_end,
            turns: std::slice::from_ref(&turn),
            obligations: &[Obligation {
                seq: end,
                destination,
            }],
        })
        .await
        .unwrap();
    assert_eq!(result, Appended::Committed { end });
    release.release(&turn);
    end
}

async fn pending(writer: &mut PostgresJournal) -> Vec<RecordSeq> {
    let mut page = [RecordSeq::BEFORE_FIRST; 3];
    let count = writer
        .pending(NOTICES, RecordSeq::BEFORE_FIRST, &mut page)
        .await
        .unwrap();
    page[..count].to_vec()
}

#[derive(Clone)]
struct Custom(mpsc::Sender<(String, oneshot::Sender<u16>)>);

impl NoticePoster for Custom {
    async fn post(&self, at: NoticeAt, notice: &Notice) -> Result<Posted, PostError> {
        if notice.severity == Severity::Info {
            return Ok(Posted::BelowMinimum);
        }
        let (reply, response) = oneshot::channel();
        let status = timeout(LIMIT, async {
            self.0.send((notice_id(at.stream, at.seq), reply)).await.unwrap();
            response.await.unwrap()
        })
        .await
        .map_err(|_| PostError::Timeout)?;
        match status {
            200 => Ok(Posted::Delivered),
            _ => Err(PostError::Status(status)),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn retries_back_off_to_thirty_seconds_and_task_loss_is_fatal() {
    let (_wake, commits) = watch::channel(RecordSeq::BEFORE_FIRST);
    let (send, mut requests) = mpsc::channel(1);
    let mut notices = Notices::new(codec(), commits, Custom(send), |error| {
        assert_eq!(error, PostError::Status(503));
    });
    let at = NoticeAt {
        stream: STREAM,
        seq: RecordSeq::new(3).unwrap(),
    };
    notices.start_post(at, notice(Severity::Warning));
    let (key, mut reply) = requests.recv().await.unwrap();
    for secs in [1, 2, 4, 8, 16, 30, 30] {
        reply.send(503).unwrap();
        let before = Duration::from_secs(secs).saturating_sub(Duration::from_millis(10));
        assert!(timeout(before, requests.recv()).await.is_err());
        let next = timeout(Duration::from_millis(20), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.0, key);
        reply = next.1;
    }
    notices.posting.abort_all();
    assert!(matches!(notices.wait().await, Err(Error::TaskEnded)));
}

async fn contract<R: AsyncFnOnce(u16)>(
    poster: impl NoticePoster + Clone,
    mut receive: impl AsyncFnMut(String) -> R,
) {
    let url = std::env::var("JOURNAL_TEST_DATABASE_URL").unwrap();
    let mut db = PgConnection::connect(&url).await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut db)
        .await
        .unwrap();
    let schema = format!("notices_test_{pid}");
    db.execute(format!("CREATE SCHEMA {schema}; SET search_path = {schema}").as_str())
        .await
        .unwrap();
    for migration in [
        inbox::MIGRATION,
        journal_postgres::MIGRATION,
        journal_postgres::SNAPSHOT_MIGRATION,
        journal_postgres::DELIVERY_MIGRATION,
    ] {
        db.execute(sqlx::raw_sql(migration)).await.unwrap();
    }
    let mut writer = open(&url, &schema).await;
    let (wake, commits) = watch::channel(RecordSeq::BEFORE_FIRST);
    let mut release = Committed {
        queries: Vec::new(),
        adoption: None,
        wake,
        status: watch::Sender::new(crate::Status::default()),
        publish_data: false,
        gaps: watch::Sender::new(None),
    };
    let (faults, mut fault) = mpsc::channel(1);
    let report = move |e| faults.try_send(e).unwrap();
    let mut notices = Notices::new(codec(), commits.clone(), poster.clone(), report.clone());
    assert!(notices.step(&mut writer).await.unwrap());

    let first = commit(&mut writer, &mut release, Severity::Warning).await;
    notices.wait().await.unwrap();
    assert!(!notices.step(&mut writer).await.unwrap());
    let key = notice_id(STREAM, first);
    let reply = receive(key.clone()).await;
    let second = commit(&mut writer, &mut release, Severity::Info).await;
    assert!(!notices.step(&mut writer).await.unwrap());
    assert_eq!(pending(&mut writer).await, [first, second]);

    reply(503).await;
    assert_eq!(fault.recv().await, Some(PostError::Status(503)));
    assert_eq!(pending(&mut writer).await, [first, second]);
    let retry = receive(key.clone()).await;
    retry(200).await;
    notices.wait().await.unwrap();
    // Lose the successful result before the next writer step.
    drop(notices);
    writer.close().await.unwrap();

    let mut writer = open(&url, &schema).await;
    assert_eq!(pending(&mut writer).await, [first, second]);
    let mut notices = Notices::new(codec(), commits, poster, report);
    assert!(!notices.step(&mut writer).await.unwrap());
    let repeated = receive(key).await;
    repeated(200).await;
    notices.wait().await.unwrap();
    assert!(!notices.step(&mut writer).await.unwrap());
    assert_eq!(pending(&mut writer).await, [second]);
    // BelowMinimum must complete without waiting for another receiver response.
    notices.wait().await.unwrap();
    assert!(notices.step(&mut writer).await.unwrap());
    assert!(pending(&mut writer).await.is_empty());
    writer.close().await.unwrap();
    db.execute(format!("DROP SCHEMA {schema} CASCADE").as_str())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires JOURNAL_TEST_DATABASE_URL"]
async fn notice_delivery_contract() {
    let (send, mut requests) = mpsc::channel(1);
    timeout(
        LIMIT,
        contract(Custom(send), async |key| {
            let (actual, reply) = requests.recv().await.unwrap();
            assert_eq!(actual, key);
            async move |status| reply.send(status).unwrap()
        }),
    )
    .await
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = Notifier::new(&Settings {
        url: format!("http://{}/notices", listener.local_addr().unwrap()),
        timeout: 10_000,
        min_severity: MinSeverity::Warning,
        token_file: None,
    })
    .unwrap();
    timeout(
        LIMIT,
        contract(http, async |key| {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let body = format!(r#""id":"{key}""#);
            while !bytes.windows(body.len()).any(|part| part == body.as_bytes()) {
                assert!(bytes.len() < 4096);
                assert_ne!(socket.read_buf(&mut bytes).await.unwrap(), 0);
            }
            let header = format!("idempotency-key: {key}\r\n");
            assert!(
                bytes
                    .windows(header.len())
                    .any(|part| part.eq_ignore_ascii_case(header.as_bytes()))
            );
            async move |status| {
                let response =
                    format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }),
    )
    .await
    .unwrap();
}
