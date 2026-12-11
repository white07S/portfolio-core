//! Order reports: the rows of one request are staged, and compared with the partition when its end
//! marker arrives. A report changes no order's state; only the venue's facts do. A row about an order
//! does restart the time it is held for before it may be reclaimed.

use clock::Timestamp;
use ids::{ClientOrderId, CommandId, ExecutionId};
use orders::{Execution, Scope, Status};

use super::recovery::{about, ask};
use super::{ExecutionState, InvalidSaved, MAX_REPORT_AGREEMENTS, Tracked};
use crate::output::{Error, Output, Reason, Refusal};
use crate::recovery::{
    Comparison, PendingReport, Query, ReportAgreement, ReportEnd, ReportOrder, ReportResult, ReportRow,
    SendState,
};

/// The findings of one turn of a comparison.
struct Findings<'a, O: Output> {
    out: &'a mut O,
    scope: Scope,
    /// A halt was asked for, in this turn or an earlier one.
    differs: bool,
}

impl<O: Output> Findings<'_, O> {
    fn add(&mut self, refusal: Refusal) -> Result<(), O::Error> {
        self.out.refused(refusal)?;
        if !self.differs {
            self.differs = true;
            self.out.hold(self.scope, refusal.reason)?;
        }
        Ok(())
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

    /// The agreement of the latest report of `scope`. None while that report has not ended,
    /// if it ended incomplete or differing, or if none is remembered.
    #[must_use]
    pub fn report_agreement(&self, scope: &Scope) -> Option<ReportAgreement> {
        self.agreements.iter().find(|held| held.scope == *scope).copied()
    }

    /// The agreements remembered, one per account.
    pub fn report_agreements(&self) -> impl ExactSizeIterator<Item = &ReportAgreement> {
        self.agreements.iter()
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
        self.agreements.retain(|held| held.scope != scope);
        self.report = Some(PendingReport {
            request_id,
            scope,
            received: 0,
            overflowed: false,
            requested_at: now,
            comparison: None,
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
    /// which still counts. A row of any other report, or after the end marker, is ignored.
    ///
    /// A row that names an order of `scope` is something taken about it: its retention counts from
    /// `now`, also if the row does not fit.
    pub fn report_row(
        &mut self,
        request_id: CommandId,
        scope: Scope,
        row: Option<ReportRow>,
        now: Timestamp,
    ) {
        let staged = self
            .report_orders
            .len()
            .saturating_add(self.report_executions.len());
        let Some(report) = self.report.as_mut().filter(|report| {
            report.request_id == request_id && report.scope == scope && report.comparison.is_none()
        }) else {
            return;
        };
        report.received = report.received.saturating_add(1);
        let named = match &row {
            None => None,
            Some(ReportRow::Order(order)) => Some(order.client_order_id),
            Some(ReportRow::Execution(execution)) => {
                (execution.scope == scope).then_some(execution.client_order_id)
            }
        };
        match row {
            None => {}
            Some(_) if staged >= self.report_rows => report.overflowed = true,
            Some(ReportRow::Order(order)) => self.report_orders.push(order),
            Some(ReportRow::Execution(execution)) => self.report_executions.push(execution),
        }
        if let Some(at) = named.and_then(|id| self.find(&id).ok())
            && let Some(tracked) = self.orders.get_mut(at)
            && tracked.order.scope() == scope
        {
            tracked.touch(now);
        }
    }

    /// Ends the report `request_id` and begins comparing it both ways. Every difference is
    /// refused with its ids, and one halt of the account is asked for if there is any. A working
    /// order that a complete report does not list, and every command whose outcome is unknown,
    /// are also asked about again. No order changes. The end of any other report, or a second
    /// end, is ignored.
    ///
    /// A report that is not asserted complete, lacks or repeats rows, or whose cutoff is before
    /// the time it was asked for, is `Incomplete`: nothing is concluded from absence.
    ///
    /// One turn compares at most `execution.capacity.report_step` rows and orders. If more
    /// remain, [`Output::report_pending`] says so: call [`Self::report_continue`] in a later
    /// turn. The result is emitted only once everything has been compared.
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
        let Some(mut report) = self.report.filter(|report| {
            report.request_id == request_id && report.scope == scope && report.comparison.is_none()
        }) else {
            return Ok(());
        };
        // In place, so that nothing allocates.
        self.report_orders
            .sort_unstable_by_key(|row| (row.client_order_id, row.filled, row.quantity));
        let repeated = self
            .report_orders
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a.client_order_id == b.client_order_id));
        report.comparison = Some(Comparison {
            complete: end.complete
                && end.cutoff >= report.requested_at
                && !report.overflowed
                && report.received == end.rows
                && !repeated,
            cutoff: end.cutoff,
            issued: self.issued,
            rows: 0,
            after: None,
            differs: false,
        });
        self.report = Some(report);
        self.report_continue(request_id, scope, out)
    }

    /// Compares the next part of an ended report. Anything else is ignored.
    ///
    /// # Errors
    /// [`Error`]; discard the turn.
    pub fn report_continue<O: Output>(
        &mut self,
        request_id: CommandId,
        scope: Scope,
        out: &mut O,
    ) -> Result<(), Error<O::Error>> {
        let Some(mut report) = self
            .report
            .filter(|report| report.request_id == request_id && report.scope == scope)
        else {
            return Ok(());
        };
        let Some(mut cursor) = report.comparison else {
            return Ok(());
        };
        if !self.compare(scope, &mut cursor, out).map_err(Error::Output)? {
            report.comparison = Some(cursor);
            self.report = Some(report);
            return out.report_pending(request_id, scope).map_err(Error::Output);
        }
        self.clear_report();
        let result = if !cursor.complete {
            ReportResult::Incomplete
        } else if cursor.differs {
            ReportResult::Differs
        } else {
            ReportResult::Agreed
        };
        if result == ReportResult::Agreed {
            self.remember(ReportAgreement {
                scope,
                request_id,
                requested_at: report.requested_at,
                cutoff: cursor.cutoff,
            });
        }
        out.reconciled(request_id, result).map_err(Error::Output)
    }

    /// Keeps `agreement`. A full table forgets the one asked for longest ago, whose account
    /// then has none.
    fn remember(&mut self, agreement: ReportAgreement) {
        if self.agreements.len() >= MAX_REPORT_AGREEMENTS
            && let Some(oldest) = self
                .agreements
                .iter()
                .enumerate()
                .min_by_key(|(_, held)| held.requested_at)
                .map(|(at, _)| at)
        {
            self.agreements.remove(oldest);
        }
        self.agreements.push(agreement);
    }

    /// Replaces the remembered agreements with saved ones. Call it after [`Self::restore`],
    /// which leaves none.
    ///
    /// # Errors
    /// [`InvalidSaved`] for more than [`MAX_REPORT_AGREEMENTS`] or two of one account; discard
    /// the partition.
    pub fn restore_agreements(
        &mut self,
        agreements: impl IntoIterator<Item = ReportAgreement>,
    ) -> Result<(), InvalidSaved> {
        self.agreements.clear();
        for agreement in agreements {
            if self.agreements.len() >= MAX_REPORT_AGREEMENTS
                || self.report_agreement(&agreement.scope).is_some()
            {
                return Err(InvalidSaved);
            }
            self.agreements.push(agreement);
        }
        Ok(())
    }

    /// Replaces the staged report with a saved one. Call it after [`Self::restore`], which
    /// leaves no report. The order rows of a report that is being compared are in client order
    /// id order, as [`Self::report_orders`] gave them.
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
        let cursor = report.and_then(|report| report.comparison);
        if cursor.is_some_and(|cursor| {
            cursor.rows
                > self
                    .report_orders
                    .len()
                    .saturating_add(self.report_executions.len())
                || cursor.issued > self.issued
                || !self.report_orders.is_sorted_by_key(|row| row.client_order_id)
        }) {
            return Err(InvalidSaved);
        }
        Ok(())
    }

    pub(super) fn clear_report(&mut self) {
        self.report = None;
        self.report_orders.clear();
        self.report_executions.clear();
    }

    /// Compares from `cursor` on, at most `report_step` rows and orders, and says whether
    /// nothing remains.
    fn compare<O: Output>(
        &self,
        scope: Scope,
        cursor: &mut Comparison,
        out: &mut O,
    ) -> Result<bool, O::Error> {
        let mut findings = Findings {
            out,
            scope,
            differs: cursor.differs,
        };
        let mut left = self.report_step;
        let orders = self.report_orders.len();
        while left > 0 {
            if let Some(row) = self.report_orders.get(cursor.rows) {
                self.compare_order_row(row, &mut findings)?;
            } else if let Some(execution) = self.report_executions.get(cursor.rows.saturating_sub(orders)) {
                self.compare_execution_row(execution, &mut findings)?;
            } else {
                break;
            }
            cursor.rows = cursor.rows.saturating_add(1);
            left = left.saturating_sub(1);
        }
        let start = cursor.after.map_or(0, |id| match self.find(&id) {
            Ok(at) => at.saturating_add(1),
            Err(at) => at,
        });
        let mut remaining = self
            .orders
            .iter()
            .skip(start)
            .filter(|tracked| tracked.order.scope() == scope)
            .filter(|tracked| {
                tracked
                    .place
                    .is_none_or(|place| !self.not_yet_made(place.command_id, cursor.issued))
            })
            .peekable();
        while left > 0
            && let Some(tracked) = remaining.next()
        {
            self.compare_tracked(tracked, cursor.complete, &mut findings)?;
            cursor.after = Some(*tracked.id());
            left = left.saturating_sub(1);
        }
        cursor.differs = findings.differs;
        let rows = orders.saturating_add(self.report_executions.len());
        Ok(cursor.rows >= rows && remaining.peek().is_none())
    }

    fn compare_order_row<O: Output>(
        &self,
        row: &ReportOrder,
        findings: &mut Findings<'_, O>,
    ) -> Result<(), O::Error> {
        let reason = match self.order(&row.client_order_id) {
            Some(tracked) if tracked.order.scope() == findings.scope => {
                (!agrees(tracked, row)).then_some(Reason::OrderContradiction)
            }
            _ => Some(Reason::UnknownOrder),
        };
        match reason {
            Some(reason) => findings.row(reason, row.client_order_id, None),
            None => Ok(()),
        }
    }

    fn compare_execution_row<O: Output>(
        &self,
        execution: &Execution,
        findings: &mut Findings<'_, O>,
    ) -> Result<(), O::Error> {
        let scope = findings.scope;
        let held = self.ledger.get(&scope, &execution.fill.execution_id);
        let reason = match held {
            _ if execution.scope != scope => Some(Reason::OrderContradiction),
            None => Some(Reason::OrderContradiction),
            Some(held) => (held != execution).then_some(Reason::DuplicateConflict),
        };
        match reason {
            Some(reason) => findings.row(
                reason,
                execution.client_order_id,
                Some(execution.fill.execution_id),
            ),
            None => Ok(()),
        }
    }

    /// What the partition holds that the report should have listed, or cannot settle.
    fn compare_tracked<O: Output>(
        &self,
        tracked: &Tracked,
        complete: bool,
        findings: &mut Findings<'_, O>,
    ) -> Result<(), O::Error> {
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
        // The unresolved ones follow, so each command is asked about once.
        let sent_unknown = [tracked.place, tracked.cancel]
            .into_iter()
            .flatten()
            .filter(|issued| matches!(issued.send, SendState::Unknown { .. }))
            .map(|issued| issued.command_id)
            .filter(|id| !tracked.is_unresolved(*id));
        for command_id in sent_unknown.chain(tracked.order.unresolved()) {
            findings.add(about(tracked, command_id, Reason::DeliveryUnknown))?;
            ask(findings.out, tracked, command_id)?;
        }
        Ok(())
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
