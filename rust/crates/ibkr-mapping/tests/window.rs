#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "a test fails by panicking"
)]

//! A date range as the one request the broker is asked for.

use connector_wire::data::{ApiError, BarsOf};
use ibkr_mapping::window::{Span, history_window};
use jiff::civil::Date;

fn d(s: &str) -> Date {
    s.parse().unwrap()
}

#[test]
fn ranges_that_round_to_the_same_years_are_one_request() {
    let a = history_window(BarsOf::Trades, d("2025-01-01"), d("2026-01-31"), d("2026-12-06")).unwrap();
    let b = history_window(BarsOf::Trades, d("2025-01-02"), d("2026-01-31"), d("2026-12-06")).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.span, Span::Years(2));
}

#[test]
fn a_short_range_is_asked_in_days() {
    let w = history_window(BarsOf::Trades, d("2026-01-05"), d("2026-01-05"), d("2026-12-06")).unwrap();
    assert_eq!(w.span, Span::Days(2));
    assert_eq!(w.end, Some(d("2026-01-06")));
}

#[test]
fn adjusted_bars_have_no_end_date_and_reach_to_today() {
    let w = history_window(
        BarsOf::AdjustedLast,
        d("2026-01-05"),
        d("2026-01-07"),
        d("2026-01-20"),
    )
    .unwrap();
    assert_eq!(w.end, None);
    // 2026-01-04 to 2026-01-21.
    assert_eq!(w.span, Span::Days(17));
}

#[test]
fn a_range_at_the_edge_of_the_calendar_is_a_bad_request() {
    let r = history_window(BarsOf::Trades, Date::MAX, Date::MAX, d("2026-01-20"));
    assert!(matches!(r, Err(ApiError::BadRequest { .. })));
}
