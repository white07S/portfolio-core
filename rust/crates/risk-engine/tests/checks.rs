#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]
#![expect(
    clippy::result_large_err,
    reason = "a refusal names its limit by value, as the engine returns it"
)]

use std::num::NonZeroUsize;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, StrategyTag};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency, Notional, Price, Quantity, Size};
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use portfolio::{Balance, Book, Limits};
use risk_engine::{
    Breach, Check, Config, CurrencyCaps, Denial, Excess, ExposureCaps, Mark, Measure, OrderKind, Owner,
    Period, Policies, Policy, PositionRule, Rate, Reference, RiskScope, RiskState, RuleId, Unit, View,
    WindowConfig,
};
use rust_decimal::Decimal;
use strategy_engine::Proposal;

const ME: StrategyTag = StrategyTag(1);

fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}
fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}
fn account() -> Scope {
    Scope::new("V1", "A1").unwrap()
}
fn instrument(id: &str) -> InstrumentId {
    InstrumentId::new(id).unwrap()
}
fn at(secs: i64) -> Timestamp {
    Timestamp::from_unix_nanos(secs * 1_000_000_000)
}
fn price(text: &str) -> Price {
    Price::from_decimal(dec(text)).unwrap()
}
fn qty(text: &str) -> Quantity {
    Quantity::from_decimal(dec(text)).unwrap()
}
fn size(text: &str) -> Size {
    Size::from_decimal(dec(text)).unwrap()
}
fn cap(text: &str) -> CurrencyCaps {
    CurrencyCaps(vec![(usd(), Notional::from_decimal(dec(text)).unwrap())])
}
fn phase(phase: ExecutionPhase) -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase,
    }
}
fn spec(sign: PriceSign) -> InstrumentSpec {
    InstrumentSpec::new(dec("0.01"), dec("1"), Decimal::ZERO, usd(), sign).unwrap()
}

fn policy() -> Policy {
    Policy {
        rule: RuleId(1),
        scope: RiskScope::Node,
        instruments: vec![instrument("ACME"), instrument("OTHER")],
        order_kinds: vec![OrderKind::Limit],
        phases: vec![ExecutionPhase::Continuous],
        position_rule: PositionRule::LongShort,
        max_position: size("1000"),
        max_order_quantity: size("1000"),
        max_order_notional: cap("1000000"),
        period: Period {
            window: Duration::from_secs(10),
            quantity: size("10000"),
            notional: cap("10000000"),
        },
        collar_distance: price("50"),
        rate: Rate {
            window: Duration::from_secs(10),
            max: 100,
        },
        max_exposure: ExposureCaps {
            quantity: size("1000"),
            notional: cap("10000000"),
        },
    }
}

fn config() -> Config {
    Config {
        reservations: NonZeroUsize::new(16).unwrap(),
        positions: NonZeroUsize::new(8).unwrap(),
        windows: vec![WindowConfig {
            scope: RiskScope::Node,
            retention: Duration::from_secs(100),
            entries: NonZeroUsize::new(32).unwrap(),
        }],
    }
}

struct Fixture {
    state: RiskState,
    book: Book,
    ledger: ExecutionLedger,
    policies: Policies,
    marks: Vec<Mark>,
    sign: PriceSign,
    next: u32,
}

fn fixture_with(policy: Policy) -> Fixture {
    let mut ledger = ExecutionLedger::new(100, Duration::from_secs(3600)).unwrap();
    ledger.restore(at(0), []).unwrap();
    let mark = |name: &str, reference: &str| Mark {
        instrument: instrument(name),
        currency: usd(),
        revision: 1,
        reference: Some(price(reference)),
        closed: false,
    };
    Fixture {
        state: RiskState::try_new(&config()).unwrap(),
        book: Book::new(
            account(),
            Limits {
                positions: 4,
                lots_per_position: 8,
                currencies: 2,
                accounting_identities: 4,
                waiting_fees: 2,
            },
            vec![Balance::new(dec("1000000"), usd())],
        )
        .unwrap(),
        ledger,
        policies: Policies::new(7, vec![policy], &config()).unwrap(),
        marks: vec![mark("ACME", "100"), mark("OTHER", "50")],
        sign: PriceSign::Positive,
        next: 0,
    }
}

fn fixture() -> Fixture {
    fixture_with(policy())
}

fn proposal(id: &str, name: &str, side: OrderSide, quantity: &str, limit: &str) -> Proposal {
    Proposal {
        client_order_id: ClientOrderId::new(id).unwrap(),
        account: account(),
        instrument: instrument(name),
        side,
        quantity: qty(quantity),
        limit: price(limit),
        phase: phase(ExecutionPhase::Continuous),
        deadline: at(1000),
    }
}

impl Fixture {
    fn admit(&mut self, now: i64, proposal: &Proposal) -> Result<risk_engine::PassedOrder, Denial> {
        let view = View {
            now: at(now),
            spec: spec(self.sign),
            spec_revision: 1,
            marks: &self.marks,
            books: &[&self.book],
        };
        self.state.admit(&self.policies, &view, ME, proposal)
    }

    /// Book a fill the strategy owns, as the ledger and the risk state both see it.
    fn hold(&mut self, name: &str, side: OrderSide, quantity: &str, limit: &str) {
        self.book_fill(name, side, quantity, limit);
        let owner = Owner {
            account: account(),
            strategy: ME,
            instrument: instrument(name),
        };
        self.state
            .book_unreserved_fill(&owner, side, qty(quantity))
            .unwrap();
    }

    /// A position the account's book holds that no strategy's fills built: risk is told of it
    /// only by an adoption.
    fn book_fill(&mut self, name: &str, side: OrderSide, quantity: &str, limit: &str) {
        self.next += 1;
        let order = ClientOrderId::new(format!("held-{}", self.next)).unwrap();
        let fill = Fill {
            execution_id: ExecutionId::new(format!("exec-{}", self.next)).unwrap(),
            quantity: qty(quantity),
            price: price(limit),
            executed_at: at(0),
        };
        let execution = Execution {
            scope: account(),
            instrument: instrument(name),
            client_order_id: order,
            side,
            fill,
            currency: usd(),
        };
        let place = PlaceOrder::new(
            CommandId::new(format!("place-{}", self.next)).unwrap(),
            order,
            account(),
            instrument(name),
            side,
            qty(quantity),
            None,
            phase(ExecutionPhase::Continuous),
            1000,
        );
        let Admission::New(new) = self.ledger.admit(execution, at(0)).unwrap() else {
            panic!("expected a new execution")
        };
        new.apply(&mut Order::new(&place), &mut self.book).unwrap();
    }

    /// Admit an order that must pass and drop its proof; the reservation stays.
    fn pass(&mut self, now: i64, proposal: &Proposal) {
        drop(self.admit(now, proposal).unwrap());
    }

    fn unmark(&mut self, name: &str) {
        for mark in &mut self.marks {
            if mark.instrument == instrument(name) {
                mark.reference = None;
            }
        }
    }
}

fn refused(
    result: Result<risk_engine::PassedOrder, Denial>,
) -> (Check, Option<RuleId>, Option<InstrumentId>) {
    match result {
        Err(Denial::Rule(refusal)) => (refusal.check, refusal.rule, refusal.unmarked),
        other => panic!("expected a rule refusal, got {other:?}"),
    }
}

fn check_of(result: Result<risk_engine::PassedOrder, Denial>) -> Check {
    refused(result).0
}

/// What a refusal must leave untouched: the reservations, the admissions and the next generation.
fn footprint(fixture: &Fixture) -> (usize, usize, u64) {
    let admissions = fixture.state.admissions(RiskScope::Node).unwrap().len();
    let reservations = fixture.state.reservations().len();
    let mut copy = RiskState::try_new(&config()).unwrap();
    copy.copy_from(&fixture.state);
    let generation = copy
        .reserve(&risk_engine::NewReservation {
            order: ClientOrderId::new("probe").unwrap(),
            owner: Owner {
                account: account(),
                strategy: ME,
                instrument: instrument("OTHER"),
            },
            side: OrderSide::Buy,
            currency: usd(),
            quantity: qty("1"),
            limit_price: price("50"),
        })
        .unwrap();
    (reservations, admissions, generation)
}

#[test]
fn a_passing_order_is_reserved_and_the_proof_carries_the_decision() {
    let mut f = fixture();
    let order = proposal("o1", "ACME", OrderSide::Buy, "10", "100");
    let passed = f.admit(5, &order).unwrap();
    assert_eq!(passed.proposal(), &order);
    assert_eq!(passed.phase(), phase(ExecutionPhase::Continuous));
    assert_eq!(passed.rule_version(), 7);
    assert_eq!(passed.reference_revision(), 1);
    assert_eq!(passed.decided_at(), at(5));
    assert_eq!(passed.strategy(), ME);
    assert!(!passed.reduces_exposure());
    let held = f.state.reservation(order.client_order_id).unwrap();
    assert_eq!(held.generation(), passed.generation());
    assert_eq!(f.state.admissions(RiskScope::Node).unwrap().len(), 1);
}

#[test]
fn checks_run_in_order_and_a_refusal_changes_nothing() {
    // Each case breaks the check named and every check after it, so the first one is returned.
    type Case = (&'static str, fn(&mut Fixture) -> Proposal, Check);
    let cases: [Case; 10] = [
        (
            "instrument",
            |_| proposal("c", "ZZZ", OrderSide::Buy, "1", "10"),
            Check::InstrumentNotAllowed,
        ),
        (
            "phase",
            |_| Proposal {
                phase: phase(ExecutionPhase::ClosingAuction),
                ..proposal("c", "ACME", OrderSide::Buy, "1", "100")
            },
            Check::PhaseNotAllowed,
        ),
        (
            "grid",
            |_| proposal("c", "ACME", OrderSide::Buy, "1", "100.005"),
            Check::InstrumentRule,
        ),
        (
            "position",
            |_| proposal("c", "ACME", OrderSide::Buy, "1001", "100"),
            Check::PositionRule,
        ),
        (
            "cash",
            |f| {
                f.book = Book::new(
                    account(),
                    Limits {
                        positions: 4,
                        lots_per_position: 8,
                        currencies: 2,
                        accounting_identities: 4,
                        waiting_fees: 2,
                    },
                    vec![Balance::new(dec("50"), usd())],
                )
                .unwrap();
                proposal("c", "ACME", OrderSide::Buy, "1", "100")
            },
            Check::CashLimit,
        ),
        (
            "size",
            |_| proposal("c", "ACME", OrderSide::Buy, "1000", "100"),
            Check::OrderSize,
        ),
        (
            "collar",
            |_| proposal("c", "ACME", OrderSide::Buy, "1", "151"),
            Check::PriceCollar,
        ),
        (
            "reference",
            |f| {
                f.unmark("ACME");
                proposal("c", "ACME", OrderSide::Buy, "1", "100")
            },
            Check::ReferenceUnavailable,
        ),
        (
            "exposure",
            |_| proposal("c", "ACME", OrderSide::Buy, "600", "100"),
            Check::ExposureLimit,
        ),
        (
            "rate",
            |_| proposal("c", "ACME", OrderSide::Buy, "1", "100"),
            Check::OrderRate,
        ),
    ];
    for (name, make, expected) in cases {
        let mut p = policy();
        match name {
            "position" => p.max_position = size("1000"),
            "size" => p.max_order_notional = cap("90000"),
            "exposure" => p.max_exposure.quantity = size("500"),
            "rate" => p.rate.max = 1,
            _ => {}
        }
        let mut f = fixture_with(p);
        if name == "rate" {
            f.pass(1, &proposal("first", "ACME", OrderSide::Buy, "1", "100"));
        }
        let order = make(&mut f);
        let before = footprint(&f);
        let (check, rule, _) = refused(f.admit(2, &order));
        assert_eq!(check, expected, "case {name}");
        assert_eq!(
            rule.is_some(),
            !matches!(
                expected,
                Check::InstrumentNotAllowed
                    | Check::InstrumentRule
                    | Check::CashLimit
                    | Check::ReferenceUnavailable
            ),
            "case {name}"
        );
        assert_eq!(footprint(&f), before, "case {name}");
    }
}

#[test]
fn a_cap_passes_at_the_cap_and_fails_just_above() {
    let mut p = policy();
    p.max_order_quantity = size("10");
    let mut f = fixture_with(p);
    f.pass(1, &proposal("at", "ACME", OrderSide::Buy, "10", "100"));
    assert_eq!(
        check_of(f.admit(1, &proposal("above", "ACME", OrderSide::Buy, "11", "100"))),
        Check::OrderSize
    );
}

#[test]
fn two_orders_compete_for_the_last_capacity() {
    let mut p = policy();
    p.max_exposure.quantity = size("100");
    let mut f = fixture_with(p);
    f.pass(1, &proposal("first", "ACME", OrderSide::Buy, "60", "100"));
    assert_eq!(
        check_of(f.admit(1, &proposal("second", "ACME", OrderSide::Buy, "60", "100"))),
        Check::ExposureLimit
    );
    f.pass(1, &proposal("third", "ACME", OrderSide::Buy, "40", "100"));
}

#[test]
fn opposite_orders_do_not_net() {
    let mut p = policy();
    p.max_exposure.quantity = size("100");
    let mut f = fixture_with(p);
    f.pass(1, &proposal("buy", "ACME", OrderSide::Buy, "100", "100"));
    // Both orders may fill, so the position can reach -100 or +100 but a sell of 100 more reaches -100
    // from +100 only if the buy fills first: the interval is [-100, 100], within the cap.
    f.pass(1, &proposal("sell", "ACME", OrderSide::Sell, "100", "100"));
    assert_eq!(
        check_of(f.admit(1, &proposal("more", "ACME", OrderSide::Sell, "1", "100"))),
        Check::ExposureLimit
    );
}

#[test]
fn a_reduction_is_proved_and_two_reductions_cannot_together_open_the_other_side() {
    let mut p = policy();
    p.position_rule = PositionRule::LongOnly;
    let mut f = fixture_with(p);
    f.hold("ACME", OrderSide::Buy, "100", "100");
    let first = f
        .admit(1, &proposal("s1", "ACME", OrderSide::Sell, "60", "100"))
        .unwrap();
    assert!(first.reduces_exposure());
    // 100 - 60 = 40 remains after the first sell; 60 more could cross zero.
    assert_eq!(
        check_of(f.admit(1, &proposal("s2", "ACME", OrderSide::Sell, "60", "100"))),
        Check::PositionRule
    );
    let second = f
        .admit(1, &proposal("s3", "ACME", OrderSide::Sell, "40", "100"))
        .unwrap();
    assert!(second.reduces_exposure());
}

#[test]
fn flat_or_increasing_orders_do_not_reduce() {
    let mut f = fixture();
    let flat = f
        .admit(1, &proposal("a", "ACME", OrderSide::Sell, "1", "100"))
        .unwrap();
    assert!(!flat.reduces_exposure());
    f.hold("OTHER", OrderSide::Buy, "10", "50");
    let more = f
        .admit(1, &proposal("b", "OTHER", OrderSide::Buy, "1", "50"))
        .unwrap();
    assert!(!more.reduces_exposure());
    // Selling through zero is not a reduction.
    let through = f
        .admit(1, &proposal("c", "OTHER", OrderSide::Sell, "20", "50"))
        .unwrap();
    assert!(!through.reduces_exposure());
}

#[test]
fn an_order_priced_above_every_outstanding_limit_is_not_proved_to_reduce() {
    let mut f = fixture();
    f.hold("ACME", OrderSide::Buy, "100", "100");
    // The valuation price rises from 100 to 140, so the instrument's gross value would grow.
    let sell = f
        .admit(1, &proposal("s", "ACME", OrderSide::Sell, "10", "140"))
        .unwrap();
    assert!(!sell.reduces_exposure());
}

#[test]
fn a_breached_cap_admits_only_a_proven_reduction() {
    let mut p = policy();
    p.max_position = size("50");
    p.max_exposure.quantity = size("50");
    let mut f = fixture_with(p);
    f.hold("ACME", OrderSide::Buy, "100", "100");
    assert!(
        f.admit(1, &proposal("s", "ACME", OrderSide::Sell, "40", "100"))
            .unwrap()
            .reduces_exposure()
    );
    assert_eq!(
        check_of(f.admit(1, &proposal("b", "ACME", OrderSide::Buy, "1", "100"))),
        Check::PositionRule
    );
}

#[test]
fn an_unknown_aggregate_refuses_increases_and_admits_only_an_unchanged_reduction() {
    let mut f = fixture();
    f.hold("ACME", OrderSide::Buy, "100", "100");
    f.hold("OTHER", OrderSide::Buy, "10", "50");
    f.unmark("OTHER");
    let (check, _, unmarked) = refused(f.admit(1, &proposal("up", "ACME", OrderSide::Buy, "1", "100")));
    assert_eq!(check, Check::ReferenceUnavailable);
    assert_eq!(unmarked, Some(instrument("OTHER")));
    // The order's own instrument is freshly marked and only shrinks; the unmarked one is untouched.
    let down = f
        .admit(1, &proposal("down", "ACME", OrderSide::Sell, "30", "100"))
        .unwrap();
    assert!(down.reduces_exposure());
    // The proof tells the caller which instrument to halt.
    assert_eq!(down.unmarked(), Some(instrument("OTHER")));
    // An order in the unmarked instrument itself has no reference at all.
    assert_eq!(
        check_of(f.admit(1, &proposal("self", "OTHER", OrderSide::Sell, "5", "50"))),
        Check::ReferenceUnavailable
    );
}

#[test]
fn an_instrument_held_with_no_mark_at_all_makes_the_aggregate_unknown() {
    let mut f = fixture();
    f.hold("OTHER", OrderSide::Buy, "10", "50");
    f.marks.retain(|mark| mark.instrument != instrument("OTHER"));
    let (check, _, unmarked) = refused(f.admit(1, &proposal("up", "ACME", OrderSide::Buy, "1", "100")));
    assert_eq!(
        (check, unmarked),
        (Check::ReferenceUnavailable, Some(instrument("OTHER")))
    );
}

#[test]
fn gross_exposure_refuses_above_the_currency_cap() {
    let mut p = policy();
    p.max_exposure.notional = cap("15000");
    let mut f = fixture_with(p);
    f.pass(1, &proposal("a", "ACME", OrderSide::Buy, "100", "100"));
    // 100 × 100 = 10000 so far; OTHER adds 100 × 50 = 5000, still within; one more unit is not.
    f.pass(1, &proposal("b", "OTHER", OrderSide::Buy, "100", "50"));
    assert_eq!(
        check_of(f.admit(1, &proposal("c", "OTHER", OrderSide::Buy, "1", "50"))),
        Check::ExposureLimit
    );
}

#[test]
fn a_negative_price_creates_no_spending_capacity() {
    let mut f = fixture();
    f.sign = PriceSign::Any;
    f.book = Book::new(
        account(),
        Limits {
            positions: 4,
            lots_per_position: 8,
            currencies: 2,
            accounting_identities: 4,
            waiting_fees: 2,
        },
        vec![Balance::new(dec("0"), usd())],
    )
    .unwrap();
    f.marks[0].reference = Some(price("-5"));
    // A buy at a negative price debits nothing; its value is still counted as an absolute amount.
    f.pass(1, &proposal("neg", "ACME", OrderSide::Buy, "10", "-5"));
}

#[test]
fn reserved_cash_is_not_spent_twice() {
    let mut f = fixture();
    f.book = Book::new(
        account(),
        Limits {
            positions: 4,
            lots_per_position: 8,
            currencies: 2,
            accounting_identities: 4,
            waiting_fees: 2,
        },
        vec![Balance::new(dec("1000"), usd())],
    )
    .unwrap();
    f.pass(1, &proposal("a", "ACME", OrderSide::Buy, "8", "100"));
    assert_eq!(
        check_of(f.admit(1, &proposal("b", "ACME", OrderSide::Buy, "3", "100"))),
        Check::CashLimit
    );
    // A working sell's proceeds are not credited.
    f.pass(1, &proposal("c", "ACME", OrderSide::Sell, "5", "100"));
    assert_eq!(
        check_of(f.admit(1, &proposal("d", "ACME", OrderSide::Buy, "3", "100"))),
        Check::CashLimit
    );
}

#[test]
fn the_rolling_window_is_open_at_its_old_end() {
    let mut p = policy();
    p.rate.max = 2;
    let mut f = fixture_with(p);
    f.pass(0, &proposal("a", "ACME", OrderSide::Buy, "1", "100"));
    f.pass(5, &proposal("b", "ACME", OrderSide::Buy, "1", "100"));
    assert_eq!(
        check_of(f.admit(9, &proposal("c", "ACME", OrderSide::Buy, "1", "100"))),
        Check::OrderRate
    );
    // At 10 the admission of 0 is exactly one window old and no longer counts.
    f.pass(10, &proposal("c", "ACME", OrderSide::Buy, "1", "100"));
}

#[test]
fn the_period_counts_quantity_per_instrument_and_value_per_currency() {
    let mut p = policy();
    p.period.quantity = size("10");
    let mut f = fixture_with(p);
    f.pass(1, &proposal("a", "ACME", OrderSide::Buy, "6", "100"));
    assert_eq!(
        check_of(f.admit(2, &proposal("b", "ACME", OrderSide::Buy, "5", "100"))),
        Check::PeriodSize
    );
    f.pass(2, &proposal("c", "OTHER", OrderSide::Buy, "5", "50"));
}

#[test]
fn every_matching_scope_applies_and_the_narrower_cannot_loosen() {
    let mut narrow = policy();
    narrow.rule = RuleId(2);
    narrow.scope = RiskScope::Instrument(instrument("ACME"));
    narrow.max_order_quantity = size("5");
    let mut broad = policy();
    broad.max_order_quantity = size("1");
    let mut config = config();
    config.windows.push(WindowConfig {
        scope: RiskScope::Instrument(instrument("ACME")),
        retention: Duration::from_secs(100),
        entries: NonZeroUsize::new(8).unwrap(),
    });
    let mut f = fixture();
    f.policies = Policies::new(1, vec![narrow, broad], &config).unwrap();
    f.state = RiskState::try_new(&config).unwrap();
    let (check, rule, _) = refused(f.admit(1, &proposal("a", "ACME", OrderSide::Buy, "2", "100")));
    assert_eq!((check, rule), (Check::OrderSize, Some(RuleId(1))));
}

#[test]
fn copy_and_restore_carry_the_reservations_and_the_windows() {
    let mut f = fixture();
    f.pass(1, &proposal("a", "ACME", OrderSide::Buy, "5", "100"));
    let mut copy = RiskState::try_new(&config()).unwrap();
    copy.copy_from(&f.state);
    assert_eq!(copy.reservations().len(), 1);
    assert_eq!(copy.admissions(RiskScope::Node).unwrap().len(), 1);
    // The copy decides as the original does.
    let order = proposal("b", "ACME", OrderSide::Buy, "5", "100");
    let view = View {
        now: at(2),
        spec: spec(f.sign),
        spec_revision: 1,
        marks: &f.marks,
        books: &[&f.book],
    };
    let from_copy = copy.admit(&f.policies, &view, ME, &order).unwrap().generation();
    let from_original = f
        .state
        .admit(&f.policies, &view, ME, &order)
        .unwrap()
        .generation();
    assert_eq!(from_copy, from_original);
}

#[test]
fn nothing_allocates_when_an_order_is_checked_and_reserved() {
    let mut f = fixture();
    f.hold("ACME", OrderSide::Buy, "100", "100");
    let orders = [
        proposal("a", "ACME", OrderSide::Sell, "10", "100"),
        proposal("b", "OTHER", OrderSide::Buy, "1", "50"),
        proposal("c", "ACME", OrderSide::Buy, "100000", "100"),
    ];
    let view = View {
        now: at(1),
        spec: spec(f.sign),
        spec_revision: 1,
        marks: &f.marks,
        books: &[&f.book],
    };
    let mut results = Vec::with_capacity(orders.len());
    let info = allocation_counter::measure(|| {
        for order in &orders {
            results.push(f.state.admit(&f.policies, &view, ME, order).is_ok());
        }
    });
    assert_eq!(results, [true, true, false]);
    assert_eq!(info.count_total, 0);
}

#[test]
fn rules_whose_windows_cannot_be_kept_are_refused() {
    let mut long = policy();
    long.rate.window = Duration::from_secs(1000);
    assert!(Policies::new(1, vec![long], &config()).is_err());
    assert!(Policies::new(1, vec![policy(), policy()], &config()).is_err());
    assert!(Policies::new(1, vec![], &config()).is_err());
}

#[test]
fn the_check_codes_are_stable() {
    assert_eq!(Check::InstrumentNotAllowed.code(), "instrument_not_allowed");
    assert_eq!(Check::ExposureLimit.code(), "exposure_limit");
    assert_eq!(Check::ReferenceUnavailable.code(), "reference_unavailable");
}

#[test]
fn the_proof_has_a_pinned_size() {
    // A proof is a fixed-size value, so it can travel in a bounded message.
    assert_eq!(std::mem::size_of::<risk_engine::PassedOrder>(), 256);
}

#[test]
fn a_closed_stream_leaves_the_aggregate_unknown_but_asks_for_no_halt() {
    let mut f = fixture();
    f.hold("ACME", OrderSide::Buy, "100", "100");
    f.hold("OTHER", OrderSide::Buy, "10", "50");
    f.unmark("OTHER");
    f.marks[1].closed = true;
    let (check, _, unmarked) = refused(f.admit(1, &proposal("up", "ACME", OrderSide::Buy, "1", "100")));
    assert_eq!((check, unmarked), (Check::ReferenceUnavailable, None));
    let down = f
        .admit(1, &proposal("down", "ACME", OrderSide::Sell, "30", "100"))
        .unwrap();
    assert_eq!(down.unmarked(), None);
}

#[test]
fn a_sell_at_a_negative_price_needs_and_reserves_its_debit() {
    let mut f = fixture();
    f.sign = PriceSign::Any;
    f.marks[0].reference = Some(price("-5"));
    f.book = Book::new(
        account(),
        Limits {
            positions: 4,
            lots_per_position: 8,
            currencies: 2,
            accounting_identities: 4,
            waiting_fees: 2,
        },
        vec![Balance::new(dec("60"), usd())],
    )
    .unwrap();
    // Selling 10 at -5 pays 50. Cash of 60 covers one such order, not two.
    f.pass(1, &proposal("a", "ACME", OrderSide::Sell, "10", "-5"));
    assert_eq!(
        check_of(f.admit(1, &proposal("b", "ACME", OrderSide::Sell, "10", "-5"))),
        Check::CashLimit
    );
}

#[test]
fn a_rule_id_is_unique_across_scopes() {
    let node = policy();
    let mut other = policy();
    other.rule = RuleId(2);
    let mut account_rule = policy();
    account_rule.scope = RiskScope::Account(account());
    let mut config = config();
    config.windows.push(WindowConfig {
        scope: RiskScope::Account(account()),
        retention: Duration::from_secs(100),
        entries: NonZeroUsize::new(32).unwrap(),
    });
    assert_eq!(
        Policies::new(1, vec![node, other, account_rule], &config),
        Err(risk_engine::InvalidPolicy::DuplicateRule { rule: 1 })
    );
}

impl Fixture {
    fn recheck(
        &mut self,
        now: i64,
        proposal: &Proposal,
        generation: u64,
    ) -> Result<risk_engine::PassedOrder, Denial> {
        let view = View {
            now: at(now),
            spec: spec(self.sign),
            spec_revision: 1,
            marks: &self.marks,
            books: &[&self.book],
        };
        self.state
            .recheck(&self.policies, &view, ME, proposal, generation)
    }
}

#[test]
fn a_recheck_judges_the_current_state_without_counting_the_order_twice() {
    // Room for exactly one such order: in exposure, in the period and in the rate.
    let mut policy = policy();
    policy.max_exposure.quantity = size("10");
    policy.period.quantity = size("10");
    policy.rate.max = 1;
    let mut fixture = fixture_with(policy);
    let order = proposal("a", "ACME", OrderSide::Buy, "10", "100");
    let first = fixture.admit(1, &order).unwrap();
    let before = footprint(&fixture);

    let again = fixture.recheck(2, &order, first.generation()).unwrap();
    assert_eq!(
        (again.generation(), again.decided_at()),
        (first.generation(), at(2))
    );
    assert_eq!(footprint(&fixture), before);

    // The mark moved beyond the collar: refused, and the reservation is as it was.
    fixture.marks[0].reference = Some(price("200"));
    assert_eq!(
        check_of(fixture.recheck(3, &order, first.generation())),
        Check::PriceCollar
    );
    assert_eq!(footprint(&fixture), before);

    // No reservation of this generation and these terms: nothing to recheck.
    let other = proposal("a", "ACME", OrderSide::Buy, "9", "100");
    for (proposal, generation) in [(&other, first.generation()), (&order, first.generation() + 1)] {
        assert_eq!(
            fixture.recheck(4, proposal, generation).unwrap_err(),
            Denial::State(risk_engine::Refusal::UnknownReservation)
        );
    }
}

impl Fixture {
    fn excesses(&self) -> Vec<Excess> {
        let mut found = Vec::new();
        self.state
            .breaches(&self.policies, &self.marks, &[&self.book], |excess| {
                found.push(excess)
            })
            .unwrap();
        found
    }

    /// The broken measures as (rule, measure, measured, cap).
    fn broken(&self) -> Vec<(Option<u32>, Measure, Decimal, Decimal)> {
        self.excesses()
            .into_iter()
            .map(|excess| match excess {
                Excess::Breach(b) => (b.rule.map(|rule| rule.0), b.measure, b.measured, b.cap),
                Excess::Unvalued { .. } => panic!("{excess:?}"),
            })
            .collect()
    }

    fn mark(&mut self, name: &str, reference: &str) {
        for mark in &mut self.marks {
            if mark.instrument == instrument(name) {
                mark.reference = Some(price(reference));
            }
        }
    }
}

/// Quantity and gross value both capped, at 10 and 1000.
fn capped() -> Policy {
    let mut policy = policy();
    policy.max_position = size("10");
    policy.max_exposure = ExposureCaps {
        quantity: size("10"),
        notional: cap("1000"),
    };
    policy
}

#[test]
fn nothing_is_broken_at_exactly_a_cap() {
    let mut f = fixture_with(capped());
    f.pass(1, &proposal("o1", "ACME", OrderSide::Buy, "10", "100"));
    assert_eq!(f.broken(), []);
}

#[test]
fn a_mark_takes_an_exposure_above_its_cap() {
    let mut f = fixture_with(capped());
    f.pass(1, &proposal("o1", "ACME", OrderSide::Buy, "10", "100"));
    f.mark("ACME", "101");
    assert_eq!(
        f.excesses(),
        [Excess::Breach(Breach {
            rule: Some(RuleId(1)),
            scope: RiskScope::Node,
            instrument: None,
            measure: Measure::ExposureNotional,
            measured: dec("1010"),
            partial: false,
            cap: dec("1000"),
            unit: Unit::Money(usd()),
            reference: None,
        })]
    );
}

#[test]
fn a_quantity_above_its_cap_names_the_instrument_and_its_reference() {
    let mut f = fixture_with(capped());
    f.hold("OTHER", OrderSide::Buy, "11", "50");
    assert_eq!(
        f.broken(),
        [
            (Some(1), Measure::Position, dec("11"), dec("10")),
            (Some(1), Measure::ExposureQuantity, dec("11"), dec("10")),
        ]
    );
    let Some(Excess::Breach(first)) = f.excesses().first().copied() else {
        panic!("a breach")
    };
    assert_eq!(first.instrument, Some(instrument("OTHER")));
    assert_eq!(
        first.reference,
        Some(Reference {
            price: price("50"),
            revision: 1
        })
    );
}

#[test]
fn a_short_position_breaks_a_long_only_rule() {
    let mut only_long = policy();
    only_long.position_rule = PositionRule::LongOnly;
    let mut f = fixture_with(only_long);
    f.hold("ACME", OrderSide::Sell, "2", "100");
    assert_eq!(
        f.broken(),
        [(Some(1), Measure::ShortPosition, dec("2"), dec("0"))]
    );
}

#[test]
fn every_matching_scope_is_judged() {
    let scopes = [
        RiskScope::Node,
        RiskScope::Account(account()),
        RiskScope::Strategy(ME),
        RiskScope::Instrument(instrument("ACME")),
    ];
    let mut f = fixture();
    let rules: Vec<Policy> = scopes
        .into_iter()
        .zip(1..)
        .map(|(scope, rule)| Policy {
            rule: RuleId(rule),
            scope,
            instruments: vec![instrument("ACME")],
            ..capped()
        })
        .collect();
    let windows = scopes.map(|scope| WindowConfig {
        scope,
        retention: Duration::from_secs(100),
        entries: NonZeroUsize::new(4).unwrap(),
    });
    let config = Config {
        windows: windows.to_vec(),
        ..config()
    };
    f.policies = Policies::new(1, rules, &config).unwrap();
    f.hold("ACME", OrderSide::Buy, "11", "100");
    let mut broken: Vec<_> = f
        .broken()
        .into_iter()
        .filter(|found| found.1 == Measure::ExposureNotional)
        .map(|found| found.0.unwrap())
        .collect();
    broken.sort_unstable();
    assert_eq!(broken, [1, 2, 3, 4]);
}

#[test]
fn an_instrument_rule_counts_its_own_instrument_only() {
    let mut rule = capped();
    rule.scope = RiskScope::Instrument(instrument("ACME"));
    rule.instruments = vec![instrument("ACME")];
    let config = Config {
        windows: vec![WindowConfig {
            scope: rule.scope,
            retention: Duration::from_secs(100),
            entries: NonZeroUsize::new(4).unwrap(),
        }],
        ..config()
    };
    let mut f = fixture();
    f.state = RiskState::try_new(&config).unwrap();
    f.policies = Policies::new(1, vec![rule], &config).unwrap();
    // Ten of OTHER are 500: with them counted, the order's 600 would pass the cap of 1000.
    f.hold("OTHER", OrderSide::Buy, "10", "50");
    f.unmark("OTHER");
    // Reserved directly: an instrument rule alone admits no order.
    f.state
        .reserve(&risk_engine::NewReservation {
            order: ClientOrderId::new("o1").unwrap(),
            owner: Owner {
                account: account(),
                strategy: ME,
                instrument: instrument("ACME"),
            },
            side: OrderSide::Buy,
            currency: usd(),
            quantity: qty("6"),
            limit_price: price("100"),
        })
        .unwrap();
    assert_eq!(f.excesses(), []);
}

#[test]
fn an_unknown_value_is_named_and_a_closed_stream_is_not() {
    let mut f = fixture_with(capped());
    f.hold("OTHER", OrderSide::Buy, "1", "50");
    f.unmark("OTHER");
    assert_eq!(
        f.excesses(),
        [Excess::Unvalued {
            rule: RuleId(1),
            scope: RiskScope::Node,
            instrument: instrument("OTHER"),
        }]
    );
    f.marks[1].closed = true;
    assert_eq!(f.excesses(), []);
    // The known part alone is already above the cap, and is reported as a part.
    f.hold("ACME", OrderSide::Buy, "10", "100");
    f.mark("ACME", "101");
    assert_eq!(
        f.broken(),
        [(Some(1), Measure::ExposureNotional, dec("1010"), dec("1000"))]
    );
    assert!(matches!(f.excesses()[0], Excess::Breach(breach) if breach.partial));
}

#[test]
fn every_instrument_without_a_mark_is_named_once() {
    let mut f = fixture_with(capped());
    f.hold("OTHER", OrderSide::Buy, "1", "50");
    f.hold("ACME", OrderSide::Buy, "1", "100");
    f.pass(1, &proposal("o1", "ACME", OrderSide::Buy, "1", "100"));
    f.marks.clear();
    let mut named: Vec<_> = f
        .excesses()
        .into_iter()
        .map(|excess| match excess {
            Excess::Unvalued { instrument, .. } => instrument,
            Excess::Breach(breach) => panic!("{breach:?}"),
        })
        .collect();
    named.sort_unstable();
    assert_eq!(named, [instrument("ACME"), instrument("OTHER")]);
}

#[test]
fn a_restriction_stands_while_its_rule_is_broken_or_unknown_at_the_scope() {
    let mut f = fixture_with(capped());
    f.hold("ACME", OrderSide::Buy, "10", "100");
    let stands = |f: &Fixture, rule: Option<u32>, scope| {
        let books = [&f.book];
        f.state
            .stands(&f.policies, &f.marks, &books, rule.map(RuleId), scope)
    };
    let node = RiskScope::Node;
    let own = RiskScope::Account(account());
    assert_eq!(stands(&f, Some(1), node), Ok(false));
    f.mark("ACME", "101");
    assert_eq!(stands(&f, Some(1), node), Ok(true));
    // Another rule, another scope and the account's cash have nothing broken.
    assert_eq!(stands(&f, Some(2), node), Ok(false));
    assert_eq!(stands(&f, Some(1), own), Ok(false));
    assert_eq!(stands(&f, None, own), Ok(false));

    // Without a reference the value is not shown to be under the cap, closed or not.
    let acme = RiskScope::Instrument(instrument("ACME"));
    f.unmark("ACME");
    assert_eq!(stands(&f, Some(1), node), Ok(true));
    assert_eq!(stands(&f, Some(1), acme), Ok(true));
    f.marks[0].closed = true;
    assert_eq!(stands(&f, Some(1), node), Ok(true));
    assert_eq!(stands(&f, Some(1), acme), Ok(true));
    let other = RiskScope::Instrument(instrument("OTHER"));
    assert_eq!(stands(&f, Some(1), other), Ok(false));

    // Cash of an account without a book cannot be judged.
    let absent = RiskScope::Account(Scope::new("XNAS", "NONE").unwrap());
    assert!(stands(&f, None, absent).is_err());
}

#[test]
fn reservations_beyond_the_cash_are_a_breach_of_no_rule() {
    let mut f = fixture();
    f.pass(1, &proposal("o1", "ACME", OrderSide::Buy, "10", "100"));
    f.book = Book::new(account(), f.book.limits(), vec![Balance::new(dec("1000"), usd())]).unwrap();
    assert_eq!(f.broken(), []);
    f.book = Book::new(account(), f.book.limits(), vec![Balance::new(dec("999"), usd())]).unwrap();
    assert_eq!(f.broken(), [(None, Measure::Cash, dec("1000"), dec("999"))]);
}

#[test]
fn a_copied_partition_finds_the_same_and_judging_changes_and_allocates_nothing() {
    let mut f = fixture_with(capped());
    f.hold("ACME", OrderSide::Buy, "4", "100");
    f.pass(1, &proposal("o1", "ACME", OrderSide::Buy, "6", "100"));
    f.mark("ACME", "101");
    let found = f.excesses();
    assert_eq!(found.len(), 1);
    let before = footprint(&f);
    let books = [&f.book];
    let mut count = 0;
    let allocated = allocation_counter::measure(|| {
        f.state
            .breaches(&f.policies, &f.marks, &books, |_| count += 1)
            .unwrap();
    });
    assert_eq!((allocated.count_total, count), (0, 1));
    assert_eq!(footprint(&f), before);

    let mut copy = RiskState::try_new(&config()).unwrap();
    copy.copy_from(&f.state);
    // The state changes, and restoring it from the copy brings the same result back.
    f.state.release(ClientOrderId::new("o1").unwrap()).unwrap();
    assert_eq!(f.excesses(), []);
    f.state.copy_from(&copy);
    assert_eq!(f.excesses(), found);
}

#[test]
fn a_refusal_names_its_rule_scope_value_and_cap() {
    let measured = |change: fn(&mut Policy), quantity: &str, limit: &str| {
        let mut policy = policy();
        change(&mut policy);
        let result = fixture_with(policy).admit(1, &proposal("a", "ACME", OrderSide::Buy, quantity, limit));
        let Err(Denial::Rule(refusal)) = result else {
            panic!("expected a rule refusal, got {result:?}")
        };
        assert_eq!(
            (refusal.rule, refusal.scope),
            (Some(RuleId(1)), Some(RiskScope::Node))
        );
        let found = refusal.measurement.expect("a measured value");
        (refusal.check, found.measured, found.cap, found.unit)
    };
    assert_eq!(
        measured(|policy| policy.max_order_quantity = size("5"), "6", "100"),
        (Check::OrderSize, dec("6"), dec("5"), Unit::Quantity)
    );
    assert_eq!(
        measured(|policy| policy.max_order_notional = cap("500"), "6", "100"),
        (Check::OrderSize, dec("600"), dec("500"), Unit::Money(usd()))
    );
    assert_eq!(
        measured(|policy| policy.collar_distance = price("1"), "1", "102"),
        (Check::PriceCollar, dec("2"), dec("1"), Unit::Price(usd()))
    );
    assert_eq!(
        measured(|policy| policy.rate.max = 0, "1", "100"),
        (Check::OrderRate, dec("1"), dec("0"), Unit::Count)
    );
    assert_eq!(
        measured(|policy| policy.max_exposure.notional = cap("500"), "6", "100"),
        (Check::ExposureLimit, dec("600"), dec("500"), Unit::Money(usd()))
    );
}

#[test]
fn a_narrower_rule_alone_admits_no_order() {
    for scope in [RiskScope::Strategy(ME), RiskScope::Instrument(instrument("ACME"))] {
        let mut rule = policy();
        rule.scope = scope;
        let mut config = config();
        config.windows[0].scope = scope;
        let mut fixture = fixture();
        fixture.state = RiskState::try_new(&config).unwrap();
        fixture.policies = Policies::new(1, vec![rule], &config).unwrap();
        assert!(!fixture.policies.has_baseline(account(), &instrument("ACME")));
        let order = proposal("a", "ACME", OrderSide::Buy, "1", "100");
        assert_eq!(check_of(fixture.admit(1, &order)), Check::InstrumentNotAllowed);
    }
}

const OTHER_STRATEGY: StrategyTag = StrategyTag(2);

/// Whether `proposal` passes admission as a proof of reduction.
fn proves_reduction(fixture: &mut Fixture, proposal: &Proposal) -> bool {
    fixture
        .admit(1, proposal)
        .is_ok_and(|passed| passed.reduces_exposure())
}

/// A fixture with the broad rule of the node and `policy` at the strategy's scope.
fn strategy_fixture(mut policy: Policy) -> Fixture {
    policy.scope = RiskScope::Strategy(ME);
    policy.rule = RuleId(2);
    let mut with_strategy = config();
    let mut window = with_strategy.windows[0];
    window.scope = RiskScope::Strategy(ME);
    with_strategy.windows.push(window);
    let mut f = fixture();
    f.state = RiskState::try_new(&with_strategy).unwrap();
    f.policies = Policies::new(1, vec![self::policy(), policy], &with_strategy).unwrap();
    f
}

fn sell(id: &str, quantity: &str) -> Proposal {
    proposal(id, "ACME", OrderSide::Sell, quantity, "100")
}

#[test]
fn an_adoption_with_an_owner_is_that_strategys_position_and_nobody_elses() {
    let mut p = policy();
    p.position_rule = PositionRule::LongOnly;
    // Owned by the strategy: its sell is a reduction.
    let mut owned = fixture_with(p.clone());
    owned.book_fill("ACME", OrderSide::Buy, "100", "100");
    owned.state.adopt(ME, instrument("ACME"), dec("100")).unwrap();
    assert!(proves_reduction(&mut owned, &sell("s", "100")));
    // Owned by another strategy: this strategy's sell is not a reduction.
    let mut other = fixture_with(p.clone());
    other.book_fill("ACME", OrderSide::Buy, "100", "100");
    other
        .state
        .adopt(OTHER_STRATEGY, instrument("ACME"), dec("100"))
        .unwrap();
    assert!(!proves_reduction(&mut other, &sell("s", "10")));
    // No owner: nothing is attributed, so no strategy reduces it.
    let mut none = fixture_with(p);
    none.book_fill("ACME", OrderSide::Buy, "100", "100");
    assert_eq!(none.state.positions().len(), 0);
    assert!(!proves_reduction(&mut none, &sell("s", "10")));
}

#[test]
fn a_sale_beyond_the_attributed_position_is_no_reduction() {
    // The book holds 100, the strategy owns 60 of it: the sale of 61 would cross the strategy's
    // zero, and no rule refuses it, so the proof flag alone tells.
    for (quantity, reduces) in [("60", true), ("61", false)] {
        let mut f = fixture();
        f.book_fill("ACME", OrderSide::Buy, "100", "100");
        f.state.adopt(ME, instrument("ACME"), dec("60")).unwrap();
        assert_eq!(
            proves_reduction(&mut f, &sell("s", quantity)),
            reduces,
            "{quantity}"
        );
    }
}

#[test]
fn adoptions_of_several_accounts_and_steps_add_up_to_the_strategys_position() {
    // Two adoptions of 100 and 30, as two accounts or two steps of one account make them: the
    // strategy owns 130 and can prove a sale of 130, not of 131.
    for (quantity, reduces) in [("130", true), ("131", false)] {
        let mut f = fixture();
        f.book_fill("ACME", OrderSide::Buy, "130", "100");
        f.state.adopt(ME, instrument("ACME"), dec("100")).unwrap();
        f.state.adopt(ME, instrument("ACME"), dec("30")).unwrap();
        assert_eq!(
            proves_reduction(&mut f, &sell("s", quantity)),
            reduces,
            "{quantity}"
        );
    }
}

#[test]
fn an_adopted_short_is_reduced_by_a_buy() {
    let mut f = fixture();
    f.book_fill("ACME", OrderSide::Sell, "20", "100");
    f.state.adopt(ME, instrument("ACME"), dec("-20")).unwrap();
    assert!(proves_reduction(
        &mut f,
        &proposal("b", "ACME", OrderSide::Buy, "20", "100")
    ));
    let position = f.state.position(ME, &instrument("ACME")).unwrap();
    assert_eq!((position.bought, position.sold), (size("0"), size("20")));
}

#[test]
fn a_strategy_cap_the_adoption_alone_meets_refuses_an_increase_and_passes_a_reduction() {
    let mut f = strategy_fixture(capped());
    f.book_fill("ACME", OrderSide::Buy, "10", "100");
    // Without the attribution the strategy holds nothing and the buy would pass.
    f.state.adopt(ME, instrument("ACME"), dec("10")).unwrap();
    assert_eq!(f.broken(), []);
    assert_eq!(
        check_of(f.admit(1, &proposal("b", "ACME", OrderSide::Buy, "1", "100"))),
        Check::PositionRule
    );
    assert!(proves_reduction(&mut f, &sell("s", "5")));
}

#[test]
fn an_adopted_position_above_a_strategy_cap_is_a_breach() {
    let mut f = strategy_fixture(capped());
    f.book_fill("ACME", OrderSide::Buy, "12", "100");
    assert_eq!(f.broken(), []);
    f.state.adopt(ME, instrument("ACME"), dec("12")).unwrap();
    assert!(
        f.broken()
            .iter()
            .any(|(_, measure, measured, _)| *measure == Measure::Position && *measured == dec("12"))
    );
}

#[test]
fn an_adoption_is_copied_with_the_state() {
    let mut f = fixture();
    f.book_fill("ACME", OrderSide::Buy, "10", "100");
    f.state.adopt(ME, instrument("ACME"), dec("10")).unwrap();
    let mut copy = RiskState::try_new(&config()).unwrap();
    copy.copy_from(&f.state);
    assert_eq!(
        copy.position(ME, &instrument("ACME")),
        f.state.position(ME, &instrument("ACME"))
    );
    assert_eq!(copy.positions().len(), 1);
}
