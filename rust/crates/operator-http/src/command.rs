//! A command of the `operator.command` event, read as the node's operator input.

use contracts::{HoldReason, HoldSource, OperatorCommand, OperatorCommanded, OperatorScope};
use node::{Code, Engine, OperatorInput, PrincipalTag, Reason, Scope};

/// The node's input for `commanded`, or `None` when a name or id in it is not the node's.
pub(crate) fn node_input(commanded: &OperatorCommanded) -> Option<OperatorInput> {
    Some(OperatorInput {
        command_id: commanded.command_id,
        principal: PrincipalTag(commanded.principal),
        command: node_command(&commanded.command)?,
    })
}

fn node_command(command: &OperatorCommand) -> Option<node::OperatorCommand> {
    Some(match command {
        OperatorCommand::Halt { scope } => node::OperatorCommand::Halt {
            scope: node_scope(scope)?,
        },
        OperatorCommand::Kill { scope } => node::OperatorCommand::Kill {
            scope: node_scope(scope)?,
        },
        OperatorCommand::Cancel { client_order_id } => node::OperatorCommand::Cancel {
            client_order_id: *client_order_id,
        },
        OperatorCommand::Reconcile { venue, account } => node::OperatorCommand::Reconcile {
            scope: orders::Scope::new(venue.as_str(), account.as_str()).ok()?,
        },
        OperatorCommand::ReleaseHold {
            source,
            scope,
            reason,
        } => node::OperatorCommand::ReleaseHold {
            source: engine(*source),
            scope: node_scope(scope)?,
            reason: node_reason(reason)?,
        },
    })
}

/// The scope a command names, if it names one: a cancel names an order, which the node places.
pub(crate) fn named_scope(command: &OperatorCommand) -> Option<Scope> {
    match command {
        OperatorCommand::Halt { scope }
        | OperatorCommand::Kill { scope }
        | OperatorCommand::ReleaseHold { scope, .. } => node_scope(scope),
        OperatorCommand::Reconcile { venue, account } => orders::Scope::new(venue.as_str(), account.as_str())
            .ok()
            .map(Scope::Account),
        OperatorCommand::Cancel { .. } => None,
    }
}

fn node_scope(scope: &OperatorScope) -> Option<Scope> {
    Some(match scope {
        OperatorScope::Node => Scope::Node,
        OperatorScope::Account(account) => {
            Scope::Account(orders::Scope::new(account.venue.as_str(), account.account.as_str()).ok()?)
        }
        OperatorScope::Strategy(strategy) => Scope::Strategy(ids::StrategyTag(*strategy)),
        OperatorScope::Instrument(instrument) => Scope::Instrument(*instrument),
    })
}

fn engine(source: HoldSource) -> Engine {
    match source {
        HoldSource::Validators => Engine::Validators,
        HoldSource::Data => Engine::Data,
        HoldSource::Strategy => Engine::Strategy,
        HoldSource::Risk => Engine::Risk,
        HoldSource::Controls => Engine::Controls,
        HoldSource::Execution => Engine::Execution,
        HoldSource::Portfolio => Engine::Portfolio,
        HoldSource::Kernel => Engine::Kernel,
    }
}

fn node_reason(reason: &HoldReason) -> Option<Reason> {
    Some(match reason {
        HoldReason::Fault(name) => {
            Reason::Fault(Code::ALL.into_iter().find(|code| code.wire_name() == name)?)
        }
        HoldReason::Strategy => Reason::Strategy,
        HoldReason::Startup => Reason::Startup,
        HoldReason::Operator => Reason::Operator,
        HoldReason::Shutdown => Reason::Shutdown,
        HoldReason::Kill => Reason::Kill,
        HoldReason::Finding { control, number } => Reason::Finding {
            control: *control,
            number: *number,
        },
        HoldReason::Breach { rule } => Reason::Breach { rule: *rule },
        HoldReason::AuditLog => Reason::AuditLog,
        HoldReason::SessionLost => Reason::SessionLost,
        HoldReason::IngressGap => Reason::IngressGap,
    })
}
