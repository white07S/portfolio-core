#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

//! The fee schedule and the order fees are reported in. The numbers are made up and worked out
//! by hand.

use std::time::Duration;

use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, OrderSide};
use ids::{EvidenceId, ExecutionPhase, InstrumentId, PhaseId, SessionId};
use instruments::{InstrumentSpec, PriceSign};
use market_data::{Header, Quote, SourceTag};
use money::{Currency, Price, Quantity};
use orders::{Command, PlaceOrder, Scope};
use portfolio::{Balance, Book, ExecutionConfirmation, ExecutionFee, FeeDisposition, Limits};
use rust_decimal::Decimal;
use sim_venue::{Config, FeeSchedule, FeeTiming, InvalidFees, Report, SimVenue, Timed};

fn d(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}
fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}
fn t(seconds: u64) -> Timestamp {
    Timestamp::from_unix_millis(1_700_000_000_000).plus(Duration::from_secs(seconds))
}
fn scope() -> Scope {
    Scope::new("example-venue", "ACC-0001").unwrap()
}

fn venue(fees: FeeSchedule) -> SimVenue {
    let spec = InstrumentSpec::new(d("0.01"), d("1"), d("0"), usd(), PriceSign::Positive).unwrap();
    let instrument = InstrumentId::new("EXAMPLE").unwrap();
    SimVenue::new(Config::new(scope(), instrument, spec, d("0.5"), fees).unwrap())
}

/// Buys `quantity` at the ask of 10.00 and returns the reports of the quote that fills it.
fn buy_at_ask(venue: &mut SimVenue, quantity: &str) -> Vec<Timed> {
    let place = Command::Place(PlaceOrder::new(
        CommandId::new("cmd-1").unwrap(),
        ClientOrderId::new("ord-1").unwrap(),
        scope(),
        InstrumentId::new("EXAMPLE").unwrap(),
        OrderSide::Buy,
        Quantity::from_decimal(d(quantity)).unwrap(),
        Some(Price::from_decimal(d("10.00")).unwrap()),
        PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        t(600).unix_millis(),
    ));
    venue.on_command(t(0), place).unwrap();
    let header = Header::new(
        InstrumentId::new("EXAMPLE").unwrap(),
        SourceTag::new(1),
        t(1),
        t(1),
    );
    let ask = Some((
        Price::from_decimal(d("10.00")).unwrap(),
        Quantity::from_decimal(d("100")).unwrap(),
    ));
    venue.on_quote(t(1), &Quote::new(header, None, ask)).unwrap()
}

fn fee_of(reports: &[Timed]) -> (Timestamp, ExecutionFee) {
    let mut fees = reports.iter().filter_map(|r| match &r.report {
        Report::Fee(fee) => Some((r.at, *fee)),
        _ => None,
    });
    let found = fees.next().expect("a fee");
    assert!(fees.next().is_none(), "one fee per execution");
    found
}

fn execution_of(reports: &[Timed]) -> (Timestamp, ids::ExecutionId) {
    reports
        .iter()
        .find_map(|r| match &r.report {
            Report::Execution(e) => Some((r.at, e.fill.execution_id)),
            _ => None,
        })
        .expect("an execution")
}

#[test]
fn a_fee_is_an_amount_per_unit_plus_a_rate_of_the_notional() {
    // 10 at 10.00 is a notional of 100.00; 0.1 % of it is 0.10, plus 10 units at 0.025.
    let schedule = FeeSchedule::new(d("0.025"), d("0.001"), d("0"), FeeTiming::WithFill).unwrap();
    let reports = buy_at_ask(&mut venue(schedule), "10");
    let (at, fee) = fee_of(&reports);
    assert_eq!(fee.amount(), Balance::new(d("0.35"), usd()));
    assert_eq!(at, t(1));
    assert_eq!(fee.effective_at(), t(1));
    assert_eq!(*fee.scope(), scope());
    assert_eq!(fee.execution(), execution_of(&reports).1);
}

#[test]
fn a_fee_is_exact_and_not_rounded_to_the_currency() {
    // 3 at 10.00 is 30.00; 0.0003 of it is 0.009, below a cent.
    let schedule = FeeSchedule::new(d("0"), d("0.0003"), d("0"), FeeTiming::WithFill).unwrap();
    let reports = buy_at_ask(&mut venue(schedule), "3");
    assert_eq!(fee_of(&reports).1.amount().amount(), d("0.009"));
}

#[test]
fn a_fee_follows_its_execution_when_both_are_visible_together() {
    let schedule = FeeSchedule::new(d("0"), d("0"), d("1"), FeeTiming::WithFill).unwrap();
    let reports = buy_at_ask(&mut venue(schedule), "10");
    assert_eq!(fee_of(&reports).0, execution_of(&reports).0);
    let position = |fee: bool| {
        reports
            .iter()
            .position(|r| matches!(r.report, Report::Fee(_)) == fee)
            .unwrap()
    };
    assert!(position(false) < position(true), "the execution is listed first");
}

#[test]
fn a_late_fee_is_visible_after_its_execution() {
    let delay = Duration::from_secs(5);
    let schedule = FeeSchedule::new(d("0"), d("0"), d("1"), FeeTiming::After(delay)).unwrap();
    let reports = buy_at_ask(&mut venue(schedule), "10");
    assert_eq!(execution_of(&reports).0, t(1));
    assert_eq!(fee_of(&reports).0, t(6));
}

#[test]
fn an_early_fee_is_visible_before_its_execution() {
    let lead = Duration::from_secs(2);
    let schedule = FeeSchedule::new(d("0"), d("0"), d("1"), FeeTiming::Before(lead)).unwrap();
    let reports = buy_at_ask(&mut venue(schedule), "10");
    assert_eq!(fee_of(&reports).0, t(1));
    assert_eq!(execution_of(&reports).0, t(3));
    // The list itself is oldest first, so a consumer reading in order sees the fee first.
    assert!(matches!(reports[0].report, Report::Fee(_)));
    assert!(reports.windows(2).all(|pair| pair[0].at <= pair[1].at));
}

/// Fills `quantity` at the ask in two quotes of 100 shown each, and returns each one's fee.
fn fees_of_two_fills(schedule: FeeSchedule, quantity: &str) -> (ExecutionFee, ExecutionFee) {
    let mut venue = venue(schedule);
    let first = buy_at_ask(&mut venue, quantity);
    let header = Header::new(
        InstrumentId::new("EXAMPLE").unwrap(),
        SourceTag::new(1),
        t(2),
        t(2),
    );
    let ask = Some((
        Price::from_decimal(d("10.00")).unwrap(),
        Quantity::from_decimal(d("100")).unwrap(),
    ));
    let second = venue.on_quote(t(2), &Quote::new(header, None, ask)).unwrap();
    (fee_of(&first).1, fee_of(&second).1)
}

#[test]
fn each_partial_fill_has_its_own_fee() {
    let schedule = FeeSchedule::new(d("0.01"), d("0"), d("0"), FeeTiming::WithFill).unwrap();
    let (first, second) = fees_of_two_fills(schedule, "150");
    assert_ne!(first.id(), second.id());
    assert_ne!(first.execution(), second.execution());
    assert_eq!(first.amount().amount(), d("1.00"));
    assert_eq!(second.amount().amount(), d("0.50"));
}

/// The minimum applies to the order, not to each execution: it is charged once and a later
/// fill adds only what the order's fee grows by.
#[test]
fn a_minimum_is_charged_once_per_order() {
    // 150 at 0.01 a unit is 1.50; the first 100 would cost 1.00, so 1.20 is owed after them.
    let schedule = FeeSchedule::new(d("0.01"), d("0"), d("1.20"), FeeTiming::WithFill).unwrap();
    let (first, second) = fees_of_two_fills(schedule, "150");
    assert_eq!(first.amount().amount(), d("1.20"));
    assert_eq!(second.amount().amount(), d("0.30"));

    // The whole order is worth 1.50 at most; a minimum of 2.00 is charged once, not twice.
    let schedule = FeeSchedule::new(d("0.01"), d("0"), d("2.00"), FeeTiming::WithFill).unwrap();
    let (first, second) = fees_of_two_fills(schedule, "150");
    assert_eq!(first.amount().amount(), d("2.00"));
    assert_eq!(second.amount().amount(), d("0"));
}

#[test]
fn a_schedule_must_not_be_negative_or_lead_by_nothing() {
    assert_eq!(
        FeeSchedule::new(d("0"), d("-0.001"), d("0"), FeeTiming::WithFill),
        Err(InvalidFees::Negative)
    );
    assert_eq!(
        FeeSchedule::new(d("-0.01"), d("0"), d("0"), FeeTiming::WithFill),
        Err(InvalidFees::Negative)
    );
    assert_eq!(
        FeeSchedule::new(d("0"), d("0"), d("-1"), FeeTiming::WithFill),
        Err(InvalidFees::Negative)
    );
    assert_eq!(
        FeeSchedule::new(d("0"), d("0"), d("0"), FeeTiming::Before(Duration::ZERO)),
        Err(InvalidFees::ZeroLead)
    );
}

fn book() -> Book {
    let limits = Limits {
        positions: 2,
        lots_per_position: 8,
        currencies: 2,
        accounting_identities: 4,
        waiting_fees: 4,
    };
    Book::new(scope(), limits, vec![Balance::new(d("1000"), usd())]).unwrap()
}

fn booked(fee: &ExecutionFee) -> ExecutionConfirmation {
    let order = ClientOrderId::new("ord-1").unwrap();
    ExecutionConfirmation::from_evidence(scope(), fee.execution(), order, EvidenceId::new("sim-1").unwrap())
}

/// A fee that arrives before its fill waits, and ends in the same cash as one that arrives
/// after it.
#[test]
fn fee_before_fill_and_fill_before_fee_converge() {
    let grace = Duration::from_secs(60);

    let early = FeeSchedule::new(
        d("0.025"),
        d("0.001"),
        d("0"),
        FeeTiming::Before(Duration::from_secs(2)),
    )
    .unwrap();
    let reports = buy_at_ask(&mut venue(early), "10");
    let (fee_at, fee) = fee_of(&reports);
    let (fill_at, _) = execution_of(&reports);
    assert!(fee_at < fill_at);
    let mut fee_first = book();
    let waiting = fee_first.admit_fee(fee, fee_at, grace, None).unwrap();
    assert_eq!(
        waiting,
        FeeDisposition::Waiting {
            deadline: fee_at.plus(grace)
        }
    );
    assert_eq!(fee_first.waiting_amount(usd()).unwrap().amount(), d("0.35"));
    assert_eq!(fee_first.cash(), [Balance::new(d("1000"), usd())]);
    fee_first.confirm_execution(&booked(&fee)).unwrap();

    let with = FeeSchedule::new(d("0.025"), d("0.001"), d("0"), FeeTiming::WithFill).unwrap();
    let reports = buy_at_ask(&mut venue(with), "10");
    let (fee_at, fee) = fee_of(&reports);
    let mut fill_first = book();
    let applied = fill_first
        .admit_fee(fee, fee_at, grace, Some(&booked(&fee)))
        .unwrap();
    assert_eq!(applied, FeeDisposition::Applied);

    assert_eq!(fee_first.cash(), fill_first.cash());
    assert_eq!(fee_first.cash(), [Balance::new(d("999.65"), usd())]);
    assert_eq!(fee_first.applied_fees(), fill_first.applied_fees());
    assert_eq!(fee_first.waiting_amount(usd()).unwrap().amount(), Decimal::ZERO);
}
