//! Compose the journal identity and the six partitions from one validated document.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use ids::StrategyTag;
use journal::{BuildId, Codec, CodecError, Limits, ManifestData, ManifestId, StreamId};
use node::{Node, NodeConfig, Production, ProductionChain, SourceTag, StateConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strategy_engine::{Context, Emitter, Output, Strategy, StrategyFault};

use super::{Config, Document, Invalid, Orders, Result};

/// The replay rules of this library, written into each stream's manifest at first open.
///
/// Raise it whenever the same manifest and input can change state, output bytes, order,
/// disposition or delivery selection, or an old snapshot would no longer mean the same.
/// The replay fixture in `tests/fixtures/replay` checks this.
pub(crate) const REPLAY_REVISION: u32 = 4;

pub(crate) type Manifest =
    journal::Manifest<Configuration, Vec<Value>, Vec<Value>, Vec<OpeningBalance>, Vec<Cursor>>;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Profile {
    DataOnly,
    Full,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Configuration {
    replay_revision: u32,
    profile: Profile,
    orders: Orders,
    runtime_source: u16,
    audit_source: u16,
    query_source: Option<u16>,
    session_peer_uid: Option<u32>,
    messages: NonZeroU32,
    outputs: NonZeroU32,
    timers: NonZeroU32,
    timer_burst_limit: NonZeroU32,
    timer_late_after: NonZeroU64,
    ingress: NonZeroU32,
    dispatch: NonZeroU32,
    // The engine and adapter settings types are deserialize-only. Preserve their
    // validated sections, including the presence and destination of publication.
    sections: BTreeMap<String, Value>,
    /// The digest of the adoptions read at load. Left out without `adoptions`, so that such a
    /// manifest keeps its bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adoptions_sha256: Option<[u8; 32]>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpeningBalance {
    venue: ids::VenueId,
    account: ids::AccountId,
    currency: String,
    scale: u32,
    amount: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    source: u16,
    instrument: ids::InstrumentId,
    generation: u32,
    sequence: u64,
}

impl Document {
    pub(super) fn manifest(
        &self,
        bytes: &[u8],
        build_id: BuildId,
        limits: Limits,
        adoptions_sha256: Option<[u8; 32]>,
    ) -> Result<Manifest> {
        // Only after strict decoding and duplicate detection. No resolved credentials
        // enter this representation, and database references are local to the process.
        #[derive(Deserialize)]
        struct Definitions {
            instruments: Vec<Value>,
            calendars: Vec<Value>,
        }
        let mut sections: BTreeMap<String, Value> =
            serde_json::from_slice(bytes).map_err(|_| Invalid("document"))?;
        // An explicitly empty list has the same stream identity as the original default.
        if self
            .orders_client
            .as_ref()
            .is_some_and(|client| client.left_out.is_empty())
            && let Some(client) = sections.get_mut("orders_client").and_then(Value::as_object_mut)
        {
            client.remove("left_out");
        }
        let node: Definitions = serde_json::from_value(sections.remove("node").ok_or(Invalid("node"))?)
            .map_err(|_| Invalid("node.instruments/calendars"))?;
        let n = &self.node;
        let empty = self.strategy.registrations.is_empty();
        let configuration = Configuration {
            replay_revision: REPLAY_REVISION,
            profile: if empty { Profile::DataOnly } else { Profile::Full },
            orders: n.orders,
            runtime_source: n.runtime_source,
            audit_source: n.audit_source,
            query_source: n.query_source,
            session_peer_uid: n.session_peer_uid,
            messages: n.messages,
            outputs: n.outputs,
            timers: n.timers,
            timer_burst_limit: n.timer_burst_limit,
            timer_late_after: n.timer_late_after,
            ingress: n.ingress,
            dispatch: n.dispatch,
            sections,
            adoptions_sha256,
        };
        let initial_balances = self
            .portfolio
            .books
            .iter()
            .flat_map(|book| {
                book.opening_cash.iter().map(|cash| OpeningBalance {
                    venue: book.venue,
                    account: book.account,
                    currency: cash.currency.clone(),
                    scale: cash.scale,
                    amount: cash.amount.clone(),
                })
            })
            .collect();
        let initial_counters = self
            .data
            .streams
            .iter()
            .map(|s| Cursor {
                source: s.source,
                instrument: s.instrument,
                generation: s.generation,
                sequence: s.baseline_sequence,
            })
            .collect();
        // Strategies are linked into this build. The strategy section identifies
        // each implementation, version, state schema and parameter set separately.
        let strategy_id = if empty {
            BuildId::new("none").map_err(|_| Invalid("strategy"))?
        } else {
            build_id
        };
        let manifest = Manifest::new(
            StreamId::new(n.stream),
            ManifestId::new(n.manifest),
            ManifestData {
                configuration,
                definitions: node.instruments,
                calendar: node.calendars,
                initial_balances,
                initial_counters,
                strategy_id,
                build_id,
            },
        );
        // The codec checks the complete encoded limit before reporting buffer size.
        // Measure without allocating an arbitrarily large configured buffer.
        match Codec::new(limits).encode_manifest(&manifest, &mut []) {
            Err(CodecError::BufferTooSmall { .. }) | Ok(_) => Ok(manifest),
            Err(_) => Err(Invalid("node.manifest_bytes")),
        }
    }
}

/// One caller-supplied strategy and the identity of the code that implements it.
pub struct Implementation<S> {
    pub tag: u16,
    pub implementation: String,
    pub version: u32,
    pub state_schema_version: u32,
    pub strategy: S,
}

/// No value of this type can be linked into the data-only chain.
pub enum NoStrategy {}

impl Strategy for NoStrategy {
    fn on_event<O: Output>(
        &self,
        _: &Context<'_>,
        _: &mut [u8],
        _: &mut Emitter<'_, O>,
    ) -> std::result::Result<(), StrategyFault> {
        match *self {}
    }
}

impl Config {
    /// Whether `implementations` are those of the registrations, one each in their order.
    pub(crate) fn check_implementations<S>(&self, implementations: &[Implementation<S>]) -> Result<()> {
        let registrations = self.registrations();
        let matches = registrations.len() == implementations.len()
            && registrations.iter().zip(implementations).all(|(r, supplied)| {
                r.tag == supplied.tag
                    && r.implementation == supplied.implementation
                    && r.version == supplied.version
                    && r.state_schema_version == supplied.state_schema_version
            });
        if matches {
            Ok(())
        } else {
            Err(Invalid("strategy.registrations"))
        }
    }

    fn bind<S>(&self, implementations: Vec<Implementation<S>>) -> Result<Vec<(StrategyTag, S)>> {
        self.check_implementations(&implementations)?;
        Ok(implementations
            .into_iter()
            .map(|supplied| (StrategyTag(supplied.tag), supplied.strategy))
            .collect())
    }

    pub(crate) fn compose<S: Strategy>(
        &self,
        implementations: Vec<Implementation<S>>,
    ) -> Result<(Node<ProductionChain>, Production<S>)> {
        let strategies = self.bind(implementations)?;
        let d = &self.document;
        let n = &self.manifest.data().configuration;
        let (controls, emitters) = self.controls.clone().issue_emitters();
        let state = StateConfig {
            timers: n.timers.get() as usize,
            // Earlier calendar versions are historical. Only the active one
            // should arm a coverage timer.
            calendars: vec![self.data.calendar.as_ref().clone()].into(),
            data: self.data.clone(),
            strategy: d.strategy.clone(),
            risk: self.risk.clone(),
            controls,
            execution: d.execution.clone(),
            portfolio: d.portfolio.clone(),
        };
        let monitor = Some(SourceTag::new(n.audit_source));
        let chain = Production::try_new(&state, emitters, strategies, monitor).map_err(|error| {
            use node::ProductionError::*;
            Invalid(match error {
                TooManyBooks | TooManyVenues => "portfolio.books",
                UnissuedControls | MissingEmitter | MissingControl => "controls.register",
                StrategyOrder => "strategy.registrations",
                NoBaselinePolicy { .. } => "risk.policies",
                Capacity => "execution.capacity.orders/risk.capacity.positions/node.instruments",
            })
        })?;
        let node = Node::try_new(NodeConfig {
            messages: n.messages.get() as usize,
            outputs: n.outputs.get() as usize,
            timer_burst_limit: Some(n.timer_burst_limit),
            timer_late_after: Duration::from_nanos(n.timer_late_after.get()),
            subscriptions: Production::<S>::subscriptions().map_err(|_| Invalid("node subscriptions"))?,
            state,
        })
        .map_err(|error| match error {
            node::NodeError::Messages(_) => Invalid("node.messages"),
            node::NodeError::Outputs { .. } => Invalid("node.outputs"),
            node::NodeError::State(node::StateError::Timers(_) | node::StateError::Coverage { .. }) => {
                Invalid("node.timers")
            }
            node::NodeError::State(node::StateError::Partition { engine, .. }) => {
                super::ConfigError::Document(format!("{engine:?} partition"))
            }
        })?;
        Ok((node, chain))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::with_examples;
    use super::*;
    use clock::Timestamp;
    use controls_engine::{Reason, TradingState};
    use node::{DataFact, Fact, Input, InputData, LifecycleInput, Output, ReceivedInput, Selection};
    use serde_json::json;

    const MINIMAL: &[u8] = include_bytes!("../../examples/minimal.json");
    const FULL: &[u8] = include_bytes!("../../examples/full.json");

    fn step(
        node: &mut Node<ProductionChain>,
        chain: &mut Production<NoStrategy>,
        source: u16,
        now: Timestamp,
        input: Input,
    ) -> Vec<DataFact> {
        let position = node.read(|state| state.get().views().kernel.get().position);
        let turn = node.step(
            &ReceivedInput {
                turn: journal::TurnId::new(position.next().unwrap()).unwrap(),
                source: SourceTag::new(source),
                source_key: None,
                now,
                input,
            },
            chain,
        );
        assert_eq!(turn.fault(), None);
        let mut facts = Vec::new();
        for output in turn.outputs() {
            assert!(!matches!(output.output(), Output::Command(_)));
            if let Output::Fact(Fact::Data(data)) = output.output() {
                facts.push(*data);
            }
        }
        turn.commit();
        node.read(|state| {
            let controls = state.get().views().controls;
            assert_eq!(
                controls.get().state_at(risk_engine::RiskScope::Node),
                TradingState::Halted
            );
            for reason in [Reason::Startup, Reason::AuditLog] {
                assert!(
                    controls.get().holds().any(|h| h.key.reason() == reason),
                    "missing {reason:?} hold"
                );
            }
        });
        facts
    }

    #[test]
    fn held_node_admits_a_bar_and_reports_the_next_miss() {
        with_examples(|| {
            let config = Config::from_document(MINIMAL).unwrap();
            let (mut node, mut chain) = config.compose::<NoStrategy>(vec![]).unwrap();
            let at = Timestamp::from_unix_nanos;
            step(
                &mut node,
                &mut chain,
                10,
                at(0),
                Input::Lifecycle(LifecycleInput::Start),
            );
            let close = 57_600_000_000_000_i64;
            let bar = json!({
                "header": {
                    "instrument": "ACME", "source": 1,
                    "event_time": close, "receive_time": close
                },
                "open_time": 32_400_000_000_000_i64,
                "open": "10", "high": "10", "low": "10", "close": "10", "volume": "1"
            });
            let InputData(bar) = serde_json::from_value(json!({
                "market": {"observation": {
                    "value": {"bar": [bar, 1]}, "revision": 1, "generation": 1, "sequence": 1
                }}
            }))
            .unwrap();
            let facts = step(&mut node, &mut chain, 1, at(close), bar);
            assert!(facts.iter().any(|f| matches!(f, DataFact::Admitted(_))));
            for (deadline, missed) in [(57_602_000_000_000, false), (144_002_000_000_000, true)] {
                let now = at(deadline);
                let Selection::Timer(fired) = node.select(now, false) else {
                    unreachable!("bar deadline did not wake the node")
                };
                assert_eq!(fired.scheduled_at, now);
                let facts = step(&mut node, &mut chain, 10, now, Input::Timer(fired));
                let detected = facts.iter().any(|f| {
                    matches!(f, DataFact::Quality(q) if q.defects.contains(data_engine::Defects::MISSING_BAR))
                });
                assert_eq!(detected, missed);
            }
        });
    }

    #[test]
    fn implementations_match_the_entire_ordered_registration_list() {
        with_examples(|| {
            let config = Config::from_document(FULL).unwrap();
            let entry = || Implementation {
                tag: 1,
                implementation: "mean-reversion".into(),
                version: 1,
                state_schema_version: 1,
                strategy: (),
            };
            assert_eq!(config.bind(vec![entry()]).unwrap(), [(StrategyTag(1), ())]);
            assert!(config.compose::<NoStrategy>(vec![]).is_err());
            assert!(
                Config::from_document(MINIMAL)
                    .unwrap()
                    .bind(vec![entry()])
                    .is_err()
            );
            for wrong in [
                Implementation { tag: 2, ..entry() },
                Implementation {
                    implementation: "other".into(),
                    ..entry()
                },
                Implementation {
                    version: 2,
                    ..entry()
                },
                Implementation {
                    state_schema_version: 2,
                    ..entry()
                },
            ] {
                assert_eq!(config.bind(vec![wrong]), Err(Invalid("strategy.registrations")));
            }
            let mut document: Value = serde_json::from_slice(FULL).unwrap();
            let registrations = document["strategy"]["registrations"].as_array_mut().unwrap();
            let mut second = registrations.first().unwrap().clone();
            second["tag"] = json!(2);
            registrations.insert(0, second);
            let config = Config::from_document(&serde_json::to_vec(&document).unwrap()).unwrap();
            let second = || Implementation { tag: 2, ..entry() };
            assert!(config.bind(vec![entry(), second()]).is_ok());
            assert!(config.bind(vec![entry(), entry()]).is_err());
            assert!(config.bind(vec![second(), entry()]).is_err());
        });
    }

    fn encode(doc: &Value) -> Vec<u8> {
        let config = Config::from_document(&serde_json::to_vec(doc).unwrap()).unwrap();
        assert_eq!(config.manifest.data().configuration.replay_revision, 4);
        let mut bytes = vec![0; config.limits.manifest_bytes()];
        let len = Codec::new(config.limits)
            .encode_manifest(&config.manifest, &mut bytes)
            .unwrap();
        bytes.truncate(len);
        bytes
    }

    #[test]
    fn only_explicit_inbox_prefixes_enter_the_full_manifest() {
        use sha2::{Digest, Sha256};

        with_examples(|| {
            let full: Value = serde_json::from_slice(FULL).unwrap();
            let original = encode(&full);
            // Encoded from full.json at d8b1578 before inbox prefixes were supported.
            assert_eq!(
                format!("{:x}", Sha256::digest(&original)),
                "0a7c99d2f3f5abbdf5dd7022400f96bc51af51355f25c37a2821744d7f85b3aa"
            );
            for section in ["/facts", "/approval/broker", "/operator/broker"] {
                let mut doc = full.clone();
                doc.pointer_mut(section).unwrap()["inbox_prefix"] = json!("_INBOX");
                let explicit = encode(&doc);
                assert_ne!(explicit, original, "{section}");
                doc.pointer_mut(section).unwrap()["inbox_prefix"] = json!("_INBOX.reader");
                assert_ne!(encode(&doc), explicit, "{section}");
            }
        });
    }

    #[test]
    fn left_out_pins_only_nonempty_holdings_at_revision_four() {
        with_examples(|| {
            let mut doc: Value = serde_json::from_slice(FULL).unwrap();
            let original = encode(&doc);
            doc["orders_client"]["left_out"] = json!([]);
            assert_eq!(encode(&doc), original);
            doc["orders_client"]["left_out"] = json!([{
                "conid": 2002, "book": {"venue":"XNAS","account":"main"},
                "currency":"USD", "quantity":"-12.5"
            }]);
            let changed = encode(&doc);
            assert_ne!(changed, original);
            doc["orders_client"]["left_out"][0]["quantity"] = json!("12.5");
            assert_ne!(encode(&doc), changed);
        });
    }

    #[test]
    fn manifest_round_trips_and_pins_the_input_and_publication_bindings() {
        with_examples(|| {
            let config = Config::from_document(FULL).unwrap();
            let manifest = &config.manifest;
            let codec = Codec::new(Limits::new(256, 1_048_576, 1).unwrap());
            let mut bytes = vec![0; codec.limits().manifest_bytes()];
            let size = codec.encode_manifest(manifest, &mut bytes).unwrap();
            bytes.truncate(size);
            assert!(!std::str::from_utf8(&bytes).unwrap().contains("private-value"));
            assert_eq!(&codec.decode_manifest(&bytes).unwrap(), manifest);
            let data = manifest.data();
            assert_eq!(data.configuration.profile, Profile::Full);
            let cash = data.initial_balances.first().unwrap();
            assert_eq!(cash.account.as_str(), "main");
            assert_eq!(cash.currency, "USD");
            assert_eq!(cash.amount, "10000");
            assert_eq!(data.initial_counters.len(), 2);

            let mut doc: Value = serde_json::from_slice(FULL).unwrap();
            let original = doc.as_object_mut().unwrap().remove("publication").unwrap();
            let read = |doc: &Value| {
                Config::from_document(&serde_json::to_vec(doc).unwrap())
                    .unwrap()
                    .manifest
            };
            let local = read(&doc);
            assert_ne!(local, *manifest);
            doc["publication"] = original;
            for (key, value) in [
                ("/publication/subject", json!("data.other")),
                ("/publication/publisher", json!("other")),
                ("/publication/urls", json!(["nats://127.0.0.1:4223"])),
                ("/session/source", json!(42)),
                ("/strategy/registrations/0/version", json!(2)),
                ("/strategy/registrations/0/record", json!(true)),
                ("/node/calendars/0/version", json!(2)),
                ("/data/streams/0/baseline_sequence", json!(9)),
            ] {
                let mut changed = doc.clone();
                *changed.pointer_mut(key).unwrap() = value;
                assert_ne!(read(&changed), *manifest, "{key}");
            }
        });
    }
}
