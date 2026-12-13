//! Replay the fixture in `tests/fixtures/replay` and fail when this library no longer gives
//! the same result under the same replay revision. Its README says what to do then.

use std::fs;
use std::path::PathBuf;

use journal::{Codec, RecordSeq};
use node::{
    CommandData, NodeData, OutputData, ProductionChain, Recorder, decode_snapshot, decode_turn,
    received_input,
};
use node_runtime::{Release, Replay};
use serde_json::json;
use tokio::sync::watch;

use super::chain::NoStrategy;
use super::{Config, tests::with_examples};
use crate::store::Committed;

/// The turns before this one are also covered by a snapshot taken after them.
const MIDDLE: usize = 4;

fn path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/replay")
        .join(name)
}

fn read(name: &str) -> String {
    fs::read_to_string(path(name)).unwrap().trim_end().into()
}

struct Run {
    manifest: String,
    turns: Vec<String>,
    /// The sequence and destination of every output owed a delivery.
    deliveries: Vec<(u64, u16)>,
    middle: String,
    state: String,
}

/// Step the fixture's inputs through this library, without comparing anything.
fn record(config: &Config, inputs: &[node::ReceivedInput]) -> Run {
    let codec = Codec::new(config.limits);
    let runtime = config.runtime().unwrap().0;
    let (mut node, mut engines) = config.compose::<NoStrategy>(vec![]).unwrap();
    let mut recorder = Recorder::try_new(&node, runtime.stream, runtime.manifest, runtime.source).unwrap();
    let release = Committed {
        queries: Vec::new(),
        adoption: None,
        wake: watch::Sender::new(RecordSeq::BEFORE_FIRST),
        status: watch::Sender::new(crate::Status::default()),
        publish_data: config.publication.is_some(),
        gaps: watch::Sender::new(None),
    };
    let mut bytes = vec![0; config.limits.turn_bytes()];
    let mut turns = Vec::new();
    let mut deliveries = Vec::new();
    let mut middle = String::new();
    for input in inputs {
        let candidate = node.step(input, &mut engines);
        let turn = recorder.record(&candidate).unwrap();
        let len = codec.encode_turn(&turn, &mut bytes).unwrap();
        turns.push(String::from_utf8(bytes[..len].to_vec()).unwrap());
        for output in turn.outputs() {
            // A data-only node has no commands, the other kind of delivery.
            assert!(!matches!(output.payload(), OutputData::Command(_)));
            if let Some(destination) = release.destination(output.payload()) {
                deliveries.push((output.seq().get(), destination.0));
            }
        }
        candidate.commit();
        recorder.recycle(turn);
        if turns.len() == MIDDLE {
            middle = snapshot(config, &node);
        }
    }
    let mut manifest = vec![0; config.limits.manifest_bytes()];
    let len = codec.encode_manifest(&config.manifest, &mut manifest).unwrap();
    manifest.truncate(len);
    Run {
        manifest: String::from_utf8(manifest).unwrap(),
        turns,
        deliveries,
        middle,
        state: snapshot(config, &node),
    }
}

fn snapshot(config: &Config, node: &node::Node<ProductionChain>) -> String {
    let runtime = config.runtime().unwrap().0;
    let mut data = node.empty_data();
    let snapshot = node
        .snapshot(runtime.stream, runtime.manifest, &mut data)
        .unwrap();
    let mut bytes = vec![0; config.limits.snapshot_bytes()];
    let len = Codec::new(config.limits)
        .encode_snapshot(&snapshot, &mut bytes)
        .unwrap();
    bytes.truncate(len);
    String::from_utf8(bytes).unwrap()
}

/// The recorded turns, decoded as a restore does: only the codec's exact bytes pass.
fn recorded(config: &Config) -> Vec<node::DurableTurn<CommandData>> {
    let codec = Codec::new(config.limits);
    read("turns.jsonl")
        .lines()
        .map(|line| decode_turn(codec, line.as_bytes(), &mut vec![0; line.len()]).unwrap())
        .collect()
}

/// Restore `from` a snapshot, or start at genesis, and replay the turns after it.
fn replay(config: &Config, from: Option<&str>, turns: &[node::DurableTurn<CommandData>]) {
    let codec = Codec::new(config.limits);
    let runtime = config.runtime().unwrap().0;
    let (mut node, engines) = config.compose::<NoStrategy>(vec![]).unwrap();
    let mut skipped = 0;
    if let Some(document) = from {
        let found = decode_snapshot::<NodeData<ProductionChain>>(
            codec,
            document.as_bytes(),
            &mut vec![0; document.len()],
        )
        .unwrap();
        node.restore(runtime.stream, runtime.manifest, &found).unwrap();
        skipped = MIDDLE;
    }
    let mut replay =
        Replay::try_new(node, engines, &config.manifest, &config.manifest, runtime.source).unwrap();
    for turn in &turns[skipped..] {
        replay.turn(turn).unwrap();
    }
    assert_eq!(snapshot(config, replay.node()), read("state.json"));
}

#[test]
fn the_same_revision_replays_the_fixture_exactly() {
    with_examples(|| {
        let config = Config::load(path("config.json")).unwrap();
        let turns = recorded(&config);
        let inputs: Vec<_> = turns.iter().map(|t| received_input(t.input()).unwrap()).collect();
        let run = record(&config, &inputs);
        if std::env::var_os("REPLAY_FIXTURE_WRITE").is_some() {
            let write = |name, text: String| fs::write(path(name), text + "\n").unwrap();
            write("manifest.json", run.manifest);
            write("turns.jsonl", run.turns.join("\n"));
            write("deliveries.json", serde_json::to_string(&run.deliveries).unwrap());
            write("snapshot.json", run.middle);
            write("state.json", run.state);
            return;
        }
        assert_eq!(run.manifest, read("manifest.json"), "see the fixture's README");
        replay(&config, None, &turns);
        replay(&config, Some(&read("snapshot.json")), &turns);
        // The records themselves, byte for byte, and what the store owes a delivery.
        assert_eq!(run.turns.join("\n"), read("turns.jsonl"));
        assert_eq!(
            serde_json::to_string(&run.deliveries).unwrap(),
            read("deliveries.json")
        );
        assert_eq!(run.middle, read("snapshot.json"));
    });
}

#[test]
fn the_document_cannot_set_the_replay_revision() {
    with_examples(|| {
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(path("config.json")).unwrap()).unwrap();
        document["node"]["replay_revision"] = json!(1);
        assert!(Config::from_document(&serde_json::to_vec(&document).unwrap()).is_err());
    });
}
