//! Which journal records the audit log holds, and the hash that chains them. No I/O.

use journal::RecordSeq;
use node::{Fact, Input, InputData, OperatorCommand, OutputData, Scope};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::rows::scope;

/// A kind of audit row. The list is fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    /// An approver's decision, as admitted.
    Approval,
    /// What controls or risk made of a request for approval.
    ApprovalDisposition,
    /// A hold placed or released.
    Hold,
    /// A command of an operator.
    OperatorCommand,
    /// A detector's finding.
    ControlFinding,
    /// A decision of a control, other than a pass.
    ControlDecision,
    /// The configuration manifest of the first turn, and each change of it.
    Manifest,
    /// A notice committed for delivery.
    Notice,
}

impl AuditKind {
    /// Every kind, which is what the log records.
    pub const ALL: [Self; 8] = [
        Self::Approval,
        Self::ApprovalDisposition,
        Self::Hold,
        Self::OperatorCommand,
        Self::ControlFinding,
        Self::ControlDecision,
        Self::Manifest,
        Self::Notice,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Approval => "approval",
            Self::ApprovalDisposition => "approval_disposition",
            Self::Hold => "hold",
            Self::OperatorCommand => "operator_command",
            Self::ControlFinding => "control_finding",
            Self::ControlDecision => "control_decision",
            Self::Manifest => "manifest",
            Self::Notice => "notice",
        }
    }
}

/// One row of the log, in the types the database holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub seq: i64,
    pub cause_seq: Option<i64>,
    pub kind: String,
    pub at_ns: i64,
    pub source: i32,
    pub principal: Option<i32>,
    pub scope: Option<String>,
    pub detail: String,
}

impl Entry {
    /// The hash of this row at `position` of `stream`, after the row hashed `previous`.
    pub(crate) fn hash(&self, stream: &[u8; 16], position: i64, previous: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        // Each field is marked present or absent and prefixed with its length, so no two rows
        // hash the same bytes.
        for field in [
            Some(b"portfolio-audit-1".as_slice()),
            Some(previous),
            Some(stream.as_slice()),
            Some(&position.to_be_bytes()),
            Some(&self.seq.to_be_bytes()),
            self.cause_seq
                .map(i64::to_be_bytes)
                .as_ref()
                .map(<[u8; 8]>::as_slice),
            Some(self.kind.as_bytes()),
            Some(&self.at_ns.to_be_bytes()),
            Some(&self.source.to_be_bytes()),
            self.principal
                .map(i32::to_be_bytes)
                .as_ref()
                .map(<[u8; 4]>::as_slice),
            self.scope.as_deref().map(str::as_bytes),
            Some(self.detail.as_bytes()),
        ] {
            match field {
                Some(bytes) => {
                    hasher.update([1]);
                    hasher.update((bytes.len() as u64).to_be_bytes());
                    hasher.update(bytes);
                }
                None => hasher.update([0]),
            }
        }
        hasher.finalize().into()
    }
}

type Turn = journal::Turn<InputData, OutputData<serde_json::Value>>;

fn command_scope(command: OperatorCommand) -> Option<Scope> {
    match command {
        OperatorCommand::Halt { scope }
        | OperatorCommand::Kill { scope }
        | OperatorCommand::ReleaseHold { scope, .. } => Some(scope),
        OperatorCommand::Reconcile { scope } => Some(Scope::Account(scope)),
        OperatorCommand::Cancel { .. } => None,
    }
}

/// The rows of one turn, in journal order. `manifest` is the manifest of the row last written
/// for one, and is moved on when this turn runs under another.
pub(crate) fn entries(turn: &Turn, manifest: &mut Option<String>) -> Result<Vec<Entry>, serde_json::Error> {
    let input = turn.input();
    let at_ns = input.now().unix_nanos();
    let (input_kind, principal, input_scope) = match &input.payload().0 {
        Input::Approval(approval) => (
            Some(AuditKind::Approval),
            Some(approval.principal),
            Some(approval.scope),
        ),
        Input::Operator(operator) => (
            Some(AuditKind::OperatorCommand),
            Some(operator.principal),
            command_scope(operator.command),
        ),
        Input::Market(_) | Input::Venue(_) | Input::Timer(_) | Input::Lifecycle(_) | Input::Accounting(_) => {
            (None, None, None)
        }
    };
    // The principal of an output is the one whose input caused it.
    let principal = principal.map(|principal| i32::from(principal.0));
    let row = |seq: RecordSeq, cause: Option<RecordSeq>, kind: AuditKind, source: u16, of: Option<Scope>| {
        Entry {
            // A `RecordSeq` is at most `i64::MAX`.
            seq: seq.get().cast_signed(),
            cause_seq: cause.map(|cause| cause.get().cast_signed()),
            kind: kind.name().to_owned(),
            at_ns,
            source: i32::from(source),
            principal,
            scope: of.map(scope),
            detail: String::new(),
        }
    };

    let mut found = Vec::new();
    let current = serde_json::to_string(&turn.manifest_id())?;
    if manifest.as_ref() != Some(&current) {
        let mut entry = row(input.seq(), None, AuditKind::Manifest, input.source().get(), None);
        entry.principal = None;
        entry.detail.clone_from(&current);
        found.push(entry);
        *manifest = Some(current);
    }
    if let Some(kind) = input_kind {
        let mut entry = row(input.seq(), None, kind, input.source().get(), input_scope);
        entry.detail = serde_json::to_string(input.payload())?;
        found.push(entry);
    }
    for record in turn.outputs() {
        let (kind, of) = match record.payload() {
            OutputData::Fact(Fact::Hold(change)) => (AuditKind::Hold, Some(change.hold.scope)),
            OutputData::Fact(Fact::Approval(fact)) => (AuditKind::ApprovalDisposition, Some(fact.scope)),
            OutputData::Fact(Fact::ApprovalRecheckFailed { .. }) => (AuditKind::ApprovalDisposition, None),
            // A cancel names its order, not a scope.
            OutputData::Fact(Fact::OperatorRefused { command, .. }) => {
                (AuditKind::ControlDecision, command_scope(*command))
            }
            OutputData::Fact(Fact::Finding(finding)) => (AuditKind::ControlFinding, Some(finding.scope)),
            OutputData::Fact(Fact::Evidence(evidence)) if evidence.kind != node::EvidenceKind::Pass => {
                (AuditKind::ControlDecision, Some(evidence.scope))
            }
            OutputData::Notice(notice) => (AuditKind::Notice, Some(notice.scope)),
            OutputData::Fact(
                Fact::Data(_)
                | Fact::Rejected(_)
                | Fact::RiskRefused { .. }
                | Fact::Order(_)
                | Fact::Portfolio(_)
                | Fact::Fee(_)
                | Fact::Movement(_)
                | Fact::Conversion(_)
                | Fact::Adoption(_)
                | Fact::Breach { .. }
                | Fact::AccountingRefused(_)
                | Fact::TimerScheduled(_)
                | Fact::TimerCancelled(_)
                | Fact::TimerRearmed(_)
                | Fact::Command { .. }
                | Fact::Reconciliation { .. }
                | Fact::BookReport(_)
                | Fact::BookDifference(_)
                | Fact::Evidence(_)
                | Fact::VenueQuery(_)
                | Fact::ReportPending { .. }
                | Fact::Unplaced { .. }
                | Fact::Sweep { .. },
            )
            | OutputData::Command(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => continue,
        };
        let mut entry = row(record.seq(), record.cause_seq(), kind, record.source().get(), of);
        entry.detail = serde_json::to_string(record.payload())?;
        found.push(entry);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use clock::Timestamp;
    use ids::{CommandId, PrincipalTag};
    use journal::test_support::{MANIFEST, STREAM, seq};
    use journal::{Disposition, Record};
    use node::{OperatorInput, OperatorRefusal, RequiredRole, SourceTag};

    use super::*;

    /// A command refused, for whatever reason, is a decision of a control in the audit log, under
    /// the scope the command named, with the reason in its written form.
    #[test]
    fn every_refusal_of_an_operator_command_is_a_control_decision() {
        let command = OperatorCommand::Halt { scope: Scope::Node };
        let input = Record::input(
            STREAM,
            seq(1),
            Timestamp::from_unix_nanos(1),
            SourceTag::new(7),
            None,
            InputData(Input::Operator(OperatorInput {
                command_id: CommandId::new("command-1").unwrap(),
                principal: PrincipalTag(3),
                expires_at: Timestamp::from_unix_nanos(2),
                command,
            })),
        )
        .unwrap();
        let refusals = [
            (
                OperatorRefusal::MissingRole(RequiredRole::HaltCancel),
                r#"{"missing_role":"halt_cancel"}"#,
            ),
            (OperatorRefusal::Expired, r#""expired""#),
            (OperatorRefusal::Duplicate, r#""duplicate""#),
            (OperatorRefusal::Conflict, r#""conflict""#),
            (OperatorRefusal::LifetimeTooLong, r#""lifetime_too_long""#),
            (OperatorRefusal::CapacityReached, r#""capacity_reached""#),
        ];
        for (refusal, written) in refusals {
            let refused = OutputData::Fact(Fact::OperatorRefused {
                command_id: CommandId::new("command-1").unwrap(),
                principal: PrincipalTag(3),
                command,
                refusal,
            });
            let output = Record::output(&input, 0, SourceTag::new(0), refused).unwrap();
            let turn = Turn::new(MANIFEST, input.clone(), vec![output], Disposition::Applied).unwrap();
            let rows = entries(&turn, &mut Some(String::new())).unwrap();
            let decisions: Vec<_> = rows.iter().filter(|row| row.kind == "control_decision").collect();
            assert_eq!(decisions.len(), 1, "{refusal:?}");
            assert_eq!(decisions[0].scope, Some(scope(Scope::Node)), "{refusal:?}");
            assert!(
                decisions[0].detail.contains(&format!(r#""refusal":{written}"#)),
                "{}",
                decisions[0].detail
            );
        }
    }
}
