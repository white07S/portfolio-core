//! What one journalled turn changes in the read model, as plain rows. No I/O.

use contracts::OrderSide;
use node::{
    Engine, Fact, Input, InputData, OutputData, PortfolioChange, Reason, Restriction, Scope, TradingState,
    VenueFact,
};
use orders::Status;
use portfolio::FeeStatus;

/// One row to set. `seq` is the journal position of the record the row comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    Position {
        venue: String,
        account: String,
        instrument: String,
        quantity: String,
        seq: u64,
    },
    Order {
        client_order_id: String,
        status: &'static str,
        filled: String,
        seq: u64,
    },
    Execution {
        venue: String,
        account: String,
        execution_id: String,
        instrument: String,
        client_order_id: String,
        side: &'static str,
        quantity: String,
        price: String,
        executed_at_ns: i64,
        seq: u64,
    },
    Fee {
        venue: String,
        account: String,
        fee_id: String,
        execution_id: String,
        currency: String,
        amount: String,
        status: &'static str,
        deadline_ns: Option<i64>,
        evidence: String,
        seq: u64,
    },
    StrategyRecord {
        seq: u64,
        at_ns: i64,
        strategy_tag: u16,
        code: u16,
        client_order_id: Option<String>,
        instrument: Option<String>,
        values: [Option<i64>; 4],
    },
    Hold {
        source: &'static str,
        scope: String,
        placed: bool,
        reason: String,
        restriction: &'static str,
        state: &'static str,
        seq: u64,
    },
}

/// The changes of one turn, in journal order. An execution is projected only when the turn
/// booked it (it has a portfolio fact for the same execution), so a duplicate or refused
/// execution never appears.
pub(crate) fn changes(turn: &journal::Turn<InputData, OutputData<serde_json::Value>>) -> Vec<Change> {
    let mut found = Vec::new();
    let booked: Vec<&PortfolioChange> = turn
        .outputs()
        .iter()
        .filter_map(|record| match record.payload() {
            OutputData::Fact(Fact::Portfolio(change)) => Some(change),
            OutputData::Command(_)
            | OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => None,
        })
        .collect();
    if let Input::Venue(VenueFact::Execution(execution)) = &turn.input().payload().0 {
        let id = execution.fill.execution_id;
        if booked
            .iter()
            .any(|change| change.scope == execution.scope && change.execution_id == id)
        {
            found.push(Change::Execution {
                venue: execution.scope.venue().to_string(),
                account: execution.scope.account().to_string(),
                execution_id: id.to_string(),
                instrument: execution.instrument.to_string(),
                client_order_id: execution.client_order_id.to_string(),
                side: match execution.side {
                    OrderSide::Buy => "buy",
                    OrderSide::Sell => "sell",
                },
                quantity: execution.fill.quantity.to_decimal().to_string(),
                price: execution.fill.price.to_decimal().to_string(),
                executed_at_ns: execution.fill.executed_at.unix_nanos(),
                seq: turn.input().seq().get(),
            });
        }
    }
    for record in turn.outputs() {
        let seq = record.seq().get();
        match record.payload() {
            OutputData::Fact(Fact::Portfolio(change)) => found.push(Change::Position {
                venue: change.scope.venue().to_string(),
                account: change.scope.account().to_string(),
                instrument: change.instrument.to_string(),
                quantity: change.quantity.to_string(),
                seq,
            }),
            // An adopted position is projected like a booked one: its quantity after the change.
            OutputData::Fact(Fact::Adoption(change)) => found.push(Change::Position {
                venue: change.scope.venue().to_string(),
                account: change.scope.account().to_string(),
                instrument: change.instrument.to_string(),
                quantity: change.quantity.to_string(),
                seq,
            }),
            OutputData::Fact(Fact::Order(change)) => found.push(Change::Order {
                client_order_id: change.client_order_id.to_string(),
                status: status(change.status),
                filled: change.filled.to_decimal().to_string(),
                seq,
            }),
            OutputData::Fact(Fact::Fee(change)) => found.push(Change::Fee {
                venue: change.scope.venue().to_string(),
                account: change.scope.account().to_string(),
                fee_id: change.id.to_string(),
                execution_id: change.execution.to_string(),
                currency: change.amount.currency().code().to_string(),
                amount: change.amount.amount().to_string(),
                status: match change.status {
                    FeeStatus::Applied => "applied",
                    FeeStatus::Waiting => "waiting",
                    FeeStatus::Overdue => "overdue",
                },
                deadline_ns: change.deadline.map(|deadline| deadline.unix_nanos()),
                evidence: change.evidence.to_string(),
                seq,
            }),
            OutputData::Fact(Fact::Hold(change)) => found.push(Change::Hold {
                source: engine(change.hold.source),
                scope: scope(change.hold.scope),
                placed: change.placed,
                reason: reason(change.hold.reason),
                restriction: match change.hold.restriction {
                    Restriction::ReduceOnly => "reduce_only",
                    Restriction::Halt => "halt",
                },
                state: match change.state {
                    TradingState::Active => "active",
                    TradingState::ReduceOnly => "reduce_only",
                    TradingState::Halted => "halted",
                },
                seq,
            }),
            OutputData::StrategyRecord(record) => found.push(Change::StrategyRecord {
                seq,
                at_ns: turn.input().now().unix_nanos(),
                strategy_tag: record.strategy.0,
                code: record.decision.code,
                client_order_id: record.decision.order.map(|id| id.to_string()),
                instrument: record.decision.instrument.map(|id| id.to_string()),
                values: record.decision.values,
            }),
            OutputData::Fact(_)
            | OutputData::Command(_)
            | OutputData::Notice(_)
            | OutputData::HoldRequest(_) => {}
        }
    }
    found
}

fn status(status: Status) -> &'static str {
    match status {
        Status::WaitingForApproval => "waiting_for_approval",
        Status::PendingNew => "pending_new",
        Status::Working => "working",
        Status::PartiallyFilled => "partially_filled",
        Status::Filled => "filled",
        Status::Cancelled => "cancelled",
        Status::Rejected => "rejected",
        Status::NeverSent => "never_sent",
    }
}

fn engine(engine: Engine) -> &'static str {
    match engine {
        Engine::Validators => "validators",
        Engine::Data => "data",
        Engine::Strategy => "strategy",
        Engine::Risk => "risk",
        Engine::Controls => "controls",
        Engine::Execution => "execution",
        Engine::Portfolio => "portfolio",
        Engine::Kernel => "kernel",
    }
}

pub(crate) fn scope(scope: Scope) -> String {
    match scope {
        Scope::Node => "node".to_owned(),
        Scope::Account(account) => format!(
            "account:{}/{}",
            escape(&account.venue().to_string()),
            escape(&account.account().to_string())
        ),
        Scope::Strategy(tag) => format!("strategy:{}", tag.0),
        Scope::Instrument(instrument) => format!("instrument:{instrument}"),
    }
}

/// Ids may contain `/`; escaping it (and `%`) keeps `venue/account` readable back unambiguously.
fn escape(id: &str) -> String {
    id.replace('%', "%25").replace('/', "%2F")
}

fn reason(reason: Reason) -> String {
    match reason {
        Reason::Fault(code) => format!("fault:{}", code.wire_name()),
        Reason::Strategy => "strategy".to_owned(),
        Reason::Startup => "startup".to_owned(),
        Reason::Operator => "operator".to_owned(),
        Reason::Shutdown => "shutdown".to_owned(),
        Reason::Kill => "kill".to_owned(),
        Reason::AuditLog => "audit_log".to_owned(),
        Reason::SessionLost => "session_lost".to_owned(),
        Reason::IngressGap => "ingress_gap".to_owned(),
        Reason::Breach { rule } => {
            rule.map_or_else(|| "breach:cash".to_owned(), |rule| format!("breach:{rule}"))
        }
        Reason::Finding { control, number } => number.map_or_else(
            || format!("finding:{control}:timer_late"),
            |number| format!("finding:{control}:{number}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use clock::Timestamp;
    use ids::{EvidenceId, InstrumentId};
    use journal::test_support::{MANIFEST, STREAM, seq};
    use journal::{Disposition, Record, Turn};
    use money::Currency;
    use node::{AdoptionChange, Fact, Input, InputData, LifecycleInput, OutputData, SourceTag};
    use portfolio::Balance;
    use rust_decimal::Decimal;

    use super::{Change, changes, escape};

    #[test]
    fn an_adoption_projects_the_position_it_leaves() {
        let input = Record::input(
            STREAM,
            seq(1),
            Timestamp::from_unix_nanos(1),
            SourceTag::new(7),
            None,
            InputData(Input::Lifecycle(LifecycleInput::Start)),
        )
        .unwrap();
        let change = AdoptionChange {
            scope: orders::Scope::new("V1", "A1").unwrap(),
            instrument: InstrumentId::new("ACME").unwrap(),
            evidence: EvidenceId::new("holding-1").unwrap(),
            owner: None,
            added: Decimal::from(-4),
            quantity: Decimal::from(-4),
            lots: 2,
            cost_basis: Balance::new(Decimal::from(-40), Currency::new("USD", 2).unwrap()),
            revision: 1,
        };
        let output = Record::output(
            &input,
            0,
            SourceTag::new(0),
            OutputData::<serde_json::Value>::Fact(Fact::Adoption(change)),
        )
        .unwrap();
        let turn = Turn::new(MANIFEST, input, vec![output], Disposition::Applied).unwrap();
        assert_eq!(
            changes(&turn),
            [Change::Position {
                venue: "V1".to_string(),
                account: "A1".to_string(),
                instrument: "ACME".to_string(),
                quantity: "-4".to_string(),
                seq: 2,
            }]
        );
    }

    #[test]
    fn escaping_keeps_account_scopes_apart() {
        let first = format!("{}/{}", escape("a/b"), escape("c"));
        let second = format!("{}/{}", escape("a"), escape("b/c"));
        assert_ne!(first, second);
        assert_ne!(escape("a%2Fb"), escape("a/b"));
    }
}
