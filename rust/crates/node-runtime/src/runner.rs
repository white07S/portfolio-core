//! One pending turn: select, step, append, then install and release.

use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};

use clock::{Clock, Timestamp};
use journal::{
    Append, Appended, Codec, Destination, Disposition, Frame, Journal, Limits, ManifestId, Obligation,
    RecordSeq, Snapshots, SourceKey, StoreError, StreamId, TurnId,
};
use node::{
    Durable, DurableTurn, Engines, Input, LifecycleInput, Node, NodeData, OutputData, ReceivedInput,
    Recorder, Selection, SourceTag, decode_turn,
};

use crate::ingress::Ingress;
use crate::{Arrivals, External, RequestError};

/// Where committed turns go.
pub trait Release<C> {
    /// The destination that is owed `output`, stored with the turn as a delivery obligation.
    /// Give the same answer for the same output: a retried append must be identical.
    fn destination(&self, output: &OutputData<C>) -> Option<Destination>;

    /// A turn that is durably committed and installed. Called once for each, in journal order.
    /// What is owed stays in the journal until it is settled, so this cannot fail.
    fn release(&mut self, turn: &DurableTurn<C>);

    /// Whether an input of your own waits for a turn, such as the result of a send. The live
    /// runner asks this to wake; return [`Poll::Pending`] after arranging for the waker.
    fn poll_report(&mut self, _context: &mut Context<'_>) -> Poll<()> {
        Poll::Pending
    }

    /// Hand over that input. It becomes the next turn, after a gap and a requested lifecycle
    /// input, and the next [`Release::release`] call is that turn's.
    fn take_report(&mut self) -> Option<Input> {
        None
    }
}

/// The start-up settings of a runner. There are no defaults.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub stream: StreamId,
    pub manifest: ManifestId,
    /// The source of output records and of timer and lifecycle inputs.
    pub source: SourceTag,
    /// The journal's limits. Their output capacity covers the node's ([`Node::output_room`]).
    pub limits: Limits,
    /// The most external inputs waiting for a turn.
    pub ingress: NonZeroUsize,
}

/// A runner that could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SetupError {
    #[error("the journal limits allow fewer outputs than a turn of the node can have")]
    Outputs,
    #[error("cannot reserve the runner's buffers")]
    Memory,
}

/// What one call of [`Runner::turn`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turned {
    /// Nothing is due and nothing is queued.
    Idle,
    /// The `Stop` turn is committed. This runner runs no more turns.
    ShutDown,
    /// The turn is durable, installed and released. Its delivery can now be acknowledged.
    Committed {
        turn: TurnId,
        end: RecordSeq,
        disposition: Disposition,
        source: SourceTag,
        source_key: Option<SourceKey>,
    },
    /// An earlier turn holds this delivery. Nothing was stored, installed or released:
    /// acknowledge the delivery with the original turn's result.
    AlreadyRecorded {
        original: TurnId,
        /// The original turn's last position.
        end: RecordSeq,
        source: SourceTag,
        source_key: Option<SourceKey>,
    },
}

/// Why a runner runs no more turns. Recover by restoring a node from the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Other contents or another end are at the turn's position.
    Diverged,
    /// The outcome of an append is unknown and the journal could not be read.
    Unreadable,
    /// A delivery identity was reused with another payload: reconcile with its source.
    ReceiptConflict,
    /// The store refused the turn in a way that repeating cannot mend.
    Refused,
    /// The turn could not be made into records.
    Record,
    /// The `Start` or `Stop` turn is committed as not applied: the node holds its fault halt,
    /// not the start-up or shutdown hold. Reconcile the fault before restoring.
    LifecycleNotApplied,
    /// No journal positions are left for a whole turn.
    Exhausted,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// Nothing was committed or installed. The input is kept: the next call retries the same
    /// turn.
    #[error("the turn was not committed")]
    NotCommitted(#[source] StoreError),
    /// The clock reads earlier than the last committed turn. Nothing is admitted until it has
    /// caught up: call again later.
    #[error("the clock is behind the last committed turn")]
    ClockBehind { now: Timestamp, last: Timestamp },
    #[error("the runner stopped: {reason:?}")]
    Stopped {
        reason: Stop,
        /// The store's error, on the call that stopped the runner.
        #[source]
        cause: Option<StoreError>,
    },
}

/// What [`Runner::shutdown`] got done after committing `Stop`.
#[derive(Debug)]
pub struct ShutdownReport {
    /// Whether your drain finished before the deadline. What it left stays in the journal.
    pub drained: bool,
    /// `None` if the deadline passed first. A failed snapshot loses no history.
    pub snapshot: Option<Result<(), StoreError>>,
}

/// Why [`Runner::shutdown`] did not commit `Stop`.
#[derive(Debug, thiserror::Error)]
pub enum ShutdownError {
    /// The deadline passed first. Restoring recovers this the same way as a crash.
    #[error("the shutdown deadline passed before Stop was committed")]
    Deadline,
    #[error(transparent)]
    Run(#[from] RunError),
}

/// Where the runner is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `Start` is not committed yet.
    Starting,
    Live,
    /// No more admission; `Stop` is not committed yet.
    Stopping,
    ShutDown,
}

/// Take from the adapters only what `phase` admits.
fn admit(ingress: &mut Ingress, phase: Phase, arrivals: &mut impl Arrivals, context: &mut Context<'_>) {
    match phase {
        // A gap only restricts, so it is heard before the start; inputs wait for it.
        Phase::Starting => ingress.pull_gap(arrivals, context),
        Phase::Live => {
            ingress.pull_gap(arrivals, context);
            ingress.pull_inputs(arrivals, context);
        }
        Phase::Stopping | Phase::ShutDown => {}
    }
}

/// `None` if `deadline` completes first. The work is then dropped.
async fn before<F: Future>(mut deadline: Pin<&mut impl Future<Output = ()>>, work: F) -> Option<F::Output> {
    let mut work = pin!(work);
    poll_fn(|context| {
        if deadline.as_mut().poll(context).is_ready() {
            return Poll::Ready(None);
        }
        work.as_mut().poll(context).map(Some)
    })
    .await
}

/// An empty source for shutdown and broker-only bridges.
pub(crate) struct NoArrivals;

impl Arrivals for NoArrivals {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        Poll::Pending
    }
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// Drives a node: one pending turn, committed to the journal before its state is installed and
/// its outputs are released. Nothing allocates after [`Runner::try_new`], if your engines,
/// clock, ports and [`Durable::command_data`] do not.
pub struct Runner<N: Durable, E, J, C, R> {
    node: Node<N>,
    engines: E,
    journal: J,
    clock: C,
    release: R,
    source: SourceTag,
    codec: Codec,
    ingress: Ingress,
    recorder: Recorder<N>,
    /// The selected input, until its turn is committed or found recorded.
    pending: Option<ReceivedInput>,
    /// The pending turn's records, kept here so that a dropped call does not lose their storage.
    staged: Option<DurableTurn<N::CommandData>>,
    obligations: Vec<Obligation>,
    /// Room to read a stored turn.
    stored: Vec<u8>,
    encoded: Vec<u8>,
    stopped: Option<Stop>,
    phase: Phase,
    /// Whether the last selection was a continuation, so that other work goes next.
    continued: bool,
    /// Whether the last continuation's turn was not applied and no turn has been applied since.
    /// The same turn on the same state would fail the same way, so none is admitted until then.
    held_back: bool,
    stream: StreamId,
    manifest: ManifestId,
    /// Room for a snapshot of the node.
    state: NodeData<N>,
}

fn zeroed(len: usize) -> Result<Vec<u8>, SetupError> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| SetupError::Memory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

fn stop(stopped: &mut Option<Stop>, reason: Stop, cause: Option<StoreError>) -> RunError {
    *stopped = Some(reason);
    RunError::Stopped { reason, cause }
}

impl<N, E, J, C, R> Runner<N, E, J, C, R>
where
    N: Durable<CommandData: Sync>,
    E: Engines<N>,
    J: Journal,
    C: Clock,
    R: Release<N::CommandData>,
{
    /// `node` must hold the state at the journal's committed end, as [`crate::restore`] leaves
    /// it, and this runner must be the stream's only writer.
    ///
    /// The first turn is always [`LifecycleInput::Start`], which halts the node whatever its
    /// history. No external input is taken before it is committed. If it is committed as not
    /// applied, the runner stops with [`Stop::LifecycleNotApplied`].
    pub fn try_new(
        node: Node<N>,
        engines: E,
        journal: J,
        clock: C,
        release: R,
        config: Config,
    ) -> Result<Self, SetupError> {
        let room = node.output_room();
        if config.limits.max_outputs() < room {
            return Err(SetupError::Outputs);
        }
        let recorder = Recorder::try_new(&node, config.stream, config.manifest, config.source)
            .map_err(|_| SetupError::Memory)?;
        let mut obligations = Vec::new();
        obligations
            .try_reserve_exact(room)
            .map_err(|_| SetupError::Memory)?;
        let state = node.empty_data();
        Ok(Self {
            state,
            phase: Phase::Starting,
            continued: false,
            held_back: false,
            stream: config.stream,
            manifest: config.manifest,
            node,
            engines,
            journal,
            clock,
            release,
            source: config.source,
            codec: Codec::new(config.limits),
            ingress: Ingress::try_new(config.ingress).ok_or(SetupError::Memory)?,
            recorder,
            pending: None,
            staged: None,
            obligations,
            stored: zeroed(config.limits.turn_bytes())?,
            encoded: zeroed(config.limits.turn_bytes())?,
            stopped: None,
        })
    }

    /// The node, to read its committed state.
    #[must_use]
    pub fn node(&self) -> &Node<N> {
        &self.node
    }

    /// Give the journal back, to read what was committed or to restore from it. The runner is
    /// gone; what it had not committed is dropped.
    #[must_use]
    pub fn into_journal(self) -> J {
        self.journal
    }

    /// The journal, for its snapshot and delivery operations. Do not append through this.
    pub fn journal_mut(&mut self) -> &mut J {
        &mut self.journal
    }

    pub fn release_mut(&mut self) -> &mut R {
        &mut self.release
    }

    /// Why the runner stopped, if it did.
    #[must_use]
    pub fn stopped(&self) -> Option<Stop> {
        self.stopped
    }

    /// Whether nothing that adds exposure may be sent now: before `Start` is committed, from
    /// the report of a gap until its [`LifecycleInput::IngressGap`] turn is committed, while a
    /// turn is unresolved, once the runner is stopping or stopped, and from the time a source has
    /// ended for good ([`Arrivals::source_ended`]), whatever holds are released: build a new
    /// runner with a new source. It only restricts: `false` authorises nothing.
    #[must_use]
    pub fn sending_blocked(&self) -> bool {
        // A gap that is selected is the pending turn.
        self.phase != Phase::Live
            || self.stopped.is_some()
            || self.pending.is_some()
            || self.ingress.has_gap()
            || self.ingress.source_ended()
    }

    /// The command of the committed `record`, read from the journal from `after`, a turn end
    /// before it. `after` moves up to the end of the last turn passed, so that records asked
    /// for in ascending order are each searched from there. Decoding allocates.
    pub(crate) async fn committed_command(
        &mut self,
        after: &mut RecordSeq,
        record: RecordSeq,
    ) -> Result<N::CommandData, StoreError> {
        loop {
            let mut frames = [Frame::default()];
            let page = self.journal.read(*after, &mut self.stored, &mut frames).await?;
            let [frame] = frames;
            let document = self.stored.get(..frame.len).filter(|_| page.turns == 1);
            let turn = document
                .and_then(|document| {
                    decode_turn::<N::CommandData>(self.codec, document, &mut self.encoded).ok()
                })
                .ok_or(StoreError::Corrupt)?;
            if turn.footer().end < record {
                *after = turn.footer().end;
                continue;
            }
            let found = turn.outputs().iter().find(|output| output.seq() == record);
            return match found.map(|output| output.payload()) {
                Some(OutputData::Command(command)) => Ok(command.clone()),
                _ => Err(StoreError::Corrupt),
            };
        }
    }

    /// What the dispatch step needs, if the node may send now: live, with no turn unresolved.
    pub(crate) fn send_parts(&mut self) -> Option<(&Node<N>, &mut R, Timestamp, bool)> {
        if self.phase != Phase::Live || self.stopped.is_some() || self.pending.is_some() {
            return None;
        }
        let now = self.clock.now();
        let last = self.node.read(|state| state.get().views().kernel.get().last_now);
        let latch = self.sending_blocked();
        (now >= last).then_some((&self.node, &mut self.release, now, latch))
    }

    /// Whether a requested lifecycle input has not been selected for a turn yet.
    pub(crate) fn has_request(&self) -> bool {
        self.ingress.has_request()
    }

    /// Whether the next turn may take an external input.
    pub(crate) fn admits(&self) -> bool {
        self.phase == Phase::Live && self.stopped.is_none()
    }

    /// Identify the input whose append failed, so the bridge parks only its own conflicts.
    pub(crate) fn pending_receipt(&self) -> Option<(SourceTag, SourceKey)> {
        let input = self.pending.as_ref()?;
        Some((input.source, input.source_key?))
    }

    /// Stop because a delivery holds other bytes than its receipt.
    pub(crate) fn stop_on_receipt_conflict(&mut self) {
        self.stopped = Some(Stop::ReceiptConflict);
    }

    /// Put an input fault, a delivery check, a delivery failure or a report continuation in the
    /// reserved slot. It goes before timers and external
    /// inputs, after a waiting gap.
    pub fn request(&mut self, input: LifecycleInput) -> Result<(), RequestError> {
        self.ingress.request(input)
    }

    /// Wait until something is queued. A due timer does not end this wait: when you wait, also
    /// wait for your next deadline. Dropping the future loses nothing.
    pub async fn wait(&mut self, arrivals: &mut impl Arrivals) {
        poll_fn(|context| self.poll_wait(arrivals, context)).await;
    }

    pub(crate) fn poll_wait(&mut self, arrivals: &mut impl Arrivals, context: &mut Context<'_>) -> Poll<()> {
        if self.stopped.is_some() {
            return Poll::Ready(());
        }
        admit(&mut self.ingress, self.phase, arrivals, context);
        let report = self.phase == Phase::Live && self.release.poll_report(context).is_ready();
        let idle = !report && self.ingress.is_empty();
        if idle && self.phase == Phase::Live && self.waiting_work().is_none() {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }

    /// The engines' waiting work, unless it is held back after a failed turn.
    fn waiting_work(&self) -> Option<LifecycleInput> {
        if self.held_back {
            return None;
        }
        self.node.continuation(&self.engines)
    }

    /// Run at most one turn.
    ///
    /// `Start` goes before everything. After it a waiting gap goes first, then a lifecycle input,
    /// then what [`Node::select`] picks at one reading of the clock. Work the engines have waiting
    /// ([`Node::continuation`]), such as the next cancels of a kill's sweep, is admitted by itself,
    /// taking turns with the rest. After such a turn that was not applied, none is admitted until
    /// another turn has been applied. While the append is in flight, arrivals join the queue; no
    /// other turn runs and nothing is released.
    ///
    /// After a lost reply the journal is read: the same turn there is installed once; if there
    /// is none, the call fails with [`RunError::NotCommitted`]; anything else stops the runner.
    /// Dropping the future is safe: the next call appends the same turn again.
    pub async fn turn(&mut self, arrivals: &mut impl Arrivals) -> Result<Turned, RunError> {
        if let Some(reason) = self.stopped {
            return Err(RunError::Stopped { reason, cause: None });
        }
        poll_fn(|context| {
            admit(&mut self.ingress, self.phase, arrivals, context);
            if self.phase == Phase::Live {
                // Collect it for the selection; whether there is one does not matter here.
                let _ = self.release.poll_report(context);
            }
            Poll::Ready(())
        })
        .await;
        self.run(Some(arrivals)).await
    }

    /// Shut down before `deadline`, a timer of your runtime.
    ///
    /// No further input is admitted: what is queued was never acknowledged, so its source
    /// delivers it again. The pending turn is finished, a waiting gap is recorded, and `Stop`
    /// halts the node. Then `drain` gets the journal to deliver what is owed, and with the time
    /// left a snapshot is stored. No hold is cleared.
    ///
    /// On [`RunError::NotCommitted`] or [`RunError::ClockBehind`], back off and call again with
    /// the same deadline. A `Stop` committed as not applied fails with
    /// [`Stop::LifecycleNotApplied`]: nothing is drained or stored, and what is owed stays in the
    /// journal.
    pub async fn shutdown<D>(
        &mut self,
        deadline: D,
        drain: impl AsyncFnOnce(&mut J),
    ) -> Result<ShutdownReport, ShutdownError>
    where
        D: Future<Output = ()>,
        J: Snapshots,
        NodeData<N>: Sync,
    {
        let mut deadline = pin!(deadline);
        if self.phase != Phase::ShutDown {
            self.phase = Phase::Stopping;
        }
        before(deadline.as_mut(), async {
            while self.phase != Phase::ShutDown {
                self.run(None::<&mut NoArrivals>).await?;
            }
            Ok::<_, RunError>(())
        })
        .await
        .ok_or(ShutdownError::Deadline)??;
        let drained = before(deadline.as_mut(), drain(&mut self.journal))
            .await
            .is_some();
        // A completed deadline must not be polled again.
        let snapshot = if drained {
            before(deadline, self.store_snapshot()).await
        } else {
            None
        };
        Ok(ShutdownReport { drained, snapshot })
    }

    /// Store a snapshot of the committed state, at any time between turns. Before the first
    /// committed turn there is nothing to store. The runner goes on after a failure.
    pub async fn store_snapshot(&mut self) -> Result<(), StoreError>
    where
        J: Snapshots,
        NodeData<N>: Sync,
    {
        let Ok(snapshot) = self.node.snapshot(self.stream, self.manifest, &mut self.state) else {
            return Ok(());
        };
        self.journal.store_snapshot(&snapshot).await
    }

    /// One turn. Without `arrivals` nothing is admitted.
    async fn run(&mut self, mut arrivals: Option<&mut impl Arrivals>) -> Result<Turned, RunError> {
        if let Some(reason) = self.stopped {
            return Err(RunError::Stopped { reason, cause: None });
        }
        if self.phase == Phase::ShutDown {
            return Ok(Turned::ShutDown);
        }
        let position = self.node.read(|state| state.get().views().kernel.get().position);
        if self.pending.is_none() {
            self.pending = self.select(position)?;
        }
        let Some(received) = &self.pending else {
            return Ok(Turned::Idle);
        };
        let (source, source_key) = (received.source, received.source_key);

        if let Some(turn) = self.staged.take() {
            self.recorder.recycle(turn);
        }
        // A retry steps the same input on the same committed state, to the same turn.
        let candidate = self.node.step(received, &mut self.engines);
        let turn = match self.recorder.record(&candidate) {
            Ok(turn) => self.staged.insert(turn),
            Err(_) => return Err(stop(&mut self.stopped, Stop::Record, None)),
        };
        self.obligations.clear();
        self.obligations
            .extend(turn.outputs().iter().filter_map(|record| {
                let destination = self.release.destination(record.payload())?;
                Some(Obligation {
                    seq: record.seq(),
                    destination,
                })
            }));

        let phase = self.phase;
        let appended = {
            let mut append = pin!(self.journal.append(Append {
                expected_end: position,
                turns: std::slice::from_ref(turn),
                obligations: &self.obligations,
            }));
            poll_fn(|context| {
                if let Some(arrivals) = arrivals.as_deref_mut() {
                    admit(&mut self.ingress, phase, arrivals, context);
                }
                append.as_mut().poll(context)
            })
            .await
        };
        match appended {
            Ok(Appended::Committed { .. } | Appended::Retried { .. }) => {}
            Ok(Appended::AlreadyRecorded { original, end, .. }) => {
                self.pending = None;
                return Ok(Turned::AlreadyRecorded {
                    original,
                    end,
                    source,
                    source_key,
                });
            }
            Err(error @ (StoreError::Unavailable | StoreError::CapacityReached)) => {
                return Err(RunError::NotCommitted(error));
            }
            Err(StoreError::UnknownOutcome) => {
                let mut frames = [Frame::default()];
                let page = match self.journal.read(position, &mut self.stored, &mut frames).await {
                    Ok(page) => page,
                    // A longer document than any this runner writes is not its turn.
                    Err(error @ StoreError::BufferTooSmall { .. }) => {
                        return Err(stop(&mut self.stopped, Stop::Diverged, Some(error)));
                    }
                    Err(error) => {
                        return Err(stop(&mut self.stopped, Stop::Unreadable, Some(error)));
                    }
                };
                if page.turns == 0 && page.committed_end == position {
                    return Err(RunError::NotCommitted(StoreError::UnknownOutcome));
                }
                let [frame] = frames;
                let same = page.turns == 1
                    && page.committed_end == turn.footer().end
                    && self
                        .codec
                        .encode_turn(turn, &mut self.encoded)
                        .is_ok_and(|len| self.encoded.get(..len) == self.stored.get(..frame.len));
                if !same {
                    return Err(stop(&mut self.stopped, Stop::Diverged, None));
                }
            }
            Err(error) => {
                let reason = match error {
                    StoreError::PositionConflict { .. } => Stop::Diverged,
                    StoreError::ReceiptConflict { .. } => Stop::ReceiptConflict,
                    StoreError::Corrupt
                    | StoreError::Unavailable
                    | StoreError::UnknownOutcome
                    | StoreError::InvalidBatch
                    | StoreError::InvalidObligations
                    | StoreError::WrongStream
                    | StoreError::NotATurnEnd
                    | StoreError::SnapshotConflict
                    | StoreError::UnknownObligation
                    | StoreError::InvalidSuppression
                    | StoreError::ProgressConflict
                    | StoreError::CapacityReached
                    | StoreError::BufferTooSmall { .. }
                    | StoreError::Codec(_) => Stop::Refused,
                };
                return Err(stop(&mut self.stopped, reason, Some(error)));
            }
        }

        let committed = Turned::Committed {
            turn: candidate.turn(),
            end: turn.footer().end,
            disposition: candidate.disposition(),
            source,
            source_key,
        };
        let applied = candidate.disposition() == Disposition::Applied;
        if applied {
            self.held_back = false;
        } else if matches!(
            candidate.received().input,
            Input::Lifecycle(LifecycleInput::SweepContinue | LifecycleInput::ReportContinue { .. })
        ) {
            self.held_back = true;
        }
        match candidate.received().input {
            // Its own hold was rolled back, so the runner is neither started nor shut down.
            Input::Lifecycle(LifecycleInput::Start | LifecycleInput::Stop) if !applied => {
                self.stopped = Some(Stop::LifecycleNotApplied);
            }
            Input::Lifecycle(LifecycleInput::Start) if self.phase == Phase::Starting => {
                self.phase = Phase::Live;
            }
            Input::Lifecycle(LifecycleInput::Stop) => self.phase = Phase::ShutDown,
            Input::Market(_)
            | Input::Venue(_)
            | Input::Timer(_)
            | Input::Operator(_)
            | Input::Approval(_)
            | Input::Accounting(_)
            | Input::Lifecycle(_) => {}
        }
        candidate.commit();
        self.release.release(turn);
        self.pending = None;
        Ok(committed)
    }

    /// The input of the turn after `position`, stamped with one reading of the clock.
    fn select(&mut self, position: RecordSeq) -> Result<Option<ReceivedInput>, RunError> {
        // The input and the most outputs it can have, a failed turn's included.
        let records = u64::try_from(self.node.output_room())
            .ok()
            .and_then(|outputs| outputs.checked_add(1));
        let turn = records
            .and_then(|records| position.checked_add(records).ok())
            .and_then(|_| position.next().ok())
            .and_then(|seq| TurnId::new(seq).ok());
        let Some(turn) = turn else {
            return Err(stop(&mut self.stopped, Stop::Exhausted, None));
        };
        let now = self.clock.now();
        let last = self.node.read(|state| state.get().views().kernel.get().last_now);
        if now < last {
            return Err(RunError::ClockBehind { now, last });
        }
        let own = self.source;
        let received = |source, source_key, input| {
            Some(ReceivedInput {
                turn,
                now,
                source,
                source_key,
                input,
            })
        };
        if self.phase == Phase::Starting {
            return Ok(received(own, None, Input::Lifecycle(LifecycleInput::Start)));
        }
        if self.phase == Phase::Stopping {
            // A waiting gap is still recorded; other reserved work waits for the next start.
            let (source, input) = match self.ingress.take_gap() {
                Some(source) => (source, LifecycleInput::IngressGap { source }),
                None => (own, LifecycleInput::Stop),
            };
            return Ok(received(source, None, Input::Lifecycle(input)));
        }
        if let Some((source, input)) = self.ingress.take_reserved() {
            return Ok(received(source.unwrap_or(own), None, Input::Lifecycle(input)));
        }
        if let Some(input) = self.release.take_report() {
            return Ok(received(own, None, input));
        }
        // Work the committed state has waiting, such as a kill's sweep. It takes turns with
        // timers and external inputs, so that one that keeps failing does not starve them.
        let continuation = self.waiting_work();
        if !self.continued
            && let Some(input) = continuation
        {
            self.continued = true;
            return Ok(received(own, None, Input::Lifecycle(input)));
        }
        self.continued = false;
        let selected = match self.node.select(now, self.ingress.has_external()) {
            Selection::Timer(fired) => received(own, None, Input::Timer(fired)),
            Selection::External => self
                .ingress
                .take_external()
                .and_then(|next| received(next.source, next.source_key, next.input)),
            Selection::Idle => None,
        };
        Ok(selected.or_else(|| {
            let input = Input::Lifecycle(continuation?);
            self.continued = true;
            received(own, None, input)
        }))
    }
}
