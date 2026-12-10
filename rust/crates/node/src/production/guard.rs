//! The production chain's dispatch guard.

use std::sync::Arc;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId};
use controls_engine::{DecisionCode, Market};
use execution_engine::{ExecutionState, SendState, Tracked};
use orders::{Order, PlaceOrder};
use risk_engine::Owner;

use super::ProductionChain;
use crate::{Code, CommandData, DispatchGuard, Eligibility, Views};

/// [`crate::Production`]'s last check of a committed command, made by
/// [`crate::Production::dispatch_guard`].
///
/// A cancel goes if the partition still holds it as staged and its deadline has not passed.
/// Nothing else holds it back: not a hold, an approval, a stale price or the stop latch.
///
/// A place goes only if all of this still stands: no stop latch; the order exactly as staged;
/// its deadline; the reservation, rule version, instrument revision and book revision it was
/// cleared with; no restriction since; the holds, the calendar's coverage, the phase's entry
/// interval and cut-off and the reference price; and its approval or activation.
///
/// Only the chain makes one, so it reads the chain's own calendar and rules:
///
/// ```compile_fail,E0451
/// fn forge(calendar: std::sync::Arc<timers::Calendar>) -> node::ProductionGuard {
///     node::ProductionGuard { calendar, rule_version: 1 }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ProductionGuard {
    calendar: Arc<timers::Calendar>,
    rule_version: u32,
}

impl ProductionGuard {
    pub(super) fn new(calendar: Arc<timers::Calendar>, rule_version: u32) -> Self {
        Self {
            calendar,
            rule_version,
        }
    }

    fn place(
        &self,
        place: &PlaceOrder,
        views: Views<'_, ProductionChain>,
        now: Timestamp,
        stop_latch: bool,
    ) -> Result<(), Code> {
        if stop_latch {
            return Err(Code::IngressGap);
        }
        let tracked = staged(
            views.execution.get(),
            place.client_order_id,
            place.command_id,
            place.deadline_ms,
            now,
        )?;
        // Untouched since it was staged: the same terms, no fill and no venue fact.
        if tracked.order().to_record() != Order::new(place).to_record() {
            return Err(Code::StaleClearance);
        }
        let clearance = tracked.clearance();
        let reserved = views
            .risk
            .get()
            .reservation(place.client_order_id)
            .is_some_and(|held| held.generation() == clearance.generation && !held.modify_pending());
        let data = views.data.get();
        if !reserved
            || clearance.rule_version != self.rule_version
            || data.revision(&place.instrument) != Some(clearance.reference_revision)
            || views.portfolio.get().revision(&place.scope) != Some(clearance.book_revision)
        {
            return Err(Code::StaleClearance);
        }
        let owner = Owner {
            account: place.scope,
            strategy: clearance.strategy,
            instrument: place.instrument,
        };
        let controls = views.controls.get();
        let market = Market {
            calendar: &self.calendar,
            data,
        };
        controls
            .permission(&owner, place.phase, market, now)
            .map_err(|refused| unpermitted(refused.evidence.decision))?;
        if controls.restricted_since(&owner, clearance.epoch)
            || controls
                .approval_lapsed(&owner, place.client_order_id, clearance.generation, now)
                .is_some()
        {
            return Err(Code::StaleClearance);
        }
        Ok(())
    }
}

/// The code of a permission controls no longer gives.
fn unpermitted(decision: DecisionCode) -> Code {
    if decision == DecisionCode::CalendarUnavailable {
        Code::CalendarUnavailable
    } else if decision == DecisionCode::DataUnusable {
        Code::StaleData
    } else {
        Code::TradingHalted
    }
}

/// The order whose command `command_id` is committed, unsent and within its deadline.
fn staged(
    execution: &ExecutionState,
    client_order_id: ClientOrderId,
    command_id: CommandId,
    deadline_ms: i64,
    now: Timestamp,
) -> Result<&Tracked, Code> {
    let tracked = execution.order(&client_order_id).ok_or(Code::StaleClearance)?;
    let unsent = [tracked.place(), tracked.cancel(), tracked.former_cancel()]
        .into_iter()
        .flatten()
        .any(|issued| {
            issued.command_id == command_id
                && issued.deadline_ms == deadline_ms
                && issued.send == SendState::Staged
        });
    if !unsent {
        return Err(Code::StaleClearance);
    }
    if now.unix_nanos().div_euclid(1_000_000) >= deadline_ms {
        return Err(Code::CommandExpired);
    }
    Ok(tracked)
}

impl DispatchGuard<ProductionChain> for ProductionGuard {
    fn check(
        &self,
        command: &CommandData,
        views: Views<'_, ProductionChain>,
        now: Timestamp,
        stop_latch: bool,
    ) -> Eligibility {
        let (command_id, checked) = match orders::Command::from(command.clone()) {
            orders::Command::Place(place) => (place.command_id, self.place(&place, views, now, stop_latch)),
            orders::Command::Cancel(cancel) => (
                cancel.command_id,
                staged(
                    views.execution.get(),
                    cancel.client_order_id,
                    cancel.command_id,
                    cancel.deadline_ms,
                    now,
                )
                .map(drop),
            ),
            // The node records no modify.
            orders::Command::Modify(modify) => (modify.command_id, Err(Code::UnsupportedIntent)),
        };
        match checked {
            Ok(()) => Eligibility::Eligible,
            Err(code) => Eligibility::NeedsDisposition { code, command_id },
        }
    }
}
