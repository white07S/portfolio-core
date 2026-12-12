//! The document posted for a notice. Every field is named here; nothing is copied from the
//! notice by reflection, so a field added to `Notice` is not posted until it is added here.

use std::fmt::Write;

use ids::{ClientOrderId, CommandId, ExecutionId, InstrumentId};
use journal::{RecordSeq, StreamId};
use node::{Engine, Notice, Reason, Scope, Severity};
use serde::Serialize;

/// The notice's stable id: its stream and journal position, so a repeat of the same record
/// has the same id and a different record never does. The receiver deduplicates by it.
#[must_use]
pub fn notice_id(stream: StreamId, seq: RecordSeq) -> String {
    let mut id = String::with_capacity(32 + 1 + 20);
    for byte in stream.bytes() {
        // Writing to a String cannot fail.
        let _ = write!(id, "{byte:02x}");
    }
    let _ = write!(id, "-{}", seq.get());
    id
}

#[derive(Serialize)]
struct Document<'a> {
    id: &'a str,
    severity: &'static str,
    source: &'static str,
    code: &'static str,
    #[serde(
        serialize_with = "node::wire::optional_reason::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    hold_reason: Option<Reason>,
    scope: ScopeDocument,
    correlation: CorrelationDocument,
}

/// An account scope names only its kind: venue and account texts are not posted.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ScopeDocument {
    Node,
    Account,
    Strategy { strategy: u16 },
    Instrument { instrument: InstrumentId },
}

#[derive(Serialize)]
struct CorrelationDocument {
    command_id: Option<CommandId>,
    client_order_id: Option<ClientOrderId>,
    execution_id: Option<ExecutionId>,
}

pub(crate) fn document(id: &str, notice: &Notice) -> Vec<u8> {
    let document = Document {
        id,
        severity: match notice.severity {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Critical => "critical",
        },
        source: match notice.source {
            Engine::Validators => "validators",
            Engine::Data => "data",
            Engine::Strategy => "strategy",
            Engine::Risk => "risk",
            Engine::Controls => "controls",
            Engine::Execution => "execution",
            Engine::Portfolio => "portfolio",
            Engine::Kernel => "kernel",
        },
        code: notice.code.wire_name(),
        hold_reason: notice.hold_reason,
        scope: match notice.scope {
            Scope::Node => ScopeDocument::Node,
            Scope::Account(_) => ScopeDocument::Account,
            Scope::Strategy(tag) => ScopeDocument::Strategy { strategy: tag.0 },
            Scope::Instrument(instrument) => ScopeDocument::Instrument { instrument },
        },
        correlation: CorrelationDocument {
            command_id: notice.correlation.command_id,
            client_order_id: notice.correlation.client_order_id,
            execution_id: notice.correlation.execution_id,
        },
    };
    // The document holds strings, integers and options of them: serialising cannot fail.
    serde_json::to_vec(&document).unwrap_or_default()
}
