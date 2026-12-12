//! A command of the `operator.command` event, read as the node's operator input.

use clock::Timestamp;
use contracts::{AccountScope, HoldReason, HoldSource, OperatorCommand, OperatorCommanded, OperatorScope};
use node::{Code, Engine, OperatorInput, PrincipalTag, Reason, Scope};

/// The node's input for `commanded`, or `None` when a name or id in it is not the node's.
pub(crate) fn node_input(commanded: &OperatorCommanded) -> Option<OperatorInput> {
    Some(OperatorInput {
        command_id: commanded.command_id,
        principal: PrincipalTag(commanded.principal),
        expires_at: Timestamp::from_unix_millis(commanded.expires_at_ms),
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
        OperatorCommand::Reconcile { scope } => node::OperatorCommand::Reconcile {
            scope: account_scope(scope)?,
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

/// What a command says of the scope it acts on.
pub(crate) enum Naming {
    /// A cancel names an order, which the node places in a scope.
    NoScope,
    Scope(Scope),
    /// The command names a scope that is not the node's.
    Unreadable,
}

pub(crate) fn naming(command: &OperatorCommand) -> Naming {
    let scope = match command {
        OperatorCommand::Halt { scope }
        | OperatorCommand::Kill { scope }
        | OperatorCommand::ReleaseHold { scope, .. } => node_scope(scope),
        OperatorCommand::Reconcile { scope } => account_scope(scope).map(Scope::Account),
        OperatorCommand::Cancel { .. } => return Naming::NoScope,
    };
    scope.map_or(Naming::Unreadable, Naming::Scope)
}

fn account_scope(account: &AccountScope) -> Option<orders::Scope> {
    orders::Scope::new(account.venue.as_str(), account.account.as_str()).ok()
}

fn node_scope(scope: &OperatorScope) -> Option<Scope> {
    Some(match scope {
        OperatorScope::Node => Scope::Node,
        OperatorScope::Account(account) => Scope::Account(account_scope(account)?),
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
