//! One pending turn: select, step, append, then install and release.

use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::pin::pin;
use std::task::Poll;

use clock::Clock;
use journal::{
    Append, Appended, Codec, Destination, Disposition, Frame, Journal, Limits, ManifestId, Obligation,
    RecordSeq, SourceKey, StoreError, StreamId, TurnId,
};
use node::{
    Durable, DurableTurn, Engines, Input, LifecycleInput, Node, OutputData, ReceivedInput, Recorder,
    Selection, SourceTag,
};

use crate::ingress::Ingress;
use crate::{Arrivals, SlotTaken};

/// Where committed turns go.
pub trait Release<C> {
    /// The destination that is owed `output`, stored with the turn as a delivery obligation.
    /// Give the same answer for the same output: a retried append must be identical.
    fn destination(&self, output: &OutputData<C>) -> Option<Destination>;

    /// A turn that is durably committed and installed. Called once for each, in journal order.
    /// What is owed stays in the journal until it is settled, so this cannot fail.
    fn release(&mut self, turn: &DurableTurn<C>);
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
    /// No journal positions are left for a whole turn.
    Exhausted,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// Nothing was committed or installed. The input is kept: the next call retries the same
    /// turn.
    #[error("the turn was not committed")]
    NotCommitted(#[source] StoreError),
    #[error("the runner stopped: {reason:?}")]
    Stopped {
        reason: Stop,
        /// The store's error, on the call that stopped the runner.
        #[source]
        cause: Option<StoreError>,
    },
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
    /// Room to compare a stored turn with the pending one.
    stored: Vec<u8>,
    encoded: Vec<u8>,
    stopped: Option<Stop>,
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
    /// `node` must hold the state at the journal's committed end, and this runner must be the
    /// stream's only writer.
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
        Ok(Self {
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

    /// Put a lifecycle input in its reserved slot. It goes before timers and external inputs,
    /// after a waiting gap.
    pub fn request(&mut self, input: LifecycleInput) -> Result<(), SlotTaken> {
        self.ingress.request(input)
    }

    /// Wait until something is queued. A due timer does not end this wait: when you wait, also
    /// wait for your next deadline. Dropping the future loses nothing.
    pub async fn wait(&mut self, arrivals: &mut impl Arrivals) {
        poll_fn(|context| {
            self.ingress.pull(arrivals, context);
            if self.ingress.is_empty() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }

    /// Run at most one turn.
    ///
    /// A waiting gap goes first, then a lifecycle input, then what [`Node::select`] picks at one
    /// reading of the clock. While the append is in flight, arrivals join the queue; no other
    /// turn runs and nothing is released.
    ///
    /// After a lost reply the journal is read: the same turn there is installed once; if there
    /// is none, the call fails with [`RunError::NotCommitted`]; anything else stops the runner.
    /// Dropping the future is safe: the next call appends the same turn again.
    pub async fn turn(&mut self, arrivals: &mut impl Arrivals) -> Result<Turned, RunError> {
        if let Some(reason) = self.stopped {
            return Err(RunError::Stopped { reason, cause: None });
        }
        poll_fn(|context| {
            self.ingress.pull(arrivals, context);
            Poll::Ready(())
        })
        .await;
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

        let appended = {
            let mut append = pin!(self.journal.append(Append {
                expected_end: position,
                turns: std::slice::from_ref(turn),
                obligations: &self.obligations,
            }));
            poll_fn(|context| {
                self.ingress.pull(arrivals, context);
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
        if let Some((source, input)) = self.ingress.take_reserved() {
            return Ok(received(source.unwrap_or(own), None, Input::Lifecycle(input)));
        }
        Ok(match self.node.select(now, self.ingress.has_external()) {
            Selection::Timer(fired) => received(own, None, Input::Timer(fired)),
            Selection::External => self
                .ingress
                .take_external()
                .and_then(|next| received(next.source, next.source_key, next.input)),
            Selection::Idle => None,
        })
    }
}
