//! The made-up setup the runs of the tests share.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use backtest::{
    CalendarSettings, NodeCapacities, NodeSettings, NodeSetup, RevisionSettings, RunManifest, RunSettings,
};
use journal::{
    BuildId, Capacity, Codec, Frame, Journal, Limits, ManifestId, MemoryStore, RecordSeq, StreamId,
};
use market_data::SourceTag;
use money::Price;
use node::{CommandData, DurableTurn, decode_turn};
use node_runtime::Config;
use rust_decimal::Decimal;
use serde_json::json;

pub(crate) const STREAM: StreamId = StreamId::new([1; 16]);
pub(crate) const MANIFEST: ManifestId = ManifestId::new([2; 16]);
pub(crate) const SECOND: i64 = 1_000_000_000;

pub(crate) fn price(text: &str) -> Price {
    Price::from_decimal(Decimal::from_str_exact(text).unwrap()).unwrap()
}

pub(crate) fn settings() -> NodeSettings {
    let usd = |amount: &str| json!([{"currency": "USD", "scale": 2, "amount": amount}]);
    let control = |id: u32, mandatory: &str| {
        json!({
            "id": id, "risk": 1, "kind": "preventative", "owner": 7, "enforcer": "controls",
            "mandatory": mandatory, "trigger": "both_barriers", "evidence_schema": 1,
            "evidence_version": 1, "version": 1, "required": true,
            "last_test": {"test": 1, "version": 1, "passed": true, "at": 1}
        })
    };
    let mut register: Vec<_> = [
        "startup_reconciliation",
        "session",
        "reference_data",
        "holds",
        "approval",
        "command_deadline",
    ]
    .iter()
    .zip(1..)
    .map(|(mandatory, id)| control(id, mandatory))
    .collect();
    register.push(json!({
        "id": 10, "risk": 2, "kind": "preventative", "owner": 7, "enforcer": "risk", "risk_rule": 1,
        "trigger": "per_order", "evidence_schema": 2, "evidence_version": 1, "version": 1,
        "required": false, "last_test": null
    }));
    NodeSettings {
        node: NodeCapacities {
            messages: 64,
            outputs: 64,
            timers: 16,
            timer_burst_limit: None,
            timer_late_after: 100 * SECOND as u64,
        },
        audit_monitor: None,
        data: json!({
            "capacity": {"instruments": 1, "revisions": 1, "streams": 1},
            "streams": [{
                "source": 1, "instrument": "ACME", "revision": 1, "kind": "quote",
                "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
                "venue": "V1", "max_age": 20 * SECOND,
                "bounds": {"min_price": "1", "max_price": "1000", "max_quantity": "1000"}
            }],
            "references": [{"instrument": "ACME", "source": 1, "field": "midpoint"}]
        }),
        strategy: json!({"registrations": [{
            "tag": 1, "implementation": "scripted", "version": 1, "state_schema_version": 1,
            "accounts": [{"venue": "V1", "account": "A1"}], "instruments": ["ACME"],
            "capacity": {"state_bytes": 1, "pending": 8, "timers": 1, "emissions": 2}
        }]}),
        risk: json!({
            "policy_version": 1,
            "capacity": {"reservations": 8, "positions": 8, "windows": [
                {"scope": "node", "retention": 100 * SECOND, "entries": 32}
            ]},
            "policies": [{
                "rule": 1, "scope": "node", "instruments": ["ACME"],
                "allowed_order_types": ["limit"], "allowed_phases": ["continuous"],
                "position_rule": "long_only", "max_position": "10", "max_order_quantity": "10",
                "max_order_notional": usd("500"),
                "period": {"window": 10 * SECOND, "quantity": "100", "notional": usd("5000")},
                "collar_distance": "5", "rate": {"window": 10 * SECOND, "max": 10},
                "max_exposure": {"quantity": "10", "notional": usd("5000")}
            }]
        }),
        controls: json!({
            "register": register,
            "principals": [{"tag": 1, "roles": ["release_hold", "halt_cancel"], "scopes": [{"scope": "node"}]}],
            "capacity": {"holds": 8, "approvals": 4},
            "timer_lateness": SECOND,
            "approval_policy": [{"scope": {"scope": "node"}, "policy": "none"}]
        }),
        execution: json!({
            "id_namespace": "backtest",
            "command_ttl": 5 * SECOND,
            "capacity": {"orders": 8, "report_rows": 8, "report_step": 8, "sweep_step": 1},
            "ledger": {"capacity": 8, "retention": 100 * SECOND},
            "venues": [{"venue": "V1", "behaviour": {"duplicate_send": "refused"}}]
        }),
        portfolio: json!({
            "books": [{
                "venue": "V1", "account": "A1",
                "opening_cash": usd("1000"),
                "limits": {"positions": 2, "lots_per_position": 4, "currencies": 1},
                "accounting_sources": [{"source": 8, "kinds": ["fee"]}]
            }],
            "accounting_capacity": 8,
            "waiting_fee_capacity": 2,
            "fee_execution_grace": SECOND,
            "report_max_age": 100 * SECOND,
            "capacity": {"report_rows": 8, "comparison_step": 8, "foreign_evidence": 4}
        }),
    }
}

pub(crate) fn setup() -> NodeSetup {
    let definitions: Vec<RevisionSettings> = serde_json::from_value(json!([{
        "revision": 1,
        "instruments": [{
            "id": "ACME", "tick": "0.01", "lot": "1", "min_notional": "0", "currency": "USD",
            "scale": 2, "any_price_sign": false, "ticks": "0:0.01"
        }]
    }]))
    .unwrap();
    let all = json!({"start": 0, "end": 100 * SECOND});
    let calendar: CalendarSettings = serde_json::from_value(json!({
        "version": 1,
        "coverage": all,
        "sessions": [{"id": 1, "intervals": [all]}],
        "listings": [{"venue": "V1", "instrument": "ACME", "session": 1}],
        "bar_schedules": [],
        "phases": [{
            "session": 1, "occurrence": 1, "phase": "continuous",
            "execution": all, "entry": all, "cut_off": 90 * SECOND
        }]
    }))
    .unwrap();
    NodeSetup {
        settings: settings(),
        definitions,
        calendar,
    }
}

pub(crate) fn run_settings() -> RunSettings {
    serde_json::from_value(json!({
        "start": SECOND,
        "instruments": ["ACME"],
        "participation": "1",
        "fees": {"per_unit": "0.01", "rate": "0", "minimum": "0", "timing": "with_fill"},
        "latency": 1_000_000,
        "operator": 1,
        "operator_source": 6,
        "venue_source": 7,
        "fee_source": 8
    }))
    .unwrap()
}

pub(crate) fn runtime() -> Config {
    Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: SourceTag::new(0),
        limits: Limits::new(64, 64 * 1024, 256 * 1024).unwrap(),
        ingress: NonZeroUsize::new(4).unwrap(),
    }
}

pub(crate) fn id() -> BuildId {
    BuildId::new("example").unwrap()
}

pub(crate) fn manifest(setup: &NodeSetup) -> RunManifest {
    setup.manifest(STREAM, MANIFEST, id(), id())
}

pub(crate) fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

pub(crate) fn store(setup: &NodeSetup) -> MemoryStore {
    let capacity = Capacity {
        turns: 256,
        bytes: 1024 * 1024,
        obligations: 16,
    };
    MemoryStore::new(Codec::new(runtime().limits), &manifest(setup), capacity).unwrap()
}

/// Every turn of a journal, decoded.
pub(crate) fn turns_of(journal: &mut MemoryStore) -> Vec<DurableTurn<CommandData>> {
    let codec = Codec::new(runtime().limits);
    let mut scratch = vec![0; codec.limits().turn_bytes()];
    let (_, bytes, lengths) = bytes_of(journal);
    let mut rest = bytes.as_slice();
    lengths
        .iter()
        .map(|len| {
            let (document, tail) = rest.split_at(*len);
            rest = tail;
            decode_turn(codec, document, &mut scratch).unwrap()
        })
        .collect()
}

/// The encoded manifest and every encoded turn of a journal.
pub(crate) fn bytes_of(journal: &mut MemoryStore) -> (Vec<u8>, Vec<u8>, Vec<usize>) {
    let mut manifest = vec![0; runtime().limits.manifest_bytes()];
    let len = block_on(journal.manifest(&mut manifest)).unwrap();
    manifest.truncate(len);
    let mut turns = Vec::new();
    let mut lengths = Vec::new();
    let mut bytes = vec![0; 1024 * 1024];
    let mut frames = [Frame::default(); 256];
    let mut after = RecordSeq::BEFORE_FIRST;
    loop {
        let page = block_on(journal.read(after, &mut bytes, &mut frames)).unwrap();
        let read = &frames[..page.turns];
        turns.extend_from_slice(&bytes[..read.iter().map(|frame| frame.len).sum()]);
        lengths.extend(read.iter().map(|frame| frame.len));
        after = read.last().map_or(after, |frame| frame.end);
        if after == page.committed_end {
            return (manifest, turns, lengths);
        }
    }
}

/// The one-instrument setup with a second instrument, ZETA, settled in `currency`.
#[allow(dead_code, reason = "only the tests of more than one instrument use it")]
pub(crate) fn pair_setup(currency: &str) -> NodeSetup {
    let mut setup = setup();
    let settings = &mut setup.settings;
    settings.data["capacity"] = json!({"instruments": 2, "revisions": 1, "streams": 2});
    settings.data["streams"].as_array_mut().unwrap().push(json!({
        "source": 1, "instrument": "ZETA", "revision": 1, "kind": "quote",
        "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
        "venue": "V1", "max_age": 20 * SECOND,
        "bounds": {"min_price": "1", "max_price": "1000", "max_quantity": "1000"}
    }));
    settings.data["references"]
        .as_array_mut()
        .unwrap()
        .push(json!({"instrument": "ZETA", "source": 1, "field": "midpoint"}));
    settings.strategy["registrations"][0]["instruments"] = json!(["ACME", "ZETA"]);
    settings.risk["policies"][0]["instruments"] = json!(["ACME", "ZETA"]);
    if currency != "USD" {
        let policy = &mut settings.risk["policies"][0];
        let amount = |amount: &str| json!({"currency": currency, "scale": 2, "amount": amount});
        policy["max_order_notional"]
            .as_array_mut()
            .unwrap()
            .push(amount("500"));
        policy["period"]["notional"]
            .as_array_mut()
            .unwrap()
            .push(amount("5000"));
        policy["max_exposure"]["notional"]
            .as_array_mut()
            .unwrap()
            .push(amount("5000"));
        let book = &mut settings.portfolio["books"][0];
        book["opening_cash"].as_array_mut().unwrap().push(amount("1000"));
        book["limits"]["currencies"] = json!(2);
    }
    setup.definitions[0].instruments.push(
        serde_json::from_value(json!({
            "id": "ZETA", "tick": "0.01", "lot": "1", "min_notional": "0", "currency": currency,
            "scale": 2, "any_price_sign": false, "ticks": "0:0.01"
        }))
        .unwrap(),
    );
    setup
        .calendar
        .listings
        .push(serde_json::from_value(json!({"venue": "V1", "instrument": "ZETA", "session": 1})).unwrap());
    setup
}
