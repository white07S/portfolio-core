//! The names of sources, reasons and scopes in `operator.command` are the node's, as the node's
//! journal writes them.

#![allow(
    clippy::unwrap_used,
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

#[test]
fn the_names_of_sources_reasons_and_scopes_are_the_nodes() {
    let engines = [
        Engine::Validators,
        Engine::Data,
        Engine::Strategy,
        Engine::Risk,
        Engine::Controls,
        Engine::Execution,
        Engine::Portfolio,
        Engine::Kernel,
    ];
    let mut reasons = vec![
        Reason::Strategy,
        Reason::Startup,
        Reason::Operator,
        Reason::Shutdown,
        Reason::Kill,
        Reason::Finding {
            control: 7,
            number: Some(2),
        },
        Reason::Finding {
            control: 7,
            number: None,
        },
        Reason::Breach { rule: Some(4) },
        Reason::Breach { rule: None },
        Reason::AuditLog,
        Reason::SessionLost,
        Reason::IngressGap,
    ];
    reasons.extend(Code::ALL.map(Reason::Fault));
    let scopes = [
        Scope::Node,
        Scope::Account(orders::Scope::new("V1", "ACC-0001").unwrap()),
        Scope::Strategy(ids::StrategyTag(3)),
        Scope::Instrument(ids::InstrumentId::new("ACME").unwrap()),
    ];
    let operators = SourceTag::new(8);
    for engine in engines {
        for reason in &reasons {
            for scope in scopes {
                // What the node's journal writes reads as the contract's, and as the node's input.
                let journal = written(engine, scope, *reason);
                let command = serde_json::json!({"release_hold": {
                    "source": journal["source"], "scope": journal["scope"], "reason": journal["reason"],
                }});
                let commanded: OperatorCommanded = serde_json::from_value(serde_json::json!({
                    "command_id": "op-1", "principal": 4, "command": command,
                }))
                .unwrap();
                assert_eq!(
                    commanded.command,
                    contracts::OperatorCommand::ReleaseHold {
                        source: source_of(engine),
                        scope: serde_json::from_value::<OperatorScope>(journal["scope"].clone()).unwrap(),
                        reason: reason_of(*reason),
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
                        scope,
                        reason: *reason
                    }
                );
                // And the other way: the scope as the node writes it is the contract's.
                assert_eq!(serde_json::to_value(Written(scope)).unwrap(), journal["scope"]);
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
