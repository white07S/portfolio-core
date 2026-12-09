#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! Scripted faults, one test per action, at the level of the matching core. The numbers are
//! made up and the expectations worked out by hand.

#![allow(dead_code, reason = "helpers shared in spirit with the fill fixtures")]

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, OrderSide, RejectCode};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use market_data::{Bar, Header, Quote, SourceTag};
use money::{Currency, Price, Quantity, Size};
use orders::{CancelOrder, Command, CommandOutcome, ModifyOrder, OrderEvent, PlaceOrder, Scope};
use rust_decimal::Decimal;
use sim_venue::{Action, Config, FeeSchedule, FeeTiming, Match, Report, Script, SimVenue, Timed};
/// A schedule that charges nothing, for tests that are not about fees.
fn no_fees() -> FeeSchedule {
    FeeSchedule::new(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, FeeTiming::WithFill).unwrap()
}

use OrderSide::{Buy, Sell};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}
fn px(s: &str) -> Price {
    Price::from_decimal(d(s)).unwrap()
}
fn qty(s: &str) -> Quantity {
    Quantity::from_decimal(d(s)).unwrap()
}

const T0_MS: i64 = 1_700_000_000_000;
fn t(seconds: u64) -> Timestamp {
    Timestamp::from_unix_millis(T0_MS).plus(Duration::from_secs(seconds))
}
fn instrument() -> InstrumentId {
    InstrumentId::new("EXAMPLE").unwrap()
}
fn continuous() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase: ExecutionPhase::Continuous,
    }
}
fn auction(session: u64) -> PhaseId {
    PhaseId {
        session: SessionId::new(session),
        occurrence: 1,
        phase: ExecutionPhase::ClosingAuction,
    }
}

/// Tick 0.01, lot 1, participation one half.
fn venue() -> SimVenue {
    let spec = InstrumentSpec::new(
        d("0.01"),
        d("1"),
        d("0"),
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap();
    let scope = Scope::new("example-venue", "ACC-0001").unwrap();
    SimVenue::new(Config::new(scope, instrument(), spec, d("0.5"), no_fees()).unwrap())
}

fn header() -> Header {
    Header::new(instrument(), SourceTag::new(1), t(0), t(0))
}

fn quote(bid: Option<(&str, &str)>, ask: Option<(&str, &str)>) -> Quote {
    let side = |s: Option<(&str, &str)>| s.map(|(p, q)| (px(p), qty(q)));
    Quote::new(header(), side(bid), side(ask))
}

/// A bar that opens `open_s` seconds after t0 and lasts a minute.
fn bar(open_s: u64, ohlc: [&str; 4], volume: &str) -> (Timestamp, Bar) {
    let [o, h, l, c] = ohlc;
    let b = Bar::new(
        header(),
        t(open_s),
        px(o),
        px(h),
        px(l),
        px(c),
        Size::from_decimal(d(volume)).unwrap(),
    );
    (t(open_s + 60), b)
}

fn place(n: u32, side: OrderSide, q: &str, limit: &str, phase: PhaseId, deadline_s: u64) -> Command {
    Command::Place(PlaceOrder::new(
        CommandId::new(format!("cmd-{n}")).unwrap(),
        ClientOrderId::new(format!("ord-{n}")).unwrap(),
        Scope::new("example-venue", "ACC-0001").unwrap(),
        instrument(),
        side,
        qty(q),
        Some(px(limit)),
        phase,
        t(deadline_s).unix_millis(),
    ))
}

fn id(n: u32) -> ClientOrderId {
    ClientOrderId::new(format!("ord-{n}")).unwrap()
}

fn cancel(n: u32, order: u32) -> Command {
    Command::Cancel(CancelOrder::new(
        CommandId::new(format!("cmd-{n}")).unwrap(),
        id(order),
        t(3_600).unix_millis(),
    ))
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// A venue showing 10 for sale at 25.01 and 10 bid at 25.00, scripted with `script`.
fn scripted(script: Script) -> SimVenue {
    let mut venue = venue();
    venue
        .on_quote(t(0), &quote(Some(("25.00", "10")), Some(("25.01", "10"))))
        .unwrap();
    venue.script(script);
    venue
}

fn executions(reports: &[Timed]) -> Vec<(u64, String, String)> {
    reports
        .iter()
        .filter_map(|r| match &r.report {
            Report::Execution(e) => Some((
                r.at.unix_millis().checked_sub(T0_MS).unwrap().try_into().unwrap(),
                e.fill.execution_id.to_string(),
                e.fill.quantity.to_decimal().to_string(),
            )),
            _ => None,
        })
        .collect()
}

fn is_ack(report: &Report) -> bool {
    matches!(
        report,
        Report::Order {
            event: OrderEvent::Acknowledged,
            ..
        }
    )
}

#[test]
fn an_entry_matches_a_command_by_number_or_by_order_and_fires_once() {
    let script = Script::new()
        .on(Match::Command(2), Action::Reject(RejectCode::NotPermitted))
        .on(Match::Order(id(3)), Action::Reject(RejectCode::Other));
    let mut venue = scripted(script);
    let take = |venue: &mut SimVenue, n| {
        venue
            .on_command(t(1), place(n, Buy, "1", "25.00", continuous(), 3_600))
            .unwrap()
            .outcome
    };
    assert_eq!(take(&mut venue, 1), CommandOutcome::Success);
    assert_eq!(
        take(&mut venue, 2),
        CommandOutcome::Refused {
            code: RejectCode::NotPermitted
        }
    );
    assert_eq!(
        take(&mut venue, 3),
        CommandOutcome::Refused {
            code: RejectCode::Other
        }
    );
    // Both spent: the same order id is free again, and command 4 is not scripted.
    assert_eq!(take(&mut venue, 3), CommandOutcome::Success);
    assert_eq!(take(&mut venue, 4), CommandOutcome::Success);
}

#[test]
fn reject_refuses_at_delivery_and_leaves_nothing_working() {
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::Reject(RejectCode::NotPermitted)));
    let reply = venue
        .on_command(t(1), place(1, Buy, "1", "25.01", continuous(), 3_600))
        .unwrap();
    assert_eq!(
        reply.outcome,
        CommandOutcome::Refused {
            code: RejectCode::NotPermitted
        }
    );
    assert_eq!(reply.reports, []);
    let reply = venue.on_command(t(2), cancel(2, 1)).unwrap();
    assert_eq!(
        reply.outcome,
        CommandOutcome::Refused {
            code: RejectCode::UnknownOrder
        }
    );
}

#[test]
fn unknown_answers_unknown_and_records_whether_the_command_took_effect() {
    let script = Script::new()
        .on(Match::Command(1), Action::Unknown { applied: true })
        .on(Match::Command(2), Action::Unknown { applied: false });
    let mut venue = scripted(script);
    let first = venue
        .on_command(t(1), place(1, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert_eq!(first.outcome, CommandOutcome::Unknown);
    assert!(first.reports.iter().any(|r| is_ack(&r.report)));
    let second = venue
        .on_command(t(1), place(2, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert_eq!(second.outcome, CommandOutcome::Unknown);
    assert_eq!(second.reports, []);
    assert_eq!(venue.applied(&CommandId::new("cmd-1").unwrap()), Some(true));
    assert_eq!(venue.applied(&CommandId::new("cmd-2").unwrap()), Some(false));
    assert_eq!(venue.applied(&CommandId::new("cmd-9").unwrap()), None);
    // The second never took effect, so the same command is a first send.
    let again = venue
        .on_command(t(2), place(2, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert_eq!(again.outcome, CommandOutcome::Success);
}

#[test]
fn delay_shifts_the_reports_of_that_command_only() {
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::Delay(secs(10))));
    let slow = venue
        .on_command(t(1), place(1, Buy, "1", "25.01", continuous(), 3_600))
        .unwrap();
    assert_eq!(slow.outcome, CommandOutcome::Success);
    assert!(slow.reports.iter().all(|r| r.at == t(11)), "{:?}", slow.reports);
    let fast = venue
        .on_command(t(1), place(2, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert!(fast.reports.iter().all(|r| r.at == t(1)));
}

fn quantities(reports: &[Timed]) -> Vec<String> {
    executions(reports).into_iter().map(|(_, _, q)| q).collect()
}

#[test]
fn partial_fills_cut_the_fills_in_the_listed_sizes() {
    let sizes = vec![qty("2"), qty("5")];
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::PartialFills(sizes)));
    let reply = venue
        .on_command(t(1), place(1, Buy, "8", "25.01", continuous(), 3_600))
        .unwrap();
    assert_eq!(quantities(&reply.reports), ["2", "5", "1"]);
}

#[test]
fn a_size_that_does_not_fit_the_fill_carries_over_to_the_next() {
    let mut venue = venue();
    venue.script(Script::new().on(Match::Command(1), Action::PartialFills(vec![qty("4")])));
    venue.on_quote(t(0), &quote(None, Some(("25.01", "3")))).unwrap();
    let reply = venue
        .on_command(t(1), place(1, Buy, "8", "25.01", continuous(), 3_600))
        .unwrap();
    assert_eq!(quantities(&reply.reports), ["3"]);
    let later = venue.on_quote(t(2), &quote(None, Some(("25.01", "5")))).unwrap();
    assert_eq!(quantities(&later), ["1", "4"]);
}

#[test]
fn duplicate_repeats_the_execution_identically_and_later() {
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::Duplicate(secs(5))));
    let reply = venue
        .on_command(t(1), place(1, Buy, "2", "25.01", continuous(), 3_600))
        .unwrap();
    let both = executions(&reply.reports);
    assert_eq!(both.len(), 2);
    assert_eq!(
        (both[0].1.as_str(), both[0].2.as_str()),
        (both[1].1.as_str(), both[1].2.as_str())
    );
    assert_eq!((both[0].0, both[1].0), (1_000, 6_000));
    // One fee: the repeat is the venue repeating itself, not another charge.
    assert_eq!(
        reply
            .reports
            .iter()
            .filter(|r| matches!(r.report, Report::Fee(_)))
            .count(),
        1
    );
}

#[test]
fn conflict_reuses_the_execution_id_for_one_lot_more() {
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::Conflict(secs(5))));
    let reply = venue
        .on_command(t(1), place(1, Buy, "2", "25.01", continuous(), 3_600))
        .unwrap();
    let both = executions(&reply.reports);
    assert_eq!(both[0].1, both[1].1);
    assert_eq!((both[0].2.as_str(), both[1].2.as_str()), ("2", "3"));
}

#[test]
fn fee_before_fill_makes_the_fee_visible_first() {
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::FeeBeforeFill(secs(3))));
    let reply = venue
        .on_command(t(1), place(1, Buy, "2", "25.01", continuous(), 3_600))
        .unwrap();
    let fee = reply
        .reports
        .iter()
        .find(|r| matches!(r.report, Report::Fee(_)))
        .unwrap();
    assert_eq!(fee.at, t(1));
    assert_eq!(executions(&reply.reports)[0].0, 4_000);
    // Only the order it was armed for, and only once.
    let next = venue
        .on_command(t(1), place(2, Buy, "2", "25.01", continuous(), 3_600))
        .unwrap();
    assert_eq!(executions(&next.reports)[0].0, 1_000);
}

#[test]
fn disconnect_reports_the_loss_keeps_what_happens_in_between_and_recovers() {
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::Disconnect(secs(10))));
    let reply = venue
        .on_command(t(1), place(1, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert_eq!(reply.outcome, CommandOutcome::Success);
    let down = |connected| Report::Session { connected };
    let seen: Vec<_> = reply.reports.iter().map(|r| (r.at, r.report.clone())).collect();
    assert_eq!(seen, [(t(1), down(false)), (t(11), down(true))]);
    // The acknowledgement was lost, and so is a fill while the link is down.
    assert_eq!(venue.lost().len(), 1);
    assert!(is_ack(&venue.lost()[0].report));
    let during = venue.on_quote(t(5), &quote(None, Some(("25.00", "10")))).unwrap();
    assert_eq!(during, []);
    assert_eq!(venue.lost().len(), 3);
    // After it, facts flow again.
    let after = venue
        .on_command(t(12), place(2, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert!(after.reports.iter().any(|r| is_ack(&r.report)));
}

#[test]
fn cancel_race_fills_the_order_at_its_limit_and_refuses_the_cancel() {
    let mut venue = scripted(Script::new().on(Match::Command(2), Action::CancelRace));
    venue
        .on_command(t(1), place(1, Sell, "3", "25.50", continuous(), 3_600))
        .unwrap();
    let reply = venue.on_command(t(2), cancel(2, 1)).unwrap();
    assert_eq!(
        reply.outcome,
        CommandOutcome::Refused {
            code: RejectCode::TooLate
        }
    );
    assert_eq!(quantities(&reply.reports), ["3"]);
    assert!(reply.reports.iter().all(|r| !matches!(
        r.report,
        Report::Order {
            event: OrderEvent::Cancelled,
            ..
        }
    )));
    // The race does nothing to a command that is not a cancel of a working order.
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::CancelRace));
    let reply = venue
        .on_command(t(1), place(1, Sell, "3", "25.50", continuous(), 3_600))
        .unwrap();
    assert_eq!(quantities(&reply.reports), Vec::<String>::new());
}

fn requote(n: u32, order: u32, limit: &str) -> Command {
    Command::Modify(
        ModifyOrder::new(
            CommandId::new(format!("cmd-{n}")).unwrap(),
            id(order),
            None,
            Some(px(limit)),
            continuous(),
            t(3_600).unix_millis(),
        )
        .unwrap(),
    )
}

#[test]
fn a_disconnect_takes_back_reports_already_handed_out_for_later() {
    let script = Script::new()
        .on(Match::Command(1), Action::Delay(secs(5)))
        .on(Match::Command(2), Action::Disconnect(secs(10)));
    let mut venue = scripted(script);
    let first = venue
        .on_command(t(1), place(1, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert!(first.reports.iter().any(|r| is_ack(&r.report) && r.at == t(6)));
    venue
        .on_command(t(1), place(2, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert!(venue.lost().iter().any(|r| is_ack(&r.report) && r.at == t(6)));
}

#[test]
fn unknown_records_that_a_refused_command_did_not_take_effect() {
    let mut venue = scripted(Script::new().on(Match::Command(1), Action::Unknown { applied: true }));
    // The deadline has passed, so no order is made.
    let reply = venue
        .on_command(t(5), place(1, Buy, "1", "25.00", continuous(), 1))
        .unwrap();
    assert_eq!(reply.outcome, CommandOutcome::Unknown);
    assert_eq!(venue.applied(&CommandId::new("cmd-1").unwrap()), Some(false));
}

#[test]
fn a_later_action_keeps_the_fill_fault_armed_earlier() {
    let script = Script::new()
        .on(Match::Command(2), Action::Duplicate(secs(5)))
        .on(Match::Command(3), Action::Delay(secs(1)));
    let mut venue = scripted(script);
    venue
        .on_command(t(1), place(1, Buy, "2", "25.00", continuous(), 3_600))
        .unwrap();
    venue.on_command(t(2), requote(2, 1, "25.00")).unwrap();
    venue.on_command(t(3), requote(3, 1, "25.00")).unwrap();
    let fills = venue.on_quote(t(4), &quote(None, Some(("25.00", "10")))).unwrap();
    assert_eq!(executions(&fills).len(), 2);
}

#[test]
fn a_place_is_matched_by_its_number_among_places() {
    let script = Script::new().on(Match::Place(2), Action::Reject(RejectCode::Other));
    let mut venue = scripted(script);
    venue
        .on_command(t(1), place(1, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    let between = venue.on_command(t(1), cancel(2, 1)).unwrap();
    assert_eq!(between.outcome, CommandOutcome::Success);
    let second = venue
        .on_command(t(1), place(3, Buy, "1", "25.00", continuous(), 3_600))
        .unwrap();
    assert_eq!(
        second.outcome,
        CommandOutcome::Refused {
            code: RejectCode::Other
        }
    );
}
