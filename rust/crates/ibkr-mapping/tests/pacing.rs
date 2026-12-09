#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "a test fails by panicking"
)]

//! The pacing limits with time passed in; no test sleeps.

use std::time::Duration;

use ibkr_mapping::pacing::{Limit, Pacer};

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn the_seventh_request_in_two_seconds_waits_for_the_oldest_to_age_out() {
    let mut p = Pacer::historical();
    for i in 0..6 {
        assert_eq!(p.admit(s(0), &format!("k{i}")), Ok(()));
    }
    assert_eq!(
        p.admit(Duration::from_millis(500), "k7"),
        Err(Duration::from_millis(1500))
    );
    assert_eq!(p.admit(s(2), "k7"), Ok(()));
}

#[test]
fn an_identical_request_waits_fifteen_seconds() {
    let mut p = Pacer::historical();
    assert_eq!(p.admit(s(0), "a"), Ok(()));
    assert_eq!(p.admit(s(5), "a"), Err(s(10)));
    assert_eq!(p.admit(s(5), "b"), Ok(()), "another request is not held back");
    assert_eq!(p.admit(s(15), "a"), Ok(()));
}

#[test]
fn sixty_in_ten_minutes() {
    let mut p = Pacer::historical();
    for i in 0..60u64 {
        assert_eq!(p.admit(s(i * 3), &format!("k{i}")), Ok(()), "request {i}");
    }
    // 60 requests in 177 s: the next waits until the first is 600 s old.
    assert_eq!(p.admit(s(180), "next"), Err(s(420)));
}

#[test]
fn a_slow_call_does_not_shorten_the_gap_between_sent_requests() {
    let mut p = Pacer::historical();
    assert_eq!(p.admit(s(0), "a"), Ok(()));
    // The call took 14 s (connecting); the request left at the end of it, at the latest.
    p.settle(s(14), "a");
    assert_eq!(p.admit(s(15), "a"), Err(s(14)));
    assert_eq!(p.admit(s(29), "a"), Ok(()));
}

#[test]
fn a_refund_gives_the_slot_back() {
    let mut p = Pacer::new(&[Limit { max: 1, per: s(10) }], s(15));
    assert_eq!(p.admit(s(0), "a"), Ok(()));
    p.refund("a");
    assert_eq!(p.admit(s(0), "a"), Ok(()));
}

#[test]
fn a_refused_request_is_not_counted() {
    let mut p = Pacer::new(&[Limit { max: 1, per: s(10) }], Duration::ZERO);
    assert_eq!(p.admit(s(0), "a"), Ok(()));
    assert_eq!(p.admit(s(1), "a"), Err(s(9)));
    assert_eq!(
        p.admit(s(2), "a"),
        Err(s(8)),
        "the wait shrinks: the refusal added nothing"
    );
}

#[test]
fn a_clock_that_steps_back_counts_as_no_time_passed() {
    let mut p = Pacer::historical();
    assert_eq!(p.admit(s(100), "a"), Ok(()));
    assert_eq!(p.admit(s(90), "a"), Err(s(15)));
}
