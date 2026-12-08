//! Reproduce committed history without a scheduler or any delivery ports.

use clock::{Clock, SimulatedClock, Timestamp};
use journal::{Manifest, ManifestId, RecordSeq, Snapshot, StreamId};
use node::{Durable, DurableTurn, Engines, Node, NodeData, RecordError, Recorder, SourceTag, received_input};

#[derive(Debug, thiserror::Error)]
pub enum ReplaySetupError {
    #[error("replay requires the original manifest, including strategy and build identity")]
    Manifest,
    #[error(transparent)]
    Record(#[from] RecordError),
}

/// What first differed from the recorded history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mismatch {
    Stream,
    Manifest,
    Position,
    Time,
    Input,
    Output,
    Footer,
    State,
    /// The regenerated turn cannot be represented in the journal.
    Record,
}

/// The first divergent record position, or the boundary for a footer/state comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("replay differs at {at:?}: {kind:?}")]
pub struct ReplayError {
    pub at: RecordSeq,
    pub kind: Mismatch,
}

/// Replays validated, decoded turns through the live node's step and recorder. It owns no
/// journal writer, delivery port or live clock. A mismatch stops it permanently; the failing
/// turn's candidate is discarded and the last matching committed state remains readable.
///
/// Construction reserves the output and snapshot storage. Replaying and comparing state do
/// not allocate when the supplied engines, command conversion and partition persistence do not.
/// Decode documents outside this driver with [`node::decode_turn`] and [`node::decode_snapshot`].
pub struct Replay<N: Durable, E> {
    node: Node<N>,
    engines: E,
    recorder: Recorder<N>,
    clock: SimulatedClock,
    stream: StreamId,
    manifest: ManifestId,
    state: NodeData<N>,
    stopped: Option<ReplayError>,
}

impl<N: Durable, E: Engines<N>> Replay<N, E> {
    /// Build `node` and `engines` from `expected`, using the original implementations. `recorded`
    /// is the journal's immutable manifest; all its fields must match, even if a different
    /// build would happen to produce the same outputs on this trace.
    ///
    /// Start with a genesis node or use [`Node::restore`] first with a validated snapshot at a
    /// committed boundary. Set `last_now` to that boundary's recorded input time (or the earliest
    /// allowed time at genesis). Feed only the committed suffix after the node's position.
    pub fn try_new<C: PartialEq, D: PartialEq, L: PartialEq, B: PartialEq, K: PartialEq>(
        node: Node<N>,
        engines: E,
        recorded: &Manifest<C, D, L, B, K>,
        expected: &Manifest<C, D, L, B, K>,
        source: SourceTag,
        last_now: Timestamp,
    ) -> Result<Self, ReplaySetupError> {
        if recorded != expected {
            return Err(ReplaySetupError::Manifest);
        }
        let stream = recorded.stream_id();
        let manifest = recorded.manifest_id();
        let recorder = Recorder::try_new(&node, stream, manifest, source)?;
        let state = node.empty_data();
        Ok(Self {
            node,
            engines,
            recorder,
            clock: SimulatedClock::new(last_now),
            stream,
            manifest,
            state,
            stopped: None,
        })
    }

    pub fn node(&self) -> &Node<N> {
        &self.node
    }

    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// Reproduce one recorded input, compare its full output records in order and its footer,
    /// then install only the matching candidate. Recorded outputs never become inputs, and
    /// due timers are not selected here: their recorded inputs go through the node's usual
    /// timer validation and consumption.
    pub fn turn(&mut self, stored: &DurableTurn<N::CommandData>) -> Result<(), ReplayError> {
        if let Some(error) = self.stopped {
            return Err(error);
        }
        let result = self.compare_turn(stored);
        if let Err(error) = result {
            self.stopped = Some(error);
        }
        result
    }

    fn compare_turn(&mut self, stored: &DurableTurn<N::CommandData>) -> Result<(), ReplayError> {
        let input = stored.input();
        let at = input.seq();
        let error = |kind| ReplayError { at, kind };
        if input.stream_id() != self.stream {
            return Err(error(Mismatch::Stream));
        }
        if stored.manifest_id() != self.manifest {
            return Err(error(Mismatch::Manifest));
        }
        let position = self.node.read(|state| state.get().views().kernel.get().position);
        if position.next().ok() != Some(at) {
            return Err(ReplayError {
                at: position.next().unwrap_or(position),
                kind: Mismatch::Position,
            });
        }
        // Check before stepping, but advance only after the candidate has matched.
        if input.now() < self.clock.now() {
            return Err(error(Mismatch::Time));
        }
        let received = received_input(input).map_err(|_| error(Mismatch::Input))?;
        let candidate = self.node.step(&received, &mut self.engines);
        let generated = self
            .recorder
            .record(&candidate)
            .map_err(|_| error(Mismatch::Record))?;
        let result = compare(&generated, stored);
        self.recorder.recycle(generated);
        result?;
        self.clock
            .advance_to(received.now)
            .map_err(|_| error(Mismatch::Time))?;
        candidate.commit();
        Ok(())
    }

    /// Compare the full logical state and boundary, including every engine partition and the
    /// ordered timer snapshot. A missing suffix therefore fails even if all supplied turns
    /// matched. Partition data must implement field equality, not pointer or memory equality.
    pub fn compare_state(&mut self, expected: &Snapshot<NodeData<N>>) -> Result<(), ReplayError>
    where
        NodeData<N>: PartialEq,
    {
        if let Some(error) = self.stopped {
            return Err(error);
        }
        let at = self.node.read(|state| state.get().views().kernel.get().position);
        let kind = if expected.stream_id() != self.stream {
            Some(Mismatch::Stream)
        } else if expected.manifest_id() != self.manifest {
            Some(Mismatch::Manifest)
        } else if expected.at() != at {
            Some(Mismatch::Position)
        } else {
            let same = self
                .node
                .snapshot(self.stream, self.manifest, &mut self.state)
                .is_ok_and(|actual| actual.state() == &expected.state());
            (!same).then_some(Mismatch::State)
        };
        if let Some(kind) = kind {
            let error = ReplayError { at, kind };
            self.stopped = Some(error);
            return Err(error);
        }
        Ok(())
    }

    /// Recover the last matching node and its engines. Starting live operation still requires
    /// the lifecycle recovery and reconciliation checks; replay does not grant delivery rights.
    pub fn into_parts(self) -> (Node<N>, E) {
        (self.node, self.engines)
    }
}

fn compare<C: PartialEq>(generated: &DurableTurn<C>, stored: &DurableTurn<C>) -> Result<(), ReplayError> {
    for (actual, expected) in generated.outputs().iter().zip(stored.outputs()) {
        if actual != expected {
            return Err(ReplayError {
                at: expected.seq(),
                kind: Mismatch::Output,
            });
        }
    }
    // The first unmatched record identifies both missing and extra outputs.
    if let Some(record) = generated
        .outputs()
        .get(stored.outputs().len())
        .or_else(|| stored.outputs().get(generated.outputs().len()))
    {
        return Err(ReplayError {
            at: record.seq(),
            kind: Mismatch::Output,
        });
    }
    if generated.footer() != stored.footer() {
        return Err(ReplayError {
            at: stored.footer().end,
            kind: Mismatch::Footer,
        });
    }
    Ok(())
}
