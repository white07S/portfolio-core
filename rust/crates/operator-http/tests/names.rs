//! The names of sources, reasons and scopes in `operator.command` are the node's, as the node's
//! journal writes them. The lists of names are read from the node's and the contract's own
//! readers, so a name added to one and not the other fails here.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "a test fails by panicking"
)]

use contracts::{HoldReason, HoldSource, OperatorCommanded, OperatorScope};
use inbox::PoisonReason;
use node::{Code, Engine, HoldRequest, Input, OperatorCommand, Reason, Restriction, Scope, SourceTag};
use operator_http::operator_input;
use serde::Serialize;

#[derive(Serialize)]
struct Request(#[serde(with = "node::wire::HoldRequestDef")] HoldRequest);

#[derive(Serialize)]
struct Written(#[serde(with = "node::wire::ScopeDef")] Scope);

// A new engine does not compile here until its name is decided.
fn source_of(engine: Engine) -> HoldSource {
    match engine {
        Engine::Validators => HoldSource::Validators,
        Engine::Data => HoldSource::Data,
        Engine::Strategy => HoldSource::Strategy,
        Engine::Risk => HoldSource::Risk,
        Engine::Controls => HoldSource::Controls,
        Engine::Execution => HoldSource::Execution,
        Engine::Portfolio => HoldSource::Portfolio,
        Engine::Kernel => HoldSource::Kernel,
    }
}

// Likewise a new reason.
fn reason_of(reason: Reason) -> HoldReason {
    match reason {
        Reason::Fault(code) => HoldReason::Fault(code.wire_name().to_owned()),
        Reason::Strategy => HoldReason::Strategy,
        Reason::Startup => HoldReason::Startup,
        Reason::Operator => HoldReason::Operator,
        Reason::Shutdown => HoldReason::Shutdown,
        Reason::Kill => HoldReason::Kill,
        Reason::Finding { control, number } => HoldReason::Finding { control, number },
        Reason::Breach { rule } => HoldReason::Breach { rule },
        Reason::AuditLog => HoldReason::AuditLog,
        Reason::SessionLost => HoldReason::SessionLost,
        Reason::IngressGap => HoldReason::IngressGap,
    }
}

fn written(source: Engine, scope: Scope, reason: Reason) -> serde_json::Value {
    let request = HoldRequest {
        source,
        scope,
        reason,
        restriction: Restriction::Halt,
    };
    serde_json::to_value(Request(request)).unwrap()
}

/// The names serde lists when `json` is refused for an unknown name: the reader's own list.
fn names_in<T: serde::de::DeserializeOwned>(json: serde_json::Value) -> Vec<String> {
    let Err(error) = serde_json::from_value::<T>(json) else {
        panic!("the placeholder name is read");
    };
    let message = error.to_string();
    let (_, listed) = message
        .split_once("expected one of")
        .unwrap_or_else(|| panic!("{message}"));
    let mut names: Vec<String> = listed.split('`').skip(1).step_by(2).map(str::to_owned).collect();
    names.sort();
    names
}

#[derive(serde::Deserialize)]
struct NodeRequest(#[serde(with = "node::wire::HoldRequestDef")] HoldRequest);

/// One value of a reason of this name, or each of the node's codes for a fault.
fn reasons_named(name: &str) -> Vec<serde_json::Value> {
    use serde_json::json;
    match name {
        "fault" => Code::ALL
            .iter()
            .map(|code| json!({"fault": code.wire_name()}))
            .collect(),
        "finding" => vec![
            json!({"finding": {"control": 7, "number": 2}}),
            json!({"finding": {"control": 7, "number": null}}),
        ],
        "breach" => vec![json!({"breach": {"rule": 4}}), json!({"breach": {"rule": null}})],
        unit => vec![json!(unit)],
    }
}

/// A scope of this name.
fn scope_named(name: &str) -> serde_json::Value {
    use serde_json::json;
    match name {
        "node" => json!("node"),
        "account" => json!({"account": {"venue": "V1", "account": "ACC-0001"}}),
        "strategy" => json!({"strategy": 3}),
        "instrument" => json!({"instrument": "ACME"}),
        other => panic!("a scope of the node with no sample: {other}"),
    }
}

#[test]
fn the_names_of_sources_reasons_and_scopes_are_the_nodes() {
    use serde_json::json;
    // The node's lists and the contract's, each from its own reader.
    let node_names = |field: &str| {
        let mut request =
            json!({"source": "kernel", "scope": "node", "reason": "startup", "restriction": "halt"});
        request[field] = json!("?");
        names_in::<NodeRequest>(request)
    };
    let contract_names = |field: &str| {
        let mut release = json!({"source": "kernel", "scope": "node", "reason": "startup"});
        release[field] = json!("?");
        names_in::<contracts::OperatorCommand>(json!({"release_hold": release}))
    };
    let (sources, reasons, scopes) = (node_names("source"), node_names("reason"), node_names("scope"));
    assert_eq!(sources, contract_names("source"));
    assert_eq!(reasons, contract_names("reason"));
    assert_eq!(scopes, contract_names("scope"));

    let operators = SourceTag::new(8);
    for source in &sources {
        for reason in reasons.iter().flat_map(|name| reasons_named(name)) {
            for scope in scopes.iter().map(|name| scope_named(name)) {
                // The node's own value, from the node's own reader.
                let NodeRequest(request) = serde_json::from_value(json!({
                    "source": source, "scope": scope, "reason": reason, "restriction": "halt",
                }))
                .unwrap();
                let (engine, node_scope, node_reason) = (request.source, request.scope, request.reason);
                // What the node's journal writes reads as the contract's, and as the node's input.
                let journal = written(engine, node_scope, node_reason);
                let command = json!({"release_hold": {
                    "source": journal["source"], "scope": journal["scope"], "reason": journal["reason"],
                }});
                let commanded: OperatorCommanded = serde_json::from_value(json!({
                    "command_id": "op-1", "principal": 4, "expires_at_ms": 1_000, "command": command,
                }))
                .unwrap();
                assert_eq!(
                    commanded.command,
                    contracts::OperatorCommand::ReleaseHold {
                        source: source_of(engine),
                        scope: serde_json::from_value::<OperatorScope>(journal["scope"].clone()).unwrap(),
                        reason: reason_of(node_reason),
                    }
                );
                let envelope = contracts::Envelope {
                    id: contracts::EventId::new("e").unwrap(),
                    occurred_at_ms: 0,
                    source: contracts::Source::new("operators").unwrap(),
                    subject: contracts::Subject::new("facts.operators").unwrap(),
                    event: contracts::Event::OperatorCommand(commanded),
                };
                let Ok(Input::Operator(input)) = operator_input(operators, operators, &envelope) else {
                    panic!("{journal}");
                };
                assert_eq!(
                    input.command,
                    OperatorCommand::ReleaseHold {
                        source: engine,
                        scope: node_scope,
                        reason: node_reason
                    }
                );
                // And the other way: the scope as the node writes it is the contract's.
                assert_eq!(
                    serde_json::to_value(Written(node_scope)).unwrap(),
                    journal["scope"]
                );
            }
        }
    }
    assert_eq!(
        operator_input(
            operators,
            operators,
            &contracts::Envelope {
                id: contracts::EventId::new("e").unwrap(),
                occurred_at_ms: 0,
                source: contracts::Source::new("operators").unwrap(),
                subject: contracts::Subject::new("facts.operators").unwrap(),
                event: contracts::Event::GatewayLoginChanged(contracts::GatewayLoginChanged {
                    state: contracts::LoginState::LoggedOut,
                }),
            }
        ),
        Err(PoisonReason::UnknownType)
    );
}
