//! Process-local observations for operators. Only committed turns advance this view.

use std::fmt;

use ids::CommandId;
use node::{ReconciliationRow, VenueFact};
use orders::Scope;
use portfolio::LeftOut;

/// What the latest ended report of this process said about one contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftOutReport {
    NotReportedYet,
    Missing,
    Reported(LeftOut),
    /// The last of multiple rows for the same contract. Repeated rows never agree.
    Repeated(LeftOut),
}

/// One configured holding and its last observation. Its quantities can agree even
/// while a trade or a difference elsewhere keeps the account halted.
#[derive(Debug, Clone, Copy)]
pub struct LeftOutStatus {
    pub book: Scope,
    pub configured: LeftOut,
    pub reported: LeftOutReport,
    pending: Option<(CommandId, LeftOutReport)>,
}

impl LeftOutStatus {
    pub(crate) fn new(book: Scope, configured: LeftOut) -> Self {
        Self {
            book,
            configured,
            reported: LeftOutReport::NotReportedYet,
            pending: None,
        }
    }

    /// Whether exactly one row matched the configured currency and quantity.
    #[must_use]
    pub fn agrees(&self) -> bool {
        matches!(self.reported, LeftOutReport::Reported(row) if self.configured.agrees(row))
    }

    pub(crate) fn begin(&mut self, request: CommandId) {
        self.pending = Some((request, LeftOutReport::Missing));
    }

    pub(crate) fn observe(&mut self, fact: &VenueFact) {
        let Some((request, pending)) = &mut self.pending else {
            return;
        };
        match fact {
            VenueFact::ReconciliationRow {
                request_id,
                scope,
                row: ReconciliationRow::LeftOut(row),
            } if request_id == request && *scope == self.book && row.conid == self.configured.conid => {
                *pending = if *pending == LeftOutReport::Missing {
                    LeftOutReport::Reported(*row)
                } else {
                    LeftOutReport::Repeated(*row)
                };
            }
            VenueFact::ReconciliationEnd {
                request_id, scope, ..
            } if request_id == request && *scope == self.book => {
                self.reported = *pending;
                self.pending = None;
            }
            VenueFact::ReconciliationRow { .. }
            | VenueFact::ReconciliationEnd { .. }
            | VenueFact::CommandNotFound { .. }
            | VenueFact::Order { .. }
            | VenueFact::CommandDelivery { .. }
            | VenueFact::Execution(_)
            | VenueFact::SessionStatus { .. } => {}
        }
    }
}

impl fmt::Display for LeftOutStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = self.configured;
        write!(
            f,
            "{}/{} contract {} configured {} {}, ",
            self.book.venue(),
            self.book.account(),
            held.conid,
            held.quantity,
            held.currency.code()
        )?;
        match self.reported {
            LeftOutReport::NotReportedYet => f.write_str("nothing reported yet"),
            LeftOutReport::Missing => f.write_str("row missing"),
            LeftOutReport::Reported(row) | LeftOutReport::Repeated(row) => {
                let verdict = if self.agrees() { "agrees" } else { "differs" };
                if matches!(self.reported, LeftOutReport::Repeated(_)) {
                    f.write_str("repeated row, last ")?;
                }
                write!(f, "reported {} {}, {verdict}", row.quantity, row.currency.code())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_report_can_publish_a_reading() {
        let scope = Scope::new("XNAS", "main").unwrap();
        let held = LeftOut {
            conid: 2002,
            currency: money::Currency::new("USD", 0).unwrap(),
            quantity: rust_decimal::Decimal::TEN,
        };
        let mut line = LeftOutStatus::new(scope, held);
        let first = CommandId::new("report-1").unwrap();
        let next = CommandId::new("report-2").unwrap();
        let row = |request_id, value| VenueFact::ReconciliationRow {
            scope,
            request_id,
            row: ReconciliationRow::LeftOut(value),
        };
        let end = |request_id| VenueFact::ReconciliationEnd {
            scope,
            request_id,
            rows: 1,
            cutoff: clock::Timestamp::from_unix_nanos(10),
            complete: node::Completeness::ALL,
        };
        line.begin(first);
        line.observe(&row(first, held));
        assert!(!line.agrees());
        line.begin(next);
        line.observe(&end(first));
        assert_eq!(line.reported, LeftOutReport::NotReportedYet);
        let changed = LeftOut {
            currency: money::Currency::new("EUR", 0).unwrap(),
            ..held
        };
        line.observe(&row(next, changed));
        line.observe(&end(next));
        assert!(!line.agrees());
        assert_eq!(
            line.to_string(),
            "XNAS/main contract 2002 configured 10 USD, reported 10 EUR, differs"
        );
    }
}
