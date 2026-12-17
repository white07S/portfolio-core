//! The durable form of the node's messages and state, made and read outside the turn.

use std::fmt::Debug;

use clock::Timestamp;
use journal::wire::timestamp;
use journal::{Codec, CodecError, ManifestId, Record, RecordKind, RecordSeq, Snapshot, StreamId, Turn};
use market_data::SourceTag;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use timers::{Entry, Generation, TimerFired, TimerId};

use crate::schedule::is_node_timer;
use crate::wire::{FactDef, HoldRequestDef, InputDef, NoticeDef};
use crate::{
    Candidate, Chain, Engine, Fact, HoldRequest, Input, Node, NodeState, Notice, Output, Partitions,
    ReceivedInput,
};

/// An engine's partition as plain data, for a snapshot.
pub trait Persist: cache::State {
    /// A strict serde type: closed names, required fields and validated values. Order its
    /// collections, so that equal states give equal bytes. It holds no proof or command that
    /// restoring could turn into permission to send.
    type Data: Serialize + DeserializeOwned;

    /// Empty data with room for the largest state of this partition.
    fn empty_data(&self) -> Self::Data;

    /// Replace `data` with this state. Within the room of [`Self::empty_data`] it must not
    /// allocate.
    fn save(&self, data: &mut Self::Data);

    /// Replace this state with `data`, checking every rule and capacity of the partition,
    /// without allocating. The node discards the state after a refusal.
    fn restore(&mut self, data: &Self::Data) -> Result<(), StateRefused>;
}

/// A partition refused its saved data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the saved data breaks a rule or capacity of the partition")]
pub struct StateRefused;

/// What a node needs to be journalled and snapshotted.
pub trait Durable:
    Chain
    + Partitions<
        Data: Persist,
        Strategy: Persist,
        Risk: Persist,
        Controls: Persist,
        Execution: Persist,
        Portfolio: Persist,
    >
{
    /// The record of a command, as plain data. Nothing turns it back into a command: replay
    /// makes commands again by running the engines, and compares their records.
    type CommandData: Serialize + DeserializeOwned + Clone + PartialEq + Debug;

    fn command_data(command: &Self::Command) -> Self::CommandData;
}

/// The payload of an input record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InputData(#[serde(with = "InputDef")] pub Input);

/// The payload of an output record.
#[expect(
    clippy::large_enum_variant,
    reason = "a fact is passed by value: boxing it would allocate in the turn"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputData<C> {
    Command(C),
    Fact(#[serde(with = "FactDef")] Fact),
    Notice(#[serde(with = "NoticeDef")] Notice),
    StrategyRecord(#[serde(with = "crate::wire::strategy_record")] crate::StrategyRecord),
    HoldRequest(#[serde(with = "HoldRequestDef")] HoldRequest),
}

impl<C> OutputData<C> {
    /// Copy an output into its journal form, using the chain's command conversion.
    pub fn from_output<'a, T>(output: &'a Output<T>, command_data: impl FnOnce(&'a T) -> C) -> Self {
        match output {
            Output::Command(command) => Self::Command(command_data(command)),
            Output::Fact(fact) => Self::Fact(*fact),
            Output::Notice(notice) => Self::Notice(*notice),
            Output::StrategyRecord(record) => Self::StrategyRecord(*record),
            Output::HoldRequest(request) => Self::HoldRequest(*request),
        }
    }
}

/// One turn of a node with command records `C`, as the journal stores it.
pub type DurableTurn<C> = Turn<InputData, OutputData<C>>;

/// A turn that could not be made into records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    #[error("the last turn was not given back")]
    NotRecycled,
    #[error("no room reserved for the output records")]
    Capacity,
    #[error(transparent)]
    Journal(#[from] journal::Invalid),
}

/// Turns candidates into journal turns, in storage reserved once.
#[derive(Debug)]
pub struct Recorder<N: Durable> {
    stream: StreamId,
    manifest: ManifestId,
    output_source: SourceTag,
    /// Absent while a recorded turn holds it.
    spare: Option<Vec<Record<OutputData<N::CommandData>>>>,
}

impl<N: Durable> Recorder<N> {
    /// Records for `node`'s turns in `stream` under `manifest`. Output records carry
    /// `output_source`.
    pub fn try_new(
        node: &Node<N>,
        stream: StreamId,
        manifest: ManifestId,
        output_source: SourceTag,
    ) -> Result<Self, RecordError> {
        let mut spare = Vec::new();
        spare
            .try_reserve_exact(node.output_room())
            .map_err(|_| RecordError::Capacity)?;
        Ok(Self {
            stream,
            manifest,
            output_source,
            spare: Some(spare),
        })
    }

    /// The journal turn of `candidate` and the input it was stepped with. It holds the
    /// recorder's storage: give it back with [`Self::recycle`] once it is stored. Does not
    /// allocate if [`Durable::command_data`] does not, and a refusal keeps the storage.
    pub fn record(
        &mut self,
        candidate: &Candidate<'_, N>,
    ) -> Result<DurableTurn<N::CommandData>, RecordError> {
        let received = candidate.received();
        let input = Record::input(
            self.stream,
            received.turn.seq(),
            received.now,
            received.source,
            received.source_key,
            InputData(received.input.clone()),
        )?;
        // With the last position known to fit, nothing below fails once the storage is taken.
        let count = candidate.outputs().len();
        input
            .seq()
            .checked_add(u64::try_from(count).map_err(|_| RecordError::Capacity)?)?;
        let spare = self.spare.as_ref().ok_or(RecordError::NotRecycled)?;
        if count > spare.capacity() {
            return Err(RecordError::Capacity);
        }
        let mut outputs = self.spare.take().ok_or(RecordError::NotRecycled)?;
        outputs.clear();
        for envelope in candidate.outputs() {
            let data = OutputData::from_output(envelope.output(), N::command_data);
            let index = u64::from(envelope.index());
            outputs.push(Record::output(&input, index, self.output_source, data)?);
        }
        Ok(Turn::new(self.manifest, input, outputs, candidate.disposition())?)
    }

    pub fn recycle(&mut self, turn: DurableTurn<N::CommandData>) {
        self.spare = Some(turn.into_outputs());
    }
}

/// Saved data that cannot be used. The node's state is unchanged.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("the document is not in the canonical form the codec writes")]
    NotCanonical,
    #[error("an output record is not an input")]
    NotAnInput,
    #[error("the snapshot belongs to another stream or manifest")]
    WrongStream,
    #[error("the saved timers break a rule of the node")]
    Timers,
    #[error("the {engine:?} partition refused its data")]
    Partition { engine: Engine },
}

/// The input to replay from a recorded input, with its recorded time and identity.
pub fn received_input(record: &Record<InputData>) -> Result<ReceivedInput, RestoreError> {
    if record.kind() != RecordKind::Input {
        return Err(RestoreError::NotAnInput);
    }
    Ok(ReceivedInput {
        turn: record.turn_id(),
        now: record.now(),
        source: record.source(),
        source_key: record.source_key(),
        input: record.payload().0.clone(),
    })
}

/// Decode a stored turn, accepting only the exact bytes the codec writes for it, so that no
/// other spelling or omitted field passes. `scratch` must hold a document of the same length.
pub fn decode_turn<C: Serialize + DeserializeOwned>(
    codec: Codec,
    bytes: &[u8],
    scratch: &mut [u8],
) -> Result<DurableTurn<C>, RestoreError> {
    let turn: DurableTurn<C> = codec.decode_turn(bytes)?;
    let len = codec.encode_turn(&turn, scratch)?;
    canonical(bytes, scratch, len)?;
    Ok(turn)
}

/// [`decode_turn`] for a stored snapshot.
pub fn decode_snapshot<S: Serialize + DeserializeOwned>(
    codec: Codec,
    bytes: &[u8],
    scratch: &mut [u8],
) -> Result<Snapshot<S>, RestoreError> {
    let snapshot: Snapshot<S> = codec.decode_snapshot(bytes)?;
    let len = codec.encode_snapshot(&snapshot, scratch)?;
    canonical(bytes, scratch, len)?;
    Ok(snapshot)
}

fn canonical(bytes: &[u8], scratch: &[u8], len: usize) -> Result<(), RestoreError> {
    if scratch.get(..len) == Some(bytes) {
        Ok(())
    } else {
        Err(RestoreError::NotCanonical)
    }
}

/// One timer, armed or suspended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimerData {
    pub timer_id: u64,
    pub generation: u64,
    #[serde(with = "timestamp")]
    pub scheduled_at: Timestamp,
    pub suspended: bool,
}

impl TimerData {
    fn entry(&self) -> Entry {
        Entry {
            timer: TimerFired {
                timer_id: TimerId::new(self.timer_id),
                generation: Generation::new(self.generation),
                scheduled_at: self.scheduled_at,
            },
            suspended: self.suspended,
        }
    }
}

/// The kernel's state. Its position is the snapshot's, and its calendars are the manifest's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelData {
    /// In firing order, suspended timers last.
    pub timers: Vec<TimerData>,
    pub last_generation: u64,
    pub timer_burst: u32,
    /// The time of the last turn the state includes.
    #[serde(with = "timestamp")]
    pub last_now: Timestamp,
}

/// The composed state of a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateData<D, S, R, C, E, P> {
    pub kernel: KernelData,
    pub data: D,
    pub strategy: S,
    pub risk: R,
    pub controls: C,
    pub execution: E,
    pub portfolio: P,
}

/// The composed state of the node `N`.
pub type NodeData<N> = StateData<
    <<N as Partitions>::Data as Persist>::Data,
    <<N as Partitions>::Strategy as Persist>::Data,
    <<N as Partitions>::Risk as Persist>::Data,
    <<N as Partitions>::Controls as Persist>::Data,
    <<N as Partitions>::Execution as Persist>::Data,
    <<N as Partitions>::Portfolio as Persist>::Data,
>;

impl<N: Durable> Node<N> {
    /// Room for this node's snapshots, to reserve once and pass to [`Self::snapshot`].
    #[must_use]
    pub fn empty_data(&self) -> NodeData<N> {
        self.read(|state| {
            let views = state.get().views();
            StateData {
                kernel: KernelData {
                    timers: Vec::with_capacity(views.kernel.get().timers.capacity()),
                    last_generation: 0,
                    timer_burst: 0,
                    last_now: Timestamp::from_unix_nanos(i64::MIN),
                },
                data: views.data.get().empty_data(),
                strategy: views.strategy.get().empty_data(),
                risk: views.risk.get().empty_data(),
                controls: views.controls.get().empty_data(),
                execution: views.execution.get().empty_data(),
                portfolio: views.portfolio.get().empty_data(),
            }
        })
    }

    /// The committed state as a snapshot at its committed position, written into `data`. There
    /// is none before the first committed turn.
    pub fn snapshot<'a>(
        &self,
        stream: StreamId,
        manifest: ManifestId,
        data: &'a mut NodeData<N>,
    ) -> Result<Snapshot<&'a NodeData<N>>, journal::Invalid> {
        let position = self.read(|state| save::<N>(state.get(), data));
        Snapshot::new(stream, manifest, position, data)
    }

    /// Replace the committed state with a snapshot of `stream` under `manifest`, all of it or,
    /// on a refusal, nothing. Use this node's configuration as the manifest records it, and
    /// check with the store that the position is a committed turn end.
    pub fn restore(
        &mut self,
        stream: StreamId,
        manifest: ManifestId,
        snapshot: &Snapshot<NodeData<N>>,
    ) -> Result<(), RestoreError> {
        if snapshot.stream_id() != stream || snapshot.manifest_id() != manifest {
            return Err(RestoreError::WrongStream);
        }
        self.banks.reset();
        let (at, data) = (snapshot.at(), snapshot.state());
        self.banks.with_working(|state| load::<N>(state, at, data))?;
        self.banks.commit();
        Ok(())
    }
}

fn save<N: Durable>(state: &NodeState<N>, data: &mut NodeData<N>) -> RecordSeq {
    let views = state.views();
    let kernel = views.kernel.get();
    let timers = &mut data.kernel.timers;
    timers.clear();
    timers.extend(kernel.timers.iter().map(|entry| TimerData {
        timer_id: entry.timer.timer_id.get(),
        generation: entry.timer.generation.get(),
        scheduled_at: entry.timer.scheduled_at,
        suspended: entry.suspended,
    }));
    timers.sort_unstable_by_key(TimerData::entry);
    data.kernel.last_generation = kernel.timers.last_generation();
    data.kernel.timer_burst = kernel.timer_burst;
    data.kernel.last_now = kernel.last_now;
    views.data.get().save(&mut data.data);
    views.strategy.get().save(&mut data.strategy);
    views.risk.get().save(&mut data.risk);
    views.controls.get().save(&mut data.controls);
    views.execution.get().save(&mut data.execution);
    views.portfolio.get().save(&mut data.portfolio);
    kernel.position
}

fn load<N: Durable>(state: &mut NodeState<N>, at: RecordSeq, data: &NodeData<N>) -> Result<(), RestoreError> {
    let refused = |engine| move |StateRefused| RestoreError::Partition { engine };
    {
        let mut kernel = state.kernel();
        let kernel = kernel.get_mut();
        let saved = &data.kernel;
        if !saved.timers.iter().all(|timer| {
            is_node_timer(
                TimerId::new(timer.timer_id),
                timer.scheduled_at,
                &kernel.calendars,
            )
        }) {
            return Err(RestoreError::Timers);
        }
        kernel
            .timers
            .restore(saved.timers.iter().map(TimerData::entry), saved.last_generation)
            .map_err(|_| RestoreError::Timers)?;
        kernel.timer_burst = saved.timer_burst;
        kernel.position = at;
        kernel.last_now = saved.last_now;
    }
    let mut own = state.data().0;
    own.get_mut().restore(&data.data).map_err(refused(Engine::Data))?;
    let mut own = state.strategy().0;
    own.get_mut()
        .restore(&data.strategy)
        .map_err(refused(Engine::Strategy))?;
    let mut own = state.risk().0;
    own.get_mut().restore(&data.risk).map_err(refused(Engine::Risk))?;
    let mut own = state.controls().0;
    own.get_mut()
        .restore(&data.controls)
        .map_err(refused(Engine::Controls))?;
    let mut own = state.execution().0;
    own.get_mut()
        .restore(&data.execution)
        .map_err(refused(Engine::Execution))?;
    let mut own = state.portfolio().0;
    own.get_mut()
        .restore(&data.portfolio)
        .map_err(refused(Engine::Portfolio))
}
