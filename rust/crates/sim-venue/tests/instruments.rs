#![allow(
    clippy::unwrap_used,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! One venue that trades two instruments: each has its own quotes, bars, grids and
//! participation, and an order is matched only against its own instrument's market.

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, OrderSide, RejectCode};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use market_data::{Bar, Header, Quote, SourceTag};
use money::{Currency, Price, Quantity, Size};
use orders::{CancelOrder, Command, CommandOutcome, ModifyOrder, PlaceOrder, Scope};
use rust_decimal::Decimal;
use sim_venue::{Config, FeeSchedule, FeeTiming, InvalidConfig, Market, Report, SimVenue, Timed};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}
fn px(s: &str) -> Price {
    Price::from_decimal(d(s)).unwrap()
}
fn qty(s: &str) -> Quantity {
    Quantity::from_decimal(d(s)).unwrap()
}
fn t(seconds: u64) -> Timestamp {
    Timestamp::from_unix_millis(1_700_000_000_000).plus(Duration::from_secs(seconds))
}
fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}
fn alpha() -> InstrumentId {
    InstrumentId::new("ALPHA").unwrap()
}
fn beta() -> InstrumentId {
    InstrumentId::new("BETA").unwrap()
}
fn phase() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase: ExecutionPhase::Continuous,
    }
}
fn fees() -> FeeSchedule {
    FeeSchedule::new(d("0.01"), Decimal::ZERO, Decimal::ZERO, FeeTiming::WithFill).unwrap()
}
fn spec(tick: &str, lot: &str, currency: &str) -> InstrumentSpec {
    InstrumentSpec::new(
        d(tick),
        d(lot),
        d("0"),
        Currency::new(currency, 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap()
}

/// ALPHA: tick 0.01, lot 1, USD, all of a bar's volume. BETA: tick 0.05, lot 10, EUR, half.
fn venue() -> SimVenue {
    let markets = vec![
        Market::new(alpha(), spec("0.01", "1", "USD"), d("1")).unwrap(),
        Market::new(beta(), spec("0.05", "10", "EUR"), d("0.5")).unwrap(),
    ];
    SimVenue::new(Config::with_markets(scope(), markets, fees()).unwrap())
}

fn quote(instrument: InstrumentId, bid: (&str, &str), ask: (&str, &str)) -> Quote {
    let header = Header::new(instrument, SourceTag::new(1), t(0), t(0));
    Quote::new(
        header,
        Some((px(bid.0), qty(bid.1))),
        Some((px(ask.0), qty(ask.1))),
    )
}

fn bar(instrument: InstrumentId, ohlc: [&str; 4], volume: &str) -> Bar {
    let [o, h, l, c] = ohlc;
    let header = Header::new(instrument, SourceTag::new(1), t(60), t(60));
    Bar::new(
        header,
        t(0),
        px(o),
        px(h),
        px(l),
        px(c),
        Size::from_decimal(d(volume)).unwrap(),
    )
}

fn place(n: u32, instrument: InstrumentId, side: OrderSide, q: &str, limit: &str) -> Command {
    Command::Place(PlaceOrder::new(
        CommandId::new(format!("cmd-{n}")).unwrap(),
        ClientOrderId::new(format!("ord-{n}")).unwrap(),
        scope(),
        instrument,
        side,
        qty(q),
        Some(px(limit)),
        phase(),
        t(3600).unix_millis(),
    ))
}

fn modify(n: u32, order: &str, quantity: Option<&str>, limit: Option<&str>) -> Command {
    Command::Modify(
        ModifyOrder::new(
            CommandId::new(format!("cmd-m{n}")).unwrap(),
            ClientOrderId::new(order).unwrap(),
            quantity.map(qty),
            limit.map(px),
            phase(),
            t(3600).unix_millis(),
        )
        .unwrap(),
    )
}

/// The executions among `reports` as (order, instrument, quantity, price, currency).
fn fills(reports: &[Timed]) -> Vec<[String; 5]> {
    reports
        .iter()
        .filter_map(|r| match &r.report {
            Report::Execution(e) => Some([
                e.client_order_id.as_str().to_owned(),
                e.instrument.as_str().to_owned(),
                e.fill.quantity.to_decimal().to_string(),
                e.fill.price.to_decimal().to_string(),
                e.currency.code().to_owned(),
            ]),
            _ => None,
        })
        .collect()
}

fn row(order: &str, instrument: &str, quantity: &str, price: &str, currency: &str) -> [String; 5] {
    [order, instrument, quantity, price, currency].map(str::to_owned)
}

#[test]
fn a_quote_fills_only_the_orders_of_its_instrument() {
    let mut v = venue();
    v.on_command(t(1), place(1, alpha(), OrderSide::Buy, "5", "10.00"))
        .unwrap();
    v.on_command(t(1), place(2, beta(), OrderSide::Buy, "20", "20.00"))
        .unwrap();

    // BETA's ask of 9.95 is marketable for ALPHA's resting order too, and must not touch it.
    let reports = v
        .on_quote(t(2), &quote(beta(), ("9.90", "50"), ("9.95", "100")))
        .unwrap();
    assert_eq!(fills(&reports), vec![row("ord-2", "BETA", "20", "9.95", "EUR")]);

    let reports = v
        .on_quote(t(3), &quote(alpha(), ("9.90", "50"), ("9.95", "100")))
        .unwrap();
    assert_eq!(fills(&reports), vec![row("ord-1", "ALPHA", "5", "9.95", "USD")]);
}

#[test]
fn an_order_rests_across_the_marketable_quote_of_the_other_instrument() {
    let mut v = venue();
    v.on_quote(t(1), &quote(alpha(), ("19.90", "50"), ("20.00", "50")))
        .unwrap();
    // Placed below ALPHA's ask, it rests; with no quote of its own, BETA has nothing to fill from.
    let placed = v
        .on_command(t(2), place(1, beta(), OrderSide::Buy, "10", "20.00"))
        .unwrap();
    assert!(fills(&placed.reports).is_empty());
    // ALPHA's quote crosses BETA's limit and is no market for it.
    let reports = v
        .on_quote(t(3), &quote(alpha(), ("9.90", "50"), ("9.95", "50")))
        .unwrap();
    assert!(fills(&reports).is_empty());
    // A BETA quote at its own prices fills it.
    let reports = v
        .on_quote(t(4), &quote(beta(), ("19.90", "50"), ("19.95", "50")))
        .unwrap();
    assert_eq!(fills(&reports), vec![row("ord-1", "BETA", "10", "19.95", "EUR")]);
}

#[test]
fn a_modify_and_a_cancel_use_the_orders_own_instrument() {
    let mut v = venue();
    v.on_quote(t(1), &quote(alpha(), ("9.90", "50"), ("10.00", "50")))
        .unwrap();
    v.on_quote(t(1), &quote(beta(), ("49.90", "50"), ("50.00", "50")))
        .unwrap();
    v.on_command(t(2), place(1, beta(), OrderSide::Buy, "10", "20.00"))
        .unwrap();
    v.on_command(t(2), place(2, beta(), OrderSide::Buy, "10", "20.00"))
        .unwrap();

    // 10.01 and 5 are on ALPHA's grids and off BETA's: the order's instrument decides.
    for modify in [
        modify(1, "ord-1", None, Some("10.01")),
        modify(2, "ord-1", Some("5"), None),
    ] {
        let reply = v.on_command(t(3), modify).unwrap();
        assert!(
            matches!(reply.outcome, CommandOutcome::Refused { .. }),
            "{reply:?}"
        );
    }

    // A price on BETA's grid that BETA's own quote makes marketable fills at once, at BETA's
    // ask; ALPHA's quote of 10.00 does not take part.
    let reply = v
        .on_command(t(4), modify(3, "ord-1", None, Some("50.00")))
        .unwrap();
    assert_eq!(reply.outcome, CommandOutcome::Success);
    assert_eq!(
        fills(&reply.reports),
        vec![row("ord-1", "BETA", "10", "50", "EUR")]
    );

    // A cancel finds the order among those of both instruments.
    let reply = v
        .on_command(
            t(5),
            Command::Cancel(CancelOrder::new(
                CommandId::new("cmd-c").unwrap(),
                ClientOrderId::new("ord-2").unwrap(),
                t(3600).unix_millis(),
            )),
        )
        .unwrap();
    assert_eq!(reply.outcome, CommandOutcome::Success);
    let reports = v
        .on_quote(t(6), &quote(beta(), ("9.90", "50"), ("9.95", "50")))
        .unwrap();
    assert!(fills(&reports).is_empty());
}

#[test]
fn a_quote_shows_its_size_to_its_own_instrument_only() {
    let mut v = venue();
    v.on_quote(t(1), &quote(alpha(), ("9.90", "3"), ("10.00", "3")))
        .unwrap();
    v.on_quote(t(1), &quote(beta(), ("9.90", "100"), ("10.00", "100")))
        .unwrap();
    let (a, b) = (
        v.on_command(t(2), place(1, alpha(), OrderSide::Buy, "5", "10.00"))
            .unwrap(),
        v.on_command(t(2), place(2, beta(), OrderSide::Buy, "50", "10.00"))
            .unwrap(),
    );
    assert_eq!(fills(&a.reports), vec![row("ord-1", "ALPHA", "3", "10", "USD")]);
    assert_eq!(fills(&b.reports), vec![row("ord-2", "BETA", "50", "10", "EUR")]);
}

#[test]
fn bars_use_each_instruments_own_participation() {
    let mut v = venue();
    v.on_command(t(0), place(1, alpha(), OrderSide::Buy, "100", "10.00"))
        .unwrap();
    v.on_command(t(0), place(2, beta(), OrderSide::Buy, "100", "10.00"))
        .unwrap();
    let a = v
        .on_bar(
            t(60),
            &bar(alpha(), ["10.00", "10.50", "9.50", "10.00"], "40"),
            None,
        )
        .unwrap();
    let b = v
        .on_bar(
            t(60),
            &bar(beta(), ["10.00", "10.50", "9.50", "10.00"], "40"),
            None,
        )
        .unwrap();
    // ALPHA takes all of 40; BETA takes half of 40 and the lot of 10 leaves 20.
    assert_eq!(fills(&a), vec![row("ord-1", "ALPHA", "40", "10", "USD")]);
    assert_eq!(fills(&b), vec![row("ord-2", "BETA", "20", "10", "EUR")]);
}

#[test]
fn each_instrument_has_its_own_grids() {
    let mut v = venue();
    // 0.01 is on ALPHA's tick grid and off BETA's; 5 is on ALPHA's lot grid and off BETA's.
    let beta_tick = v
        .on_command(t(1), place(1, beta(), OrderSide::Buy, "10", "10.01"))
        .unwrap();
    let beta_lot = v
        .on_command(t(1), place(2, beta(), OrderSide::Buy, "5", "10.00"))
        .unwrap();
    let alpha_ok = v
        .on_command(t(1), place(3, alpha(), OrderSide::Buy, "5", "10.01"))
        .unwrap();
    assert_eq!(
        beta_tick.outcome,
        CommandOutcome::Refused {
            code: RejectCode::InvalidPrice
        }
    );
    assert_eq!(
        beta_lot.outcome,
        CommandOutcome::Refused {
            code: RejectCode::InvalidQuantity
        }
    );
    assert_eq!(alpha_ok.outcome, CommandOutcome::Success);
}

#[test]
fn an_instrument_the_venue_does_not_trade_is_refused() {
    let mut v = venue();
    let other = InstrumentId::new("GAMMA").unwrap();
    let reply = v
        .on_command(t(1), place(1, other, OrderSide::Buy, "5", "10.00"))
        .unwrap();
    assert_eq!(
        reply.outcome,
        CommandOutcome::Refused {
            code: RejectCode::UnknownInstrument
        }
    );
    assert!(
        v.on_quote(t(2), &quote(other, ("1", "1"), ("2", "1")))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn executions_and_fees_are_numbered_across_instruments() {
    let mut v = venue();
    v.on_command(t(1), place(1, alpha(), OrderSide::Buy, "1", "10.00"))
        .unwrap();
    v.on_command(t(1), place(2, beta(), OrderSide::Buy, "10", "10.00"))
        .unwrap();
    let mut all = v
        .on_quote(t(2), &quote(alpha(), ("9", "9"), ("10", "9")))
        .unwrap();
    all.extend(
        v.on_quote(t(3), &quote(beta(), ("9", "90"), ("10", "90")))
            .unwrap(),
    );
    let ids: Vec<_> = all
        .iter()
        .filter_map(|r| match &r.report {
            Report::Execution(e) => Some(e.fill.execution_id.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["sim-1", "sim-2"]);
    let fees: Vec<_> = all
        .iter()
        .filter_map(|r| match &r.report {
            Report::Fee(fee) => Some((
                fee.id().as_str().to_owned(),
                fee.amount().currency().code().to_owned(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        fees,
        [
            ("sim-fee-1".to_owned(), "USD".to_owned()),
            ("sim-fee-2".to_owned(), "EUR".to_owned())
        ]
    );
}

#[test]
fn a_configuration_needs_distinct_instruments() {
    let market = || Market::new(alpha(), spec("0.01", "1", "USD"), d("1")).unwrap();
    assert_eq!(
        Config::with_markets(scope(), vec![], fees()),
        Err(InvalidConfig::NoInstruments)
    );
    assert_eq!(
        Config::with_markets(scope(), vec![market(), market()], fees()),
        Err(InvalidConfig::DuplicateInstrument)
    );
    assert_eq!(
        Market::new(alpha(), spec("0.01", "1", "USD"), d("0")),
        Err(InvalidConfig::Participation)
    );
}
