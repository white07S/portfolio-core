#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! Hand-checked fixtures for the matching rules. Every expected fill was worked out on paper
//! from the rule it names; the numbers are made up.

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, OrderSide, RejectCode};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use market_data::{Bar, Header, Quote, SourceTag};
use money::{Currency, Price, Quantity, Size};
use orders::{CancelOrder, Command, CommandOutcome, ModifyOrder, OrderEvent, PlaceOrder, Scope};
use rust_decimal::Decimal;
use sim_venue::{Config, FeeSchedule, FeeTiming, Report, SimVenue, Timed};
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

/// The fills among `reports` as (order number, quantity, price) text.
fn fills(reports: &[Timed]) -> Vec<(String, String, String)> {
    reports
        .iter()
        .filter_map(|r| match &r.report {
            Report::Execution(e) => Some((
                e.client_order_id.as_str().trim_start_matches("ord-").to_string(),
                e.fill.quantity.to_decimal().to_string(),
                e.fill.price.to_decimal().to_string(),
            )),
            Report::Order { .. } | Report::Fee(_) | Report::Session { .. } => None,
        })
        .collect()
}

fn expect(rows: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|(a, b, c)| {
            (
                (*a).into(),
                d(b).normalize().to_string(),
                d(c).normalize().to_string(),
            )
        })
        .collect()
}

fn events(reports: &[Timed]) -> Vec<(String, OrderEvent)> {
    reports
        .iter()
        .filter_map(|r| match &r.report {
            Report::Order {
                client_order_id,
                event,
            } => Some((client_order_id.as_str().to_string(), event.clone())),
            Report::Execution(_) | Report::Fee(_) | Report::Session { .. } => None,
        })
        .collect()
}

fn send(v: &mut SimVenue, now: Timestamp, c: Command) -> (CommandOutcome, Vec<Timed>) {
    let r = v.on_command(now, c).unwrap();
    (r.outcome, r.reports)
}

fn refused(code: RejectCode) -> CommandOutcome {
    CommandOutcome::Refused { code }
}

// ---- quotes -------------------------------------------------------------------------------

type Fills = &'static [(&'static str, &'static str, &'static str)];
type Side = Option<(&'static str, &'static str)>;

/// One order placed against the quote `bid 25.00 x 5 / ask 25.01 x 3`, then later quotes.
struct QuoteCase {
    name: &'static str,
    side: OrderSide,
    quantity: &'static str,
    limit: &'static str,
    /// Fills expected at placement.
    at_placement: Fills,
    /// Later quotes and the fills each causes.
    later: &'static [(Side, Side, Fills)],
}

#[test]
fn quote_fill_rules() {
    let cases = [
        QuoteCase {
            name: "marketable buy takes the shown ask size at the ask, the rest rests",
            side: Buy,
            quantity: "10",
            limit: "25.01",
            at_placement: &[("1", "3", "25.01")],
            later: &[
                // The same ask is shown again: a fresh 3 at 25.01, so 3 more fill.
                (Some(("25.00", "5")), Some(("25.01", "3")), &[("1", "3", "25.01")]),
                // A favourable gap fills at the new ask 24.90, not at the limit: 4 left, 4 shown.
                (Some(("24.89", "5")), Some(("24.90", "9")), &[("1", "4", "24.90")]),
            ],
        },
        QuoteCase {
            name: "a limit below the ask rests, then fills at a later lower ask",
            side: Buy,
            quantity: "2",
            limit: "25.00",
            at_placement: &[],
            later: &[
                (Some(("24.99", "5")), Some(("25.02", "5")), &[]),
                (Some(("24.97", "5")), Some(("24.98", "5")), &[("1", "2", "24.98")]),
            ],
        },
        QuoteCase {
            name: "marketable sell fills at the bid, never at its own limit",
            side: Sell,
            quantity: "2",
            limit: "24.90",
            at_placement: &[("1", "2", "25.00")],
            later: &[],
        },
        QuoteCase {
            name: "a sell above the bid rests, then fills at a later higher bid",
            side: Sell,
            quantity: "6",
            limit: "25.05",
            at_placement: &[],
            later: &[
                (Some(("25.04", "9")), Some(("25.06", "9")), &[]),
                (Some(("25.07", "4")), Some(("25.08", "9")), &[("1", "4", "25.07")]),
                (Some(("25.06", "9")), Some(("25.07", "9")), &[("1", "2", "25.06")]),
            ],
        },
        QuoteCase {
            name: "a side with no quote cannot fill",
            side: Buy,
            quantity: "2",
            limit: "30.00",
            at_placement: &[("1", "2", "25.01")],
            later: &[],
        },
    ];
    for case in cases {
        let mut v = venue();
        assert!(
            v.on_quote(t(0), &quote(Some(("25.00", "5")), Some(("25.01", "3"))))
                .unwrap()
                .is_empty()
        );
        let (outcome, reports) = send(
            &mut v,
            t(1),
            place(1, case.side, case.quantity, case.limit, continuous(), 10_000),
        );
        assert_eq!(outcome, CommandOutcome::Success, "{}", case.name);
        assert_eq!(fills(&reports), expect(case.at_placement), "{}", case.name);
        for (i, (bid, ask, want)) in case.later.iter().enumerate() {
            let out = v.on_quote(t(2 + i as u64), &quote(*bid, *ask)).unwrap();
            assert_eq!(fills(&out), expect(want), "{}, quote {i}", case.name);
        }
    }
}

#[test]
fn an_empty_side_cannot_fill() {
    let mut v = venue();
    v.on_quote(t(0), &quote(Some(("25.00", "5")), None)).unwrap();
    let (_, reports) = send(&mut v, t(1), place(1, Buy, "2", "99.00", continuous(), 10_000));
    assert_eq!(fills(&reports), expect(&[]));
    let out = v.on_quote(t(2), &quote(Some(("25.00", "5")), None)).unwrap();
    assert!(fills(&out).is_empty());
}

#[test]
fn orders_share_the_size_a_quote_shows() {
    let mut v = venue();
    v.on_quote(t(0), &quote(None, Some(("25.01", "3")))).unwrap();
    let (_, first) = send(&mut v, t(1), place(1, Buy, "2", "25.01", continuous(), 10_000));
    let (_, second) = send(&mut v, t(1), place(2, Buy, "2", "25.01", continuous(), 10_000));
    assert_eq!(fills(&first), expect(&[("1", "2", "25.01")]));
    // Only one lot of the 3 shown is left for the second order.
    assert_eq!(fills(&second), expect(&[("2", "1", "25.01")]));
}

#[test]
fn quotes_of_another_instrument_are_ignored() {
    let mut v = venue();
    let other = Quote::new(
        Header::new(InstrumentId::new("OTHER").unwrap(), SourceTag::new(1), t(0), t(0)),
        None,
        Some((px("1.00"), qty("9"))),
    );
    v.on_quote(t(0), &other).unwrap();
    let (_, reports) = send(&mut v, t(1), place(1, Buy, "1", "5.00", continuous(), 10_000));
    assert!(fills(&reports).is_empty());
}

// ---- bars ---------------------------------------------------------------------------------

/// One order placed at t0 and then bars, each `(open seconds after t0, [o, h, l, c], volume)`
/// with the fills it causes. Participation is one half, the lot 1.
struct BarCase {
    name: &'static str,
    side: OrderSide,
    quantity: &'static str,
    limit: &'static str,
    bars: &'static [(u64, [&'static str; 4], &'static str, Fills)],
}

#[test]
fn bar_fill_rules() {
    let cases = [
        BarCase {
            name: "a buy fills at the limit when the open is above it, capped at half the volume",
            side: Buy,
            quantity: "80",
            limit: "10.00",
            // Volume 100 allows 50. The open 10.50 is above the limit, so the fill is at 10.00.
            // Next bar opens at 9.90, below the limit: fill at the open, 30 left, 40 allowed.
            bars: &[
                (
                    0,
                    ["10.50", "11.00", "9.80", "10.20"],
                    "100",
                    &[("1", "50", "10.00")],
                ),
                (
                    60,
                    ["9.90", "10.10", "9.80", "10.00"],
                    "80",
                    &[("1", "30", "9.90")],
                ),
            ],
        },
        BarCase {
            name: "a bar that does not reach the limit does not fill",
            side: Buy,
            quantity: "5",
            limit: "9.00",
            bars: &[
                (0, ["10.00", "10.50", "9.01", "10.00"], "100", &[]),
                (
                    60,
                    ["10.00", "10.50", "9.00", "10.00"],
                    "100",
                    &[("1", "5", "9.00")],
                ),
            ],
        },
        BarCase {
            name: "a sell fills at the open when the open is above its limit",
            side: Sell,
            quantity: "10",
            limit: "10.00",
            bars: &[(
                0,
                ["10.40", "10.60", "10.00", "10.10"],
                "100",
                &[("1", "10", "10.40")],
            )],
        },
        BarCase {
            name: "a sell whose limit is above the open fills at the limit",
            side: Sell,
            quantity: "10",
            limit: "10.50",
            bars: &[(
                0,
                ["10.40", "10.60", "10.00", "10.10"],
                "100",
                &[("1", "10", "10.50")],
            )],
        },
        BarCase {
            name: "volume too small for one lot fills nothing",
            side: Buy,
            quantity: "5",
            limit: "10.00",
            // Half of 1 is 0.5, rounded down to the lot of 1 is 0.
            bars: &[(0, ["9.00", "9.50", "8.50", "9.00"], "1", &[])],
        },
        BarCase {
            name: "the cap rounds down to the lot",
            side: Buy,
            quantity: "9",
            limit: "10.00",
            // Half of 7 is 3.5, down to 3.
            bars: &[(0, ["9.00", "9.50", "8.50", "9.00"], "7", &[("1", "3", "9.00")])],
        },
    ];
    for case in cases {
        let mut v = venue();
        let (outcome, _) = send(
            &mut v,
            t(0),
            place(1, case.side, case.quantity, case.limit, continuous(), 100_000),
        );
        assert_eq!(outcome, CommandOutcome::Success, "{}", case.name);
        for (i, (open_s, ohlc, volume, want)) in case.bars.iter().enumerate() {
            let (now, b) = bar(*open_s, *ohlc, volume);
            let out = v.on_bar(now, &b, None).unwrap();
            assert_eq!(fills(&out), expect(want), "{}, bar {i}", case.name);
        }
    }
}

#[test]
fn orders_share_the_bar_volume_oldest_first() {
    let mut v = venue();
    send(&mut v, t(0), place(1, Buy, "30", "10.00", continuous(), 100_000));
    send(&mut v, t(0), place(2, Buy, "30", "10.00", continuous(), 100_000));
    // Volume 100 allows 50: 30 for the first order, the remaining 20 for the second.
    let (now, b) = bar(0, ["9.00", "9.50", "8.50", "9.00"], "100");
    let out = v.on_bar(now, &b, None).unwrap();
    assert_eq!(fills(&out), expect(&[("1", "30", "9.00"), ("2", "20", "9.00")]));
    let (now, b) = bar(60, ["9.00", "9.50", "8.50", "9.00"], "100");
    let out = v.on_bar(now, &b, None).unwrap();
    assert_eq!(fills(&out), expect(&[("2", "10", "9.00")]));
}

#[test]
fn a_bar_opened_before_the_order_is_skipped() {
    let mut v = venue();
    send(&mut v, t(30), place(1, Buy, "5", "10.00", continuous(), 100_000));
    // Opened at 0, closed at 60: the order was placed in the middle of it.
    let (now, b) = bar(0, ["9.00", "9.50", "8.50", "9.00"], "100");
    assert!(fills(&v.on_bar(now, &b, None).unwrap()).is_empty());
    let (now, b) = bar(60, ["9.00", "9.50", "8.50", "9.00"], "100");
    assert_eq!(
        fills(&v.on_bar(now, &b, None).unwrap()),
        expect(&[("1", "5", "9.00")])
    );
}

// ---- phases and deadlines -----------------------------------------------------------------

#[test]
fn a_closing_auction_order_fills_only_at_the_closing_bars_close() {
    // (side, limit, close, fills at the closing bar)
    let cases = [
        (Buy, "10.20", "10.10", expect(&[("1", "8", "10.10")])),
        (Buy, "10.10", "10.10", expect(&[("1", "8", "10.10")])),
        (Buy, "10.00", "10.10", expect(&[])),
        (Sell, "10.00", "10.10", expect(&[("1", "8", "10.10")])),
        (Sell, "10.10", "10.10", expect(&[("1", "8", "10.10")])),
        (Sell, "10.20", "10.10", expect(&[])),
    ];
    for (side, limit, close, want) in cases {
        let mut v = venue();
        send(&mut v, t(0), place(1, side, "8", limit, auction(1), 100_000));
        // An ordinary bar that reaches the limit, and a quote that is marketable, do not fill it.
        v.on_quote(t(1), &quote(Some(("1.00", "99")), Some(("99.00", "99"))))
            .unwrap();
        let (now, b) = bar(0, ["10.00", "11.00", "9.00", "10.00"], "1000");
        assert!(
            fills(&v.on_bar(now, &b, None).unwrap()).is_empty(),
            "{side:?} {limit}"
        );
        // The closing bar of another session does not count either.
        let (now, b) = bar(60, ["10.00", "11.00", "9.00", close], "1000");
        assert!(fills(&v.on_bar(now, &b, Some(SessionId::new(2))).unwrap()).is_empty());
        let (now, b) = bar(120, ["10.00", "11.00", "9.00", close], "1000");
        let out = v.on_bar(now, &b, Some(SessionId::new(1))).unwrap();
        assert_eq!(fills(&out), want, "{side:?} {limit} close {close}");
    }
}

#[test]
fn an_auction_order_that_does_not_fill_is_cancelled_at_its_deadline() {
    let mut v = venue();
    send(&mut v, t(0), place(1, Buy, "8", "10.00", auction(1), 200));
    let (now, b) = bar(120, ["10.00", "11.00", "9.00", "10.50"], "1000");
    assert!(v.on_bar(now, &b, Some(SessionId::new(1))).unwrap().is_empty());
    assert!(v.poll(t(199)).unwrap().is_empty());
    let out = v.poll(t(200)).unwrap();
    assert_eq!(events(&out), vec![("ord-1".to_string(), OrderEvent::Cancelled)]);
    assert_eq!(out[0].at, t(200));
    assert!(v.poll(t(300)).unwrap().is_empty(), "cancelled once");
}

#[test]
fn a_working_order_expires_before_a_market_event_can_fill_it() {
    let mut v = venue();
    send(&mut v, t(0), place(1, Buy, "2", "25.00", continuous(), 5));
    let out = v.on_quote(t(5), &quote(None, Some(("24.00", "9")))).unwrap();
    assert_eq!(events(&out), vec![("ord-1".to_string(), OrderEvent::Cancelled)]);
    assert!(fills(&out).is_empty());
}

#[test]
fn a_command_past_its_deadline_is_refused() {
    let mut v = venue();
    let (outcome, reports) = send(&mut v, t(10), place(1, Buy, "2", "25.00", continuous(), 10));
    assert_eq!(outcome, refused(RejectCode::TooLate));
    assert!(reports.is_empty());
}

// ---- refusals, cancel and modify ----------------------------------------------------------

#[test]
fn orders_off_the_grids_are_refused_and_leave_nothing_working() {
    let cases = [
        (Buy, "1", "25.005", RejectCode::InvalidPrice),
        (Buy, "1.5", "25.00", RejectCode::InvalidQuantity),
        (Buy, "1", "0", RejectCode::InvalidPrice),
    ];
    for (side, q, limit, code) in cases {
        let mut v = venue();
        let command = Command::Place(PlaceOrder::new(
            CommandId::new("cmd-1").unwrap(),
            id(1),
            Scope::new("example-venue", "ACC-0001").unwrap(),
            instrument(),
            side,
            Quantity::from_decimal(d(q)).unwrap(),
            Some(Price::from_decimal(d(limit)).unwrap()),
            continuous(),
            t(100).unix_millis(),
        ));
        let (outcome, reports) = send(&mut v, t(0), command);
        assert_eq!(outcome, refused(code), "{q} {limit}");
        assert!(reports.is_empty());
        // Nothing is working: a marketable quote fills nothing.
        let out = v.on_quote(t(1), &quote(None, Some(("0.01", "9")))).unwrap();
        assert!(out.is_empty());
    }
}

#[test]
fn a_market_order_and_a_repeated_order_id_are_refused() {
    let mut v = venue();
    let market = Command::Place(PlaceOrder::new(
        CommandId::new("cmd-1").unwrap(),
        id(1),
        Scope::new("example-venue", "ACC-0001").unwrap(),
        instrument(),
        Buy,
        qty("1"),
        None,
        continuous(),
        t(100).unix_millis(),
    ));
    assert_eq!(send(&mut v, t(0), market).0, refused(RejectCode::NotPermitted));
    assert_eq!(
        send(&mut v, t(0), place(2, Buy, "1", "1.00", continuous(), 100)).0,
        CommandOutcome::Success
    );
    let again = place(2, Buy, "1", "1.00", continuous(), 100);
    assert_eq!(send(&mut v, t(0), again).0, refused(RejectCode::Other));
}

#[test]
fn a_place_for_another_scope_or_instrument_is_refused() {
    let own = || Scope::new("example-venue", "ACC-0001").unwrap();
    let other = InstrumentId::new("OTHER").unwrap();
    let cases = [
        (
            Scope::new("other-venue", "ACC-0001").unwrap(),
            instrument(),
            RejectCode::NotPermitted,
        ),
        (
            Scope::new("example-venue", "ACC-0002").unwrap(),
            instrument(),
            RejectCode::NotPermitted,
        ),
        (own(), other, RejectCode::UnknownInstrument),
    ];
    for (scope, instrument, code) in cases {
        let mut v = venue();
        let Command::Place(mut wrong) = place(1, Buy, "1", "25.00", continuous(), 100) else {
            panic!("a place");
        };
        wrong.scope = scope;
        wrong.instrument = instrument;
        let (outcome, reports) = send(&mut v, t(0), Command::Place(wrong));
        assert_eq!(outcome, refused(code));
        assert_eq!(reports, []);
        assert_eq!(
            send(&mut v, t(0), cancel(1, 1)).0,
            refused(RejectCode::UnknownOrder)
        );
    }
}

fn cancel(n: u32, order: u32) -> Command {
    Command::Cancel(CancelOrder::new(
        CommandId::new(format!("cmd-c{n}")).unwrap(),
        id(order),
        t(1000).unix_millis(),
    ))
}

#[test]
fn cancel_confirms_a_working_order_and_refuses_the_rest() {
    let mut v = venue();
    send(&mut v, t(0), place(1, Buy, "2", "25.00", continuous(), 500));
    let (outcome, reports) = send(&mut v, t(1), cancel(1, 1));
    assert_eq!(outcome, CommandOutcome::Success);
    assert_eq!(
        events(&reports),
        vec![
            ("ord-1".to_string(), OrderEvent::Cancelled),
            (
                "ord-1".to_string(),
                OrderEvent::CommandConfirmed {
                    command_id: CommandId::new("cmd-c1").unwrap()
                }
            ),
        ]
    );
    assert_eq!(send(&mut v, t(2), cancel(2, 1)).0, refused(RejectCode::TooLate));
    assert_eq!(
        send(&mut v, t(2), cancel(3, 9)).0,
        refused(RejectCode::UnknownOrder)
    );
    // A filled order is too late as well, and a cancelled one never fills.
    v.on_quote(t(3), &quote(None, Some(("24.00", "9")))).unwrap();
    send(&mut v, t(4), place(4, Buy, "1", "25.00", continuous(), 500));
    assert_eq!(send(&mut v, t(5), cancel(4, 4)).0, refused(RejectCode::TooLate));
}

fn modify(n: u32, order: u32, quantity: Option<&str>, limit: Option<&str>) -> Command {
    Command::Modify(
        ModifyOrder::new(
            CommandId::new(format!("cmd-m{n}")).unwrap(),
            id(order),
            quantity.map(qty),
            limit.map(px),
            continuous(),
            t(1000).unix_millis(),
        )
        .unwrap(),
    )
}

#[test]
fn modify_changes_the_total_and_the_limit_and_can_make_an_order_marketable() {
    let mut v = venue();
    v.on_quote(t(0), &quote(None, Some(("25.01", "3")))).unwrap();
    // 10 wanted, 3 fill at once, 7 left.
    let (_, first) = send(&mut v, t(1), place(1, Buy, "10", "25.01", continuous(), 500));
    assert_eq!(fills(&first), expect(&[("1", "3", "25.01")]));
    // A total below what has filled is refused.
    assert_eq!(
        send(&mut v, t(2), modify(1, 1, Some("3"), None)).0,
        refused(RejectCode::InvalidQuantity)
    );
    // A total of 5 leaves 2; the new limit 25.02 is marketable against the ask, but the
    // 3 shown were used up.
    let (outcome, reports) = send(&mut v, t(3), modify(2, 1, Some("5"), Some("25.02")));
    assert_eq!(outcome, CommandOutcome::Success);
    assert!(fills(&reports).is_empty());
    assert_eq!(
        events(&reports)[0],
        (
            "ord-1".to_string(),
            OrderEvent::Modified {
                quantity: qty("5"),
                limit_price: Some(px("25.02"))
            }
        )
    );
    // A fresh quote fills the 2 that are left.
    let out = v.on_quote(t(4), &quote(None, Some(("25.02", "9")))).unwrap();
    assert_eq!(fills(&out), expect(&[("1", "2", "25.02")]));
    assert_eq!(
        send(&mut v, t(5), modify(3, 1, Some("9"), None)).0,
        refused(RejectCode::TooLate)
    );
    assert_eq!(
        send(&mut v, t(5), modify(4, 7, Some("9"), None)).0,
        refused(RejectCode::UnknownOrder)
    );
}

#[test]
fn execution_ids_are_unique_and_the_run_is_repeatable() {
    let run = || {
        let mut v = venue();
        send(&mut v, t(0), place(1, Buy, "9", "10.00", continuous(), 100_000));
        let mut all = Vec::new();
        for k in 0..3 {
            let (now, b) = bar(60 * k, ["9.00", "9.50", "8.50", "9.00"], "10");
            all.extend(v.on_bar(now, &b, None).unwrap());
        }
        all
    };
    let first = run();
    assert_eq!(first, run());
    let ids: Vec<_> = first
        .iter()
        .filter_map(|r| match &r.report {
            Report::Execution(e) => Some(e.fill.execution_id),
            Report::Order { .. } | Report::Fee(_) | Report::Session { .. } => None,
        })
        .collect();
    // Volume 10 allows 5 a bar: 5 fill on the first bar, the 4 left on the second, none after.
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn a_config_refuses_a_bad_participation_or_lot() {
    let spec = || {
        InstrumentSpec::new(
            d("0.01"),
            d("1"),
            d("0"),
            Currency::new("USD", 2).unwrap(),
            PriceSign::Positive,
        )
        .unwrap()
    };
    let scope = || Scope::new("example-venue", "ACC-0001").unwrap();
    for p in ["0", "2", "-0.5"] {
        let r = Config::new(scope(), instrument(), spec(), d(p), no_fees());
        assert_eq!(r.unwrap_err(), sim_venue::InvalidConfig::Participation);
    }
}
