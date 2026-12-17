//! The opening of a full profile's stream: the node admits the positions its configuration read,
//! one at a time and alone, until the books hold all of them.

use std::task::{Context, Poll};

use journal::Disposition;
use node::{
    AccountingInput, Code, CommandData, DurableTurn, Fact, Input, OutputData, SourceTag, accounting_code,
};
use node_runtime::{Arrivals, External};
use portfolio::Adoption;
use portfolio_engine::AccountingRefusal;

/// The rows still to admit, as a source. While the driver runs turns from it, no delivery and no
/// other input is admitted, so nothing can release the start-up hold.
pub(crate) struct Opening {
    source: SourceTag,
    rows: std::vec::IntoIter<Adoption>,
    /// A row was offered and the books have not taken it. It stays so for good when its turn
    /// stops the opening.
    waiting: bool,
}

impl Opening {
    pub(crate) fn new(source: SourceTag, rows: Vec<Adoption>) -> Self {
        Self {
            source,
            rows: rows.into_iter(),
            waiting: false,
        }
    }

    /// The books hold the row that was offered.
    pub(crate) fn taken(&mut self) {
        self.waiting = false;
    }

    /// The books hold every row.
    pub(crate) fn is_done(&self) -> bool {
        !self.waiting && self.rows.as_slice().is_empty()
    }
}

impl Arrivals for Opening {
    fn poll_input(&mut self, _: &mut Context<'_>) -> Poll<External> {
        if self.waiting {
            return Poll::Pending;
        }
        let Some(row) = self.rows.next() else {
            return Poll::Pending;
        };
        self.waiting = true;
        let input = Input::Accounting(AccountingInput::Adoption(row));
        External::new(self.source, None, input).map_or(Poll::Pending, Poll::Ready)
    }

    // The rows are all here: there is no stream to have a gap in.
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// What a committed turn of an adoption did: `Ok` when the books hold its lots, whether this
/// turn added them or an identical one before it, and else the code that says why they do not.
/// `None` for the turn of any other input.
pub(crate) fn outcome(turn: &DurableTurn<CommandData>) -> Option<Result<(), Code>> {
    if !matches!(
        turn.input().payload().0,
        Input::Accounting(AccountingInput::Adoption(_))
    ) {
        return None;
    }
    let applied = turn.footer().disposition == Disposition::Applied;
    let said = turn.outputs().iter().find_map(|record| {
        if !applied {
            // A turn that was not applied says why in its notice.
            return match record.payload() {
                OutputData::Notice(notice) => Some(Err(notice.code)),
                OutputData::Command(_)
                | OutputData::Fact(_)
                | OutputData::StrategyRecord(_)
                | OutputData::HoldRequest(_) => None,
            };
        }
        if let OutputData::Fact(Fact::Adoption(_)) = record.payload() {
            return Some(Ok(()));
        }
        if let OutputData::Fact(Fact::AccountingRefused(refused)) = record.payload() {
            return Some(if refused.reason == AccountingRefusal::Duplicate {
                Ok(())
            } else {
                Err(accounting_code(refused.reason))
            });
        }
        None
    });
    Some(said.unwrap_or(Err(Code::InvariantViolation)))
}
