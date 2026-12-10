//! Order reports: the rows of one request are staged, and compared with the partition when its end
//! marker arrives. A report changes no order; only the venue's facts do.

use clock::Timestamp;
use ids::{ClientOrderId, CommandId, ExecutionId};
use orders::{Execution, Scope, Status};

use super::recovery::{about, ask};
use super::{ExecutionState, InvalidSaved, Tracked};
use crate::output::{Error, Output, Reason, Refusal};
use crate::recovery::{PendingReport, Query, ReportEnd, ReportOrder, ReportResult, ReportRow, SendState};

/// The findings of one comparison.
struct Findings<'a, O: Output> {
    out: &'a mut O,
    scope: Scope,
    first: Option<Reason>,
}

impl<O: Output> Findings<'_, O> {
    fn add(&mut self, refusal: Refusal) -> Result<(), O::Error> {
        self.first.get_or_insert(refusal.reason);
        self.out.refused(refusal)
    }

    fn row(
        &mut self,
        reason: Reason,
        client_order_id: ClientOrderId,
        execution_id: Option<ExecutionId>,
    ) -> Result<(), O::Error> {
        self.add(Refusal {
            reason,
            scope: Some(self.scope),
            command_id: None,
            client_order_id: Some(client_order_id),
            execution_id,
        })
    }
}

impl ExecutionState {
    /// The report being staged.
    #[must_use]
    pub fn report(&self) -> Option<PendingReport> {
        self.report
    }

    /// The staged order rows of that report.
    pub fn report_orders(&self) -> impl ExactSizeIterator<Item = &ReportOrder> {
        self.report_orders.iter()
    }

    /// The staged execution rows of that report.
    pub fn report_executions(&self) -> impl ExactSizeIterator<Item = &Execution> {
        self.report_executions.iter()
    }

    /// The most rows of one report it stages.
    #[must_use]
    pub fn report_capacity(&self) -> usize {
        self.report_rows
    }

    /// Starts a report of `scope`: records a [`Query::Report`] for the open orders and the
    /// executions the ledger still remembers. A report already being staged ends as
    /// `Incomplete`. `request_id` must be new.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn reconcile<O: Output>(
        &mut self,
        request_id: CommandId,
        scope: Scope,
        now: Timestamp,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        if let Some(earlier) = self.report {
            out.reconciled(earlier.request_id, ReportResult::Incomplete)
                .map_err(Error::Output)?;
        }
        self.clear_report();
        self.report = Some(PendingReport {
            request_id,
            scope,
            received: 0,
            overflowed: false,
        });
        let retention = i64::try_from(self.retention.as_nanos()).unwrap_or(i64::MAX);
        out.query(Query::Report {
            scope,
            request_id,
            since: Timestamp::from_unix_nanos(now.unix_nanos().saturating_sub(retention)),
        })
        .map_err(Error::Output)
    }

    /// Takes one row of the report `request_id`. `None` is a row execution does not compare,
    /// which still counts. A row of any other report is ignored.
    pub fn report_row(&mut self, request_id: CommandId, scope: Scope, row: Option<ReportRow>) {
        let staged = self
            .report_orders
            .len()
            .saturating_add(self.report_executions.len());
        let Some(report) = self
            .report
            .as_mut()
            .filter(|report| report.request_id == request_id && report.scope == scope)
        else {
            return;
        };
        report.received = report.received.saturating_add(1);
        match row {
            None => {}
            Some(_) if staged >= self.report_rows => report.overflowed = true,
            Some(ReportRow::Order(order)) => self.report_orders.push(order),
            Some(ReportRow::Execution(execution)) => self.report_executions.push(execution),
        }
    }

    /// Ends the report `request_id` and compares it both ways. Every difference is refused with
    /// its ids, and one halt of the account is asked for if there is any. A working order that a
    /// complete report does not list, and every command whose outcome is unknown, are also asked
    /// about again. No order changes. The end of any other report is ignored.
    ///
    /// The output must take one refusal for every row and every order of the account.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn report_end<O: Output>(
        &mut self,
        request_id: CommandId,
        scope: Scope,
        end: ReportEnd,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let Some(report) = self
            .report
            .filter(|report| report.request_id == request_id && report.scope == scope)
        else {
            return Ok(());
        };
        // In place, so that nothing allocates.
        self.report_orders
            .sort_unstable_by_key(|row| (row.client_order_id, row.filled, row.quantity));
        let repeated = self
            .report_orders
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a.client_order_id == b.client_order_id));
        let complete = end.complete && !report.overflowed && report.received == end.rows && !repeated;
        let found = self.compare(scope, complete, out).map_err(Error::Output)?;
        self.clear_report();
        let result = if !complete {
            ReportResult::Incomplete
        } else if found {
            ReportResult::Differs
        } else {
            ReportResult::Agreed
        };
        out.reconciled(request_id, result).map_err(Error::Output)
    }

    /// Replaces the staged report with a saved one. Call it after [`Self::restore`], which
    /// leaves no report.
    ///
    /// # Errors
    /// [`InvalidSaved`]; discard the partition.
    pub fn restore_report(
        &mut self,
        report: Option<PendingReport>,
        orders: impl IntoIterator<Item = ReportOrder>,
        executions: impl IntoIterator<Item = Execution>,
    ) -> Result<(), InvalidSaved> {
        self.clear_report();
        self.report = report;
        let rows = orders
            .into_iter()
            .map(ReportRow::Order)
            .chain(executions.into_iter().map(ReportRow::Execution));
        for row in rows {
            let staged = self
                .report_orders
                .len()
                .saturating_add(self.report_executions.len());
            if report.is_none() || staged >= self.report_rows {
                return Err(InvalidSaved);
            }
            match row {
                ReportRow::Order(order) => self.report_orders.push(order),
                ReportRow::Execution(execution) => self.report_executions.push(execution),
            }
        }
        Ok(())
    }

    pub(super) fn clear_report(&mut self) {
        self.report = None;
        self.report_orders.clear();
        self.report_executions.clear();
    }

    /// Whether anything differed. `report_orders` is in client order id order.
    fn compare<O: Output>(&self, scope: Scope, complete: bool, out: &mut O) -> Result<bool, O::Error> {
        let mut findings = Findings {
            out,
            scope,
            first: None,
        };
        for row in &self.report_orders {
            let reason = match self.order(&row.client_order_id) {
                Some(tracked) if tracked.order.scope() == scope => {
                    (!agrees(tracked, row)).then_some(Reason::OrderContradiction)
                }
                _ => Some(Reason::UnknownOrder),
            };
            if let Some(reason) = reason {
                findings.row(reason, row.client_order_id, None)?;
            }
        }
        for execution in &self.report_executions {
            let held = self.ledger.get(&scope, &execution.fill.execution_id);
            let reason = match held {
                _ if execution.scope != scope => Some(Reason::OrderContradiction),
                None => Some(Reason::OrderContradiction),
                Some(held) => (held != execution).then_some(Reason::DuplicateConflict),
            };
            if let Some(reason) = reason {
                findings.row(
                    reason,
                    execution.client_order_id,
                    Some(execution.fill.execution_id),
                )?;
            }
        }
        for tracked in self
            .orders
            .iter()
            .filter(|tracked| tracked.order.scope() == scope)
        {
            let listed = self
                .report_orders
                .binary_search_by(|row| row.client_order_id.cmp(tracked.id()))
                .is_ok();
            let working = matches!(tracked.order.status(), Status::Working | Status::PartiallyFilled);
            if complete
                && working
                && !listed
                && let Some(place) = tracked.place
            {
                findings.add(about(tracked, place.command_id, Reason::OrderContradiction))?;
                ask(findings.out, tracked, place.command_id)?;
            }
            let place = tracked
                .place
                .filter(|place| matches!(place.send, SendState::Unknown { .. }))
                .map(|place| place.command_id);
            let cancel = tracked
                .cancel
                .filter(|cancel| matches!(cancel.send, SendState::Unknown { .. }))
                .map(|cancel| cancel.command_id)
                .filter(|id| tracked.order.unresolved().all(|held| held != *id));
            for command_id in place.into_iter().chain(cancel).chain(tracked.order.unresolved()) {
                findings.add(about(tracked, command_id, Reason::DeliveryUnknown))?;
                ask(findings.out, tracked, command_id)?;
            }
        }
        match findings.first {
            Some(reason) => findings.out.hold(scope, reason).map(|()| true),
            None => Ok(false),
        }
    }
}

/// Whether an order listed as open is open here with the same terms and fills.
fn agrees(tracked: &Tracked, row: &ReportOrder) -> bool {
    let order = &tracked.order;
    let open = matches!(
        order.status(),
        Status::PendingNew | Status::Working | Status::PartiallyFilled
    );
    open && order.quantity() == row.quantity && order.filled() == row.filled && order.phase() == row.phase
}
