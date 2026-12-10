//! The one historical request a date range becomes: an end date and a duration. The broker is asked
//! in whole days or years, so different ranges can be the same request; the pacing key (identical
//! requests 15 seconds apart) and the call to the broker are both made from this value, never from
//! the caller's dates.

use connector_wire::data::{ApiError, BarsOf};
use jiff::civil::Date;

/// How far back the request reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    Days(i32),
    Years(i32),
}

/// A history request as the broker takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryWindow {
    /// Midnight UTC of this date ends the request; `None` is "now". The broker refuses an end date
    /// for adjusted bars, so those are asked for back from now.
    pub end: Option<Date>,
    pub span: Span,
}

/// Covers `from` to `to` inclusive, with a day to spare at each side: the start is a day early so
/// that a one-day range is not asked for in seconds, the end is the day after `to`. Adjusted bars
/// have no end date: their span reaches from the start to the day after `today` (UTC). The caller
/// drops the bars outside `from..=to` (see [`crate::data::daily_bars`]).
pub fn history_window(of: BarsOf, from: Date, to: Date, today: Date) -> Result<HistoryWindow, ApiError> {
    let bad = |e: jiff::Error| ApiError::BadRequest {
        message: e.to_string(),
    };
    let start = from.yesterday().map_err(bad)?;
    let end = to.tomorrow().map_err(bad)?;
    let reaches = if of == BarsOf::AdjustedLast {
        today.tomorrow().map_err(bad)?.max(end)
    } else {
        end
    };
    let days = start.until(reaches).map_err(bad)?.get_days();
    let span = if days <= 365 {
        Span::Days(days.max(1))
    } else {
        Span::Years(days.saturating_add(364) / 365)
    };
    Ok(HistoryWindow {
        end: (of != BarsOf::AdjustedLast).then_some(end),
        span,
    })
}
