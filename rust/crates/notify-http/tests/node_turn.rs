#![allow(clippy::unwrap_used, clippy::panic, reason = "a failed unwrap fails the test")]
#![allow(clippy::indexing_slicing, reason = "an index out of range fails the test")]
#![allow(clippy::arithmetic_side_effects, reason = "small test counters")]
#![allow(
    clippy::result_large_err,
    reason = "the trait returns a fixed-size turn error"
)]
//! A destination that never answers does not hold up the node's turns: a real runner commits
//! turns while a post is in flight, and the notice stays owed for a later attempt.

use std::cell::{Cell, RefCell};
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use cache::{Read, Write};
use clock::{Clock, Timestamp};
use ids::CommandId;
use journal::test_support::{PUBLISH, pending};
use journal::{
    BuildId, Capacity, Codec, Destination, Limits, Manifest, ManifestData, ManifestId, MemoryStore,
    RecordSeq, SourceKey, StreamId,
};
use node::*;
use node_runtime::*;
use notify_http::{NoticeAt, Notifier, PostError, Settings};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([2; 16]);
const FEED: SourceTag = SourceTag::new(7);
const OUTPUTS: usize = 4;

struct Count(u32);
impl cache::State for Count {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self(0))
    }
    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}
impl ControlsState for Count {
    fn apply_fault_hold(&mut self, code: Code, _: Timestamp) -> HoldChange {
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        None
    }
}
impl Persist for Count {
    type Data = u32;
    fn empty_data(&self) -> u32 {
        0
    }
    fn save(&self, data: &mut u32) {
        *data = self.0;
    }
    fn restore(&mut self, data: &u32) -> Result<(), StateRefused> {
        self.0 = *data;
        Ok(())
    }
}

struct Test;
impl Chain for Test {
    type Intent = ();
    type Passed = ();
    type Cleared = ();
    type Command = ();
    fn is_cancel((): &()) -> bool {
        false
    }
    fn command_id((): &()) -> CommandId {
        CommandId::new("command-1").unwrap()
    }
}
impl Partitions for Test {
    type Data = Count;
    type Strategy = Count;
    type Risk = Count;
    type Controls = Count;
    type Execution = Count;
    type Portfolio = Count;
}
impl Durable for Test {
    type CommandData = u32;
    fn command_data((): &()) -> u32 {
        0
    }
}

/// The data engine raises one notice for every input.
struct Noticing;
#[rustfmt::skip]
impl Engines<Test> for Noticing {
    fn data(&mut self, _: &ReceivedInput, _: Event<'_>, mut state: Write<'_, Count>, _: DataViews<'_, Test>,
        mut out: DataEmitter<'_, Test>) -> Result<(), TurnError> {
        state.get_mut().0 += 1;
        out.notice(Severity::Critical, Code::StaleData, Scope::Node, Correlation::default()).unwrap();
        Ok(())
    }
    fn controls(&mut self, _: &ReceivedInput, _: Event<'_>, _: Write<'_, Count>,
        _: ControlsViews<'_, Test>, _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn check(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: RiskViews<'_, Test>,
        _: RiskEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn clear(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn place(&mut self, _: &ReceivedInput, (): (), _: Write<'_, Count>, _: ExecutionViews<'_, Test>,
        _: ExecutionEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn apply_hold(&mut self, _: &ReceivedInput, _: HoldRequest, _: Write<'_, Count>,
        _: ControlsViews<'_, Test>, _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn preventative(&mut self, _: &ReceivedInput, _: Write<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<(), TurnError> {
        Ok(())
    }
    fn permit(&mut self, _: &ReceivedInput, (): &(), _: Read<'_, Count>, _: ControlsViews<'_, Test>,
        _: ControlsEmitter<'_, Test>) -> Result<Verdict, TurnError> {
        Ok(Verdict::Permit)
    }
}

struct Fixed(Rc<Cell<i64>>);
impl Clock for Fixed {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.get())
    }
}

type Owed = Rc<RefCell<Vec<(RecordSeq, Notice)>>>;

/// Owes every notice to the publication destination and keeps what was released for delivery.
struct Releases(Owed);
impl Release<u32> for Releases {
    fn destination(&self, output: &OutputData<u32>) -> Option<Destination> {
        matches!(output, OutputData::Notice(_)).then_some(PUBLISH)
    }
    fn release(&mut self, turn: &DurableTurn<u32>) {
        for record in turn.outputs() {
            if let OutputData::Notice(notice) = record.payload() {
                self.0.borrow_mut().push((record.seq(), *notice));
            }
        }
    }
}

#[derive(Default)]
struct Feed(Vec<External>);
impl Arrivals for Feed {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        self.0.pop().map_or(Poll::Pending, Poll::Ready)
    }
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

fn operator(id: &str) -> External {
    let input = Input::Operator(OperatorInput {
        command_id: CommandId::new(id).unwrap(),
        principal: PrincipalTag(1),
        expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
        command: OperatorCommand::Halt { scope: Scope::Node },
    });
    External::new(FEED, Some(SourceKey::new(id).unwrap()), input).unwrap()
}

fn runner(owed: &Owed) -> Runner<Test, Noticing, MemoryStore, Fixed, Releases> {
    let limits = Limits::new(OUTPUTS, 1024, 4096).unwrap();
    let id = BuildId::new("example").unwrap();
    let manifest: Manifest<u32, (), (), (), ()> = Manifest::new(
        STREAM,
        MANIFEST,
        ManifestData {
            configuration: 1,
            definitions: (),
            calendar: (),
            initial_balances: (),
            strategy_id: id,
            build_id: id,
            initial_counters: (),
        },
    );
    let capacity = Capacity {
        turns: 16,
        bytes: 64 * 1024,
        obligations: 64,
    };
    let store = MemoryStore::new(Codec::new(limits), &manifest, capacity).unwrap();
    let mut subscriptions = Subscriptions::new();
    for tag in [Tag::OperatorInput, Tag::LifecycleInput] {
        subscriptions.subscribe(tag, Engine::Data).unwrap();
    }
    let node = Node::try_new(NodeConfig {
        messages: 8,
        outputs: OUTPUTS,
        timer_burst_limit: None,
        timer_late_after: Duration::from_secs(1),
        subscriptions,
        state: StateConfig {
            timers: 2,
            calendars: [].into(),
            data: (),
            strategy: (),
            risk: (),
            controls: (),
            execution: (),
            portfolio: (),
        },
    })
    .unwrap();
    Runner::try_new(
        node,
        Noticing,
        store,
        Fixed(Rc::new(Cell::new(100))),
        Releases(Rc::clone(owed)),
        Config {
            stream: STREAM,
            manifest: MANIFEST,
            source: SourceTag::new(0),
            limits,
            ingress: NonZeroUsize::new(2).unwrap(),
        },
    )
    .unwrap()
}

/// A destination that accepts connections and never answers. Each connection is announced.
async fn silent() -> (String, mpsc::UnboundedReceiver<()>, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/notices", listener.local_addr().unwrap());
    let (announce, accepted) = mpsc::unbounded_channel();
    let mut task = JoinSet::new();
    task.spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
            let _ = announce.send(());
        }
    });
    (url, accepted, task)
}

fn settings(url: &str, timeout: u64) -> Settings {
    serde_json::from_value(serde_json::json!({ "url": url, "timeout": timeout })).unwrap()
}

/// Posts the oldest owed notice, as the delivery projection does, and never settles it here.
async fn post_oldest(notifier: &Notifier, owed: &Owed) -> Result<(), PostError> {
    let (position, notice) = loop {
        if let Some(first) = owed.borrow().first().cloned() {
            break first;
        }
        tokio::task::yield_now().await;
    };
    let at = NoticeAt {
        stream: STREAM,
        seq: position,
    };
    notifier.post(at, &notice).await.map(|_| ())
}

#[tokio::test]
async fn a_destination_that_never_answers_does_not_hold_up_the_next_turn() {
    let owed = Owed::default();
    let mut runner = runner(&owed);
    let (url, mut accepted, _server) = silent().await;
    // Far longer than the turns below are allowed to take.
    let notifier = Notifier::new(&settings(&url, 60_000)).unwrap();
    let mut feed = Feed::default();

    let turns = async {
        assert!(matches!(
            runner.turn(&mut feed).await,
            Ok(Turned::Committed { .. })
        ));
        // The first notice is now posted and waiting on a destination that never answers.
        accepted.recv().await.unwrap();

        feed.0.push(operator("halt-1"));
        let next = tokio::time::timeout(Duration::from_secs(2), runner.turn(&mut feed))
            .await
            .expect("the turn finished within its bound while the post was in flight");
        assert!(matches!(next, Ok(Turned::Committed { .. })));
    };
    tokio::select! {
        biased;
        () = turns => {}
        outcome = post_oldest(&notifier, &owed) => panic!("the silent destination answered: {outcome:?}"),
    }

    // Both turns' notices are owed and nothing was settled.
    let positions: Vec<_> = owed.borrow().iter().map(|(s, _)| *s).collect();
    assert_eq!(positions.len(), 2);
    assert_eq!(pending(runner.journal_mut(), PUBLISH).await, positions);

    // A later attempt under a short timeout fails the same way and settles nothing.
    let later = Notifier::new(&settings(&url, 100)).unwrap();
    assert_eq!(post_oldest(&later, &owed).await, Err(PostError::Timeout));
    assert_eq!(pending(runner.journal_mut(), PUBLISH).await, positions);
}
