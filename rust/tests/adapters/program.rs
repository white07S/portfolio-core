//! The program around the node: what it does with committed turns, and the one loop that feeds
//! the runner, the broker bridge, the dispatcher and the query client.

use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use clock::{Clock, Timestamp};
use connector_client::{OrdersClient, QueryClient, QueryFault};
use facts_nats::{FactsInbound, NatsBroker};
use inbox::PoisonReason;
use journal::{Deliveries, Destination, Obligation, Progress, RecordSeq};
use journal_postgres::PostgresJournal;
use node::{
    CommandData, DispatchGuard, DurableTurn, Eligibility, Fact, Input, Notice, OutputData, Query, SourceTag,
    VenueFact, Views,
};
use node_runtime::{
    Arrivals, Bridge, Dispatched, Dispatcher, External, Release, Runner, Turned, VenueQueries,
};
use notify_http::{NoticeAt, Notifier, Posted};
use projections_postgres::AuditMonitor;
use tokio::sync::mpsc::Receiver;

use crate::composition::{AUDIT, Composed, Trading};

pub(crate) const COMMANDS: Destination = Destination(1);
pub(crate) const NOTICES: Destination = Destination(2);
/// The operator's own input, as the program takes it.
pub(crate) const OPERATOR_SOURCE: SourceTag = SourceTag::new(1);
/// The answers to the node's questions.
const QUERY_SOURCE: SourceTag = SourceTag::new(6);

/// A clock the run moves by hand, in milliseconds.
#[derive(Clone)]
pub(crate) struct Manual(pub(crate) Arc<AtomicI64>);

impl Clock for Manual {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.load(Ordering::SeqCst) * 1_000_000)
    }
}

/// Never holds a command back but for the runner's own stop latch.
pub(crate) struct Guard;

impl DispatchGuard<Trading> for Guard {
    fn check(&self, command: &CommandData, _: Views<'_, Trading>, _: Timestamp, latch: bool) -> Eligibility {
        if latch {
            Eligibility::NeedsDisposition {
                code: node::Code::IngressGap,
                command_id: *orders::Command::from(command.clone()).command_id(),
            }
        } else {
            Eligibility::Eligible
        }
    }
}

/// What the program keeps of committed turns: the questions to ask, the notices to post and
/// every output, for the assertions.
#[derive(Default)]
pub(crate) struct Committed {
    pub(crate) questions: VecDeque<Query>,
    pub(crate) notices: VecDeque<(RecordSeq, Notice)>,
    pub(crate) outputs: Vec<OutputData<CommandData>>,
    /// Whether a turn has taken a healthy reading of the audit log.
    pub(crate) audit_healthy: bool,
}

impl Release<CommandData> for Committed {
    fn destination(&self, output: &OutputData<CommandData>) -> Option<Destination> {
        matches!(output, OutputData::Notice(_)).then_some(NOTICES)
    }

    fn release(&mut self, turn: &DurableTurn<CommandData>) {
        if turn.input().source() == AUDIT
            && let Input::Venue(VenueFact::SessionStatus { connected: true, .. }) = &turn.input().payload().0
        {
            self.audit_healthy = true;
        }
        for record in turn.outputs() {
            match record.payload() {
                OutputData::Fact(Fact::VenueQuery(query)) => self.questions.push_back(*query),
                OutputData::Notice(notice) => self.notices.push_back((record.seq(), *notice)),
                OutputData::Command(_)
                | OutputData::Fact(_)
                | OutputData::StrategyRecord(_)
                | OutputData::HoldRequest(_) => {}
            }
            self.outputs.push(record.payload().clone());
        }
    }
}

/// Everything that is not a broker delivery: the operator, the query answers and the audit log.
pub(crate) struct Sources {
    pub(crate) operator: VecDeque<External>,
    pub(crate) queries: QueryClient,
    pub(crate) audit: AuditMonitor,
}

impl Arrivals for Sources {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        if let Some(input) = self.operator.pop_front() {
            return Poll::Ready(input);
        }
        if let Poll::Ready(answer) = self.queries.poll_answer(context) {
            let input = Input::Venue(answer.fact);
            return Poll::Ready(External::new(QUERY_SOURCE, None, input).unwrap());
        }
        self.audit.poll_input(context)
    }

    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

pub(crate) type Translate = Box<dyn FnMut(SourceTag, &contracts::Envelope) -> Result<Input, PoisonReason>>;
pub(crate) type Inbound = FactsInbound<NatsBroker, Translate>;
pub(crate) type Sending = Dispatcher<CommandData, Committed, OrdersClient, Guard>;
pub(crate) type Live = Runner<Trading, Composed, PostgresJournal, Manual, Sending>;

pub(crate) struct Program {
    pub(crate) runner: Live,
    pub(crate) bridge: Bridge<Inbound>,
    pub(crate) sources: Sources,
    pub(crate) faults: Receiver<QueryFault>,
    pub(crate) notifier: Notifier,
    pub(crate) clock: Manual,
}

pub(crate) fn max_deliveries() -> NonZeroU32 {
    NonZeroU32::new(5).unwrap()
}

pub(crate) fn capacity() -> NonZeroUsize {
    NonZeroUsize::new(8).unwrap()
}

impl Program {
    pub(crate) fn committed(&mut self) -> &mut Committed {
        self.runner.release_mut().inner_mut()
    }

    /// Runs turns, sends, questions and notices until nothing moves.
    async fn step(&mut self) {
        loop {
            let mut moved = false;
            let turned = self.runner.turn(&mut self.sources).await.unwrap();
            moved |= matches!(turned, Turned::Committed { .. });
            // A turn of the bridge that ran other queued work leaves its delivery queued: only
            // the bridge may run that turn, so ask it again.
            loop {
                match self.bridge.turn(&mut self.runner).await.unwrap() {
                    Turned::Committed { source_key: None, .. } => moved = true,
                    Turned::Committed { .. } | Turned::AlreadyRecorded { .. } => {
                        moved = true;
                        break;
                    }
                    Turned::Idle | Turned::ShutDown => break,
                }
            }
            let dispatched = self.runner.dispatch().await.unwrap();
            moved |= !matches!(dispatched, Dispatched::Idle | Dispatched::Blocked);
            while let Some(query) = self.committed().questions.pop_front() {
                self.sources.queries.ask(query);
            }
            self.post_notices().await;
            if !moved {
                return;
            }
        }
    }

    /// The delivery of notices: post each owed one, then settle it.
    async fn post_notices(&mut self) {
        while let Some((seq, notice)) = self.committed().notices.pop_front() {
            let at = NoticeAt {
                stream: crate::services::STREAM,
                seq,
            };
            assert_eq!(self.notifier.post(at, &notice).await.unwrap(), Posted::Delivered);
            let obligation = Obligation {
                seq,
                destination: NOTICES,
            };
            self.runner
                .journal_mut()
                .settle(obligation, Progress::Acknowledged)
                .await
                .unwrap();
        }
    }

    /// Steps until `done`, with a limit: every other part answers over a socket.
    pub(crate) async fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let wait = async {
            loop {
                self.step().await;
                assert_eq!(self.faults.try_recv().ok(), None);
                if done(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .unwrap_or_else(|_| panic!("not seen in time: {what}"));
    }
}
