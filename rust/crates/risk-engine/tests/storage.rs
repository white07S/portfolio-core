#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "tests fail by panicking and use small invented numbers"
)]

use std::num::NonZeroUsize;
use std::time::Duration;

use cache::{Banks, State};
use clock::Timestamp;
use contracts::{ClientOrderId, OrderSide};
use ids::{InstrumentId, StrategyTag};
use money::{Currency, Notional, Price, Quantity, Size};
use orders::Scope;
use risk_engine::{
    Config, Exposure, FillOutcome, InvalidConfig, NewReservation, Owner, Refusal, RiskScope, RiskState,
    WindowConfig,
};
use rust_decimal::Decimal;

fn nz(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("nonzero")
}
fn qty(n: i64) -> Quantity {
    Quantity::from_decimal(Decimal::from(n)).expect("quantity")
}
fn size(n: i64) -> Size {
    Size::from_decimal(Decimal::from(n)).expect("size")
}
fn price(n: i64) -> Price {
    Price::from_decimal(Decimal::from(n)).expect("price")
}
fn cash(n: i64) -> Notional {
    Notional::from_decimal(Decimal::from(n)).expect("notional")
}
fn usd() -> Currency {
    Currency::new("USD", 2).expect("currency")
}
fn order(id: &str) -> ClientOrderId {
    ClientOrderId::new(id).expect("order id")
}
fn at(ns: i64) -> Timestamp {
    Timestamp::from_unix_nanos(ns)
}
fn instrument(id: &str) -> InstrumentId {
    InstrumentId::new(id).expect("instrument")
}
fn strategy(name: &str) -> StrategyTag {
    StrategyTag(match name {
        "alpha" => 1,
        "beta" => 2,
        other => panic!("unknown test strategy {other}"),
    })
}
fn account() -> Scope {
    Scope::new("venue-1", "ACC-0001").expect("scope")
}
fn owner(strategy_id: &str, instrument_id: &str) -> Owner {
    Owner {
        account: account(),
        strategy: strategy(strategy_id),
        instrument: instrument(instrument_id),
    }
}
fn place(id: &str, owner: Owner, side: OrderSide, quantity: i64, limit: i64) -> NewReservation {
    NewReservation {
        order: order(id),
        owner,
        side,
        currency: usd(),
        quantity: qty(quantity),
        limit_price: price(limit),
    }
}
fn window(scope: RiskScope, retention_ns: u64, entries: usize) -> WindowConfig {
    WindowConfig {
        scope,
        retention: Duration::from_nanos(retention_ns),
        entries: nz(entries),
    }
}
fn config() -> Config {
    Config {
        reservations: nz(4),
        positions: nz(2),
        windows: vec![
            window(RiskScope::Node, 100, 3),
            window(RiskScope::Strategy(strategy("alpha")), 100, 2),
        ],
    }
}
fn state() -> RiskState {
    RiskState::try_new(&config()).expect("state")
}
fn exposure(quantity: i64, notional: i64, debit: i64) -> Exposure {
    Exposure {
        quantity: size(quantity),
        notional: cash(notional),
        cash_debit: cash(debit),
    }
}

#[test]
fn a_reservation_holds_its_worst_case_and_counts_toward_every_scope() {
    let mut state = state();
    let alpha = owner("alpha", "AAA");
    assert_eq!(state.reserve(&place("o1", alpha, OrderSide::Buy, 10, 5)), Ok(0));
    assert_eq!(
        state.reserve(&place("o2", owner("beta", "AAA"), OrderSide::Sell, 4, 6)),
        Ok(1)
    );
    assert_eq!(
        state.reservation(order("o1")).expect("held").held(),
        Ok(exposure(10, 50, 50))
    );
    // A sell holds notional but no cash debit.
    assert_eq!(
        state.reservation(order("o2")).expect("held").held(),
        Ok(exposure(4, 24, 0))
    );
    let aaa = instrument("AAA");
    for scope in [
        RiskScope::Node,
        RiskScope::Account(account()),
        RiskScope::Instrument(aaa),
    ] {
        let out = state.outstanding(scope, &aaa).expect("outstanding");
        assert_eq!((out.buy, out.sell), (size(10), size(4)));
    }
    let strategy_scope = RiskScope::Strategy(strategy("alpha"));
    let out = state.outstanding(strategy_scope, &aaa).expect("outstanding");
    assert_eq!((out.buy, out.sell), (size(10), size(0)));
    assert_eq!(state.reserved_cash(RiskScope::Node, usd()), Ok(cash(50)));
    assert_eq!(state.reserved_cash(strategy_scope, usd()), Ok(cash(50)));
}

#[test]
fn a_negative_price_creates_no_spending_capacity() {
    let mut state = state();
    state
        .reserve(&place("o1", owner("alpha", "AAA"), OrderSide::Buy, 3, -2))
        .expect("reserve");
    let held = state
        .reservation(order("o1"))
        .expect("held")
        .held()
        .expect("held");
    assert_eq!((held.notional, held.cash_debit), (cash(6), cash(0)));
}

#[test]
fn a_full_table_and_a_duplicate_are_refused_without_a_change() {
    let mut state = state();
    for n in 0..4 {
        state
            .reserve(&place(
                &format!("o{n}"),
                owner("alpha", "AAA"),
                OrderSide::Buy,
                1,
                1,
            ))
            .expect("reserve");
    }
    let before = state.reserved_cash(RiskScope::Node, usd());
    assert_eq!(
        state.reserve(&place("o9", owner("alpha", "AAA"), OrderSide::Buy, 1, 1)),
        Err(Refusal::ReservationsFull)
    );
    assert_eq!(
        state.reserve(&place("o1", owner("alpha", "AAA"), OrderSide::Buy, 1, 1)),
        Err(Refusal::DuplicateReservation)
    );
    assert_eq!(state.reserved_cash(RiskScope::Node, usd()), before);
    assert_eq!(state.reservations().len(), 4);
}

#[test]
fn a_fill_books_and_shrinks_in_one_step_and_an_overfill_is_booked_in_full() {
    let mut state = state();
    let alpha = owner("alpha", "AAA");
    state
        .reserve(&place("buy", alpha, OrderSide::Buy, 10, 5))
        .expect("reserve");
    state
        .reserve(&place("sell", alpha, OrderSide::Sell, 2, 5))
        .expect("reserve");
    assert_eq!(
        state.apply_fill(order("buy"), qty(4)),
        Ok(FillOutcome::Applied { excess: size(0) })
    );
    assert_eq!(
        state.reservation(order("buy")).expect("held").held(),
        Ok(exposure(6, 30, 30))
    );
    assert_eq!(
        state.apply_fill(order("sell"), qty(3)),
        Ok(FillOutcome::Applied { excess: size(1) })
    );
    assert_eq!(
        state.reservation(order("sell")).expect("held").held(),
        Ok(exposure(0, 0, 0))
    );
    let position = state
        .position(strategy("alpha"), &instrument("AAA"))
        .expect("position");
    assert_eq!((position.bought, position.sold), (size(4), size(3)));
}

#[test]
fn a_fill_without_a_reservation_is_reported_and_books_nothing() {
    let mut state = state();
    assert_eq!(
        state.apply_fill(order("gone"), qty(1)),
        Ok(FillOutcome::Unreserved)
    );
    assert_eq!(state.positions().len(), 0);
}

#[test]
fn a_late_fill_after_release_still_books() {
    let mut state = state();
    let alpha = owner("alpha", "AAA");
    state
        .reserve(&place("o1", alpha, OrderSide::Buy, 5, 2))
        .expect("reserve");
    state.release(order("o1")).expect("release").expect("held");
    assert_eq!(state.apply_fill(order("o1"), qty(2)), Ok(FillOutcome::Unreserved));
    state
        .book_unreserved_fill(&alpha, OrderSide::Buy, qty(2))
        .expect("book");
    let position = state
        .position(strategy("alpha"), &instrument("AAA"))
        .expect("position");
    assert_eq!((position.bought, position.sold), (size(2), size(0)));
    assert_eq!(state.reservations().len(), 0);
}

#[test]
fn usage_does_not_count_entries_after_now() {
    let mut state = state();
    state
        .record_admission(&owner("alpha", "AAA"), at(100), price(1), qty(1), usd())
        .expect("admit");
    let usage = state
        .usage(
            RiskScope::Node,
            at(50),
            Duration::from_nanos(60),
            &instrument("AAA"),
            usd(),
        )
        .expect("usage");
    assert_eq!(usage.admissions, 0);
}

#[test]
fn adoptions_add_to_the_strategys_position_over_all_its_accounts() {
    let mut state = state();
    let held = |state: &RiskState| {
        let position = state
            .position(strategy("alpha"), &instrument("AAA"))
            .expect("held");
        (position.bought, position.sold)
    };
    let dec = |n: i64| Decimal::from(n);
    state
        .adopt(strategy("alpha"), instrument("AAA"), dec(100))
        .expect("first");
    state
        .adopt(strategy("alpha"), instrument("AAA"), dec(30))
        .expect("second");
    assert_eq!(held(&state), (size(130), size(0)));
    state
        .adopt(strategy("alpha"), instrument("AAA"), dec(-5))
        .expect("short");
    assert_eq!(held(&state), (size(130), size(5)));
    // Another strategy's adoption does not touch it.
    state
        .adopt(strategy("beta"), instrument("AAA"), dec(7))
        .expect("beta");
    assert_eq!(held(&state), (size(130), size(5)));
    assert_eq!(state.positions().len(), 2);
}

#[test]
fn a_refused_adoption_changes_nothing() {
    let mut state = state();
    state
        .adopt(strategy("alpha"), instrument("AAA"), Decimal::from(1))
        .expect("adopt");
    state
        .adopt(strategy("alpha"), instrument("BBB"), Decimal::from(1))
        .expect("adopt");
    let before = format!("{state:?}");
    // The table of two positions is full.
    assert_eq!(
        state.adopt(strategy("alpha"), instrument("CCC"), Decimal::from(1)),
        Err(Refusal::PositionsFull)
    );
    // A total that does not fit.
    state
        .adopt(strategy("alpha"), instrument("AAA"), Decimal::MAX)
        .expect_err("too large");
    assert_eq!(format!("{state:?}"), before);
}

#[test]
fn a_fill_that_cannot_be_booked_changes_nothing() {
    let mut state = state();
    state
        .reserve(&place("a", owner("alpha", "AAA"), OrderSide::Buy, 10, 5))
        .expect("reserve");
    state
        .reserve(&place("b", owner("alpha", "BBB"), OrderSide::Buy, 10, 5))
        .expect("reserve");
    state
        .reserve(&place("c", owner("alpha", "CCC"), OrderSide::Buy, 10, 5))
        .expect("reserve");
    state.apply_fill(order("a"), qty(1)).expect("fill");
    state.apply_fill(order("b"), qty(1)).expect("fill");
    // The third pair does not fit.
    assert_eq!(state.apply_fill(order("c"), qty(1)), Err(Refusal::PositionsFull));
    assert_eq!(
        state.reservation(order("c")).expect("held").held(),
        Ok(exposure(10, 50, 50))
    );
    assert_eq!(state.positions().len(), 2);
}

#[test]
fn a_modification_holds_the_worse_of_each_component_until_it_is_settled() {
    let mut state = state();
    state
        .reserve(&place("o1", owner("alpha", "AAA"), OrderSide::Buy, 10, 5))
        .expect("reserve");
    // Fewer, at a higher price: quantity stays 10, notional and debit take the proposal's.
    state.begin_modify(order("o1"), qty(8), price(9)).expect("modify");
    let held = state.reservation(order("o1")).expect("held");
    assert!(held.modify_pending());
    assert_eq!(held.held(), Ok(exposure(10, 72, 72)));
    assert_eq!(
        state.begin_modify(order("o1"), qty(1), price(1)),
        Err(Refusal::ModifyPending)
    );
    state.refuse_modify(order("o1")).expect("refused");
    assert_eq!(
        state.reservation(order("o1")).expect("held").held(),
        Ok(exposure(10, 50, 50))
    );
    assert_eq!(state.refuse_modify(order("o1")), Err(Refusal::NoModifyPending));
    state.begin_modify(order("o1"), qty(8), price(9)).expect("modify");
    state.confirm_modify(order("o1")).expect("confirmed");
    assert_eq!(
        state.reservation(order("o1")).expect("held").held(),
        Ok(exposure(8, 72, 72))
    );
    assert_eq!(state.confirm_modify(order("o1")), Err(Refusal::NoModifyPending));
    assert_eq!(
        state.begin_modify(order("nope"), qty(1), price(1)),
        Err(Refusal::UnknownReservation)
    );
}

#[test]
fn only_release_frees_a_reservation_and_only_once() {
    let mut state = state();
    state
        .reserve(&place("o1", owner("alpha", "AAA"), OrderSide::Buy, 10, 5))
        .expect("reserve");
    state
        .begin_modify(order("o1"), qty(10), price(5))
        .expect("modify");
    let released = state.release(order("o1")).expect("release").expect("held");
    assert_eq!((released.generation, released.held), (0, exposure(10, 50, 50)));
    assert_eq!(state.release(order("o1")), Ok(None));
    assert_eq!(state.reserved_cash(RiskScope::Node, usd()), Ok(cash(0)));
    // A generation is never reused.
    assert_eq!(
        state.reserve(&place("o1", owner("alpha", "AAA"), OrderSide::Buy, 1, 1)),
        Ok(1)
    );
}

#[test]
fn usage_is_exactly_the_window_ending_at_now() {
    let mut state = RiskState::try_new(&Config {
        windows: vec![window(RiskScope::Node, 200, 8)],
        ..config()
    })
    .expect("state");
    let alpha = owner("alpha", "AAA");
    for t in [10, 50, 100] {
        state
            .record_admission(&alpha, at(t), price(2), qty(3), usd())
            .expect("admit");
    }
    let usage = |now, window| {
        state
            .usage(
                RiskScope::Node,
                at(now),
                Duration::from_nanos(window),
                &instrument("AAA"),
                usd(),
            )
            .expect("usage")
    };
    // (now - window, now]: an entry exactly `window` old is out.
    assert_eq!(usage(110, 100).admissions, 2);
    assert_eq!(usage(110, 101).admissions, 3);
    assert_eq!(usage(110, 40).admissions, 1);
    let all = usage(100, 100);
    assert_eq!(
        (all.admissions, all.quantity, all.notional),
        (3, size(9), cash(18))
    );
    let other = state
        .usage(
            RiskScope::Node,
            at(100),
            Duration::from_nanos(100),
            &instrument("BBB"),
            Currency::new("EUR", 2).expect("EUR"),
        )
        .expect("usage");
    assert_eq!(
        (other.admissions, other.quantity, other.notional),
        (3, size(0), cash(0))
    );
    assert_eq!(
        state.usage(
            RiskScope::Node,
            at(100),
            Duration::from_nanos(201),
            &instrument("AAA"),
            usd()
        ),
        Err(Refusal::WindowTooLong)
    );
    assert_eq!(
        state.usage(
            RiskScope::Instrument(instrument("AAA")),
            at(100),
            Duration::ZERO,
            &instrument("AAA"),
            usd()
        ),
        Err(Refusal::UnknownWindow)
    );
}

#[test]
fn a_full_window_refuses_everywhere_and_expiry_makes_room() {
    let mut state = state();
    let alpha = owner("alpha", "AAA");
    // The strategy window holds two; the node window three.
    state
        .record_admission(&alpha, at(1), price(1), qty(1), usd())
        .expect("admit");
    state
        .record_admission(&alpha, at(2), price(1), qty(1), usd())
        .expect("admit");
    assert_eq!(
        state.record_admission(&alpha, at(3), price(1), qty(1), usd()),
        Err(Refusal::UsageFull)
    );
    // Refused as a whole: the node window did not take it.
    assert_eq!(state.admissions(RiskScope::Node).expect("window").len(), 2);
    // Another strategy only touches the node window, which has room.
    state
        .record_admission(&owner("beta", "AAA"), at(3), price(1), qty(1), usd())
        .expect("admit");
    // At 101 the first entry is 100 old: expired by the recorded time.
    state
        .record_admission(&alpha, at(101), price(1), qty(1), usd())
        .expect("admit");
    let held: Vec<_> = state
        .admissions(RiskScope::Node)
        .expect("window")
        .map(|e| e.at)
        .collect();
    assert_eq!(held, [at(2), at(3), at(101)]);
}

#[test]
fn an_admission_older_than_the_last_is_refused() {
    let mut state = state();
    let alpha = owner("alpha", "AAA");
    state
        .record_admission(&alpha, at(5), price(1), qty(1), usd())
        .expect("admit");
    assert_eq!(
        state.record_admission(&alpha, at(4), price(1), qty(1), usd()),
        Err(Refusal::TimeRegression)
    );
    state
        .record_admission(&alpha, at(5), price(1), qty(1), usd())
        .expect("same instant");
}

#[test]
fn a_failed_turn_is_undone_by_resetting_the_bank() {
    let mut banks = Banks::<RiskState>::try_new(&config()).expect("banks");
    let alpha = owner("alpha", "AAA");
    banks.with_working(|s| {
        s.reserve(&place("o1", alpha, OrderSide::Buy, 10, 5))
            .expect("reserve");
        s.record_admission(&alpha, at(1), price(5), qty(10), usd())
            .expect("admit");
    });
    banks.commit();
    banks.reset();
    banks.with_working(|s| {
        s.apply_fill(order("o1"), qty(4)).expect("fill");
        s.begin_modify(order("o1"), qty(2), price(9)).expect("modify");
        s.reserve(&place("o2", alpha, OrderSide::Sell, 1, 1))
            .expect("reserve");
        s.record_admission(&alpha, at(2), price(5), qty(1), usd())
            .expect("admit");
        s.release(order("o1")).expect("release");
    });
    banks.reset();
    banks.read(|read| {
        let s = read.get();
        assert_eq!(s.reservations().len(), 1);
        assert_eq!(
            s.reservation(order("o1")).expect("held").held(),
            Ok(exposure(10, 50, 50))
        );
        assert_eq!(s.positions().len(), 0);
        assert_eq!(s.admissions(RiskScope::Node).expect("window").len(), 1);
    });
    banks.with_working(|s| {
        assert_eq!(s.reservations().len(), 1);
        assert_eq!(s.reserve(&place("o3", alpha, OrderSide::Buy, 1, 1)), Ok(1));
    });
}

#[test]
fn copying_a_full_partition_replaces_everything_and_never_allocates() {
    let alpha = owner("alpha", "AAA");
    let mut full = state();
    for n in 0..4 {
        full.reserve(&place(&format!("o{n}"), alpha, OrderSide::Buy, 2, 3))
            .expect("reserve");
    }
    full.apply_fill(order("o0"), qty(1)).expect("fill");
    full.record_admission(&alpha, at(1), price(1), qty(1), usd())
        .expect("admit");
    full.record_admission(&alpha, at(2), price(1), qty(1), usd())
        .expect("admit");
    let mut target = state();
    target
        .reserve(&place("stale", owner("beta", "ZZZ"), OrderSide::Sell, 1, 1))
        .expect("reserve");
    target.apply_fill(order("stale"), qty(1)).expect("fill");
    target
        .record_admission(&owner("beta", "ZZZ"), at(9), price(1), qty(1), usd())
        .expect("admit");

    let allocated = allocation_counter::measure(|| target.copy_from(&full));
    assert_eq!(allocated.count_total, 0);
    assert_eq!(target.reservation(order("stale")), None);
    assert_eq!(target.reservations().len(), 4);
    assert_eq!(target.positions().len(), 1);
    assert_eq!(target.admissions(RiskScope::Node).expect("window").len(), 2);
    assert_eq!(
        target.reserve(&place("next", alpha, OrderSide::Buy, 1, 1)),
        Err(Refusal::ReservationsFull)
    );
    target.release(order("o3")).expect("release");
    assert_eq!(target.reserve(&place("next", alpha, OrderSide::Buy, 1, 1)), Ok(4));
}

#[test]
fn no_operation_allocates_after_construction() {
    let alpha = owner("alpha", "AAA");
    let mut state = state();
    let ids: Vec<ClientOrderId> = (0..4).map(|n| order(&format!("o{n}"))).collect();
    let allocated = allocation_counter::measure(|| {
        for (n, id) in (0_i64..).zip(&ids) {
            let new = NewReservation {
                order: *id,
                ..place("x", alpha, OrderSide::Buy, 2, 3)
            };
            state.reserve(&new).expect("reserve");
            state.begin_modify(*id, qty(3), price(4)).expect("modify");
            state.confirm_modify(*id).expect("confirm");
            state.apply_fill(*id, qty(1)).expect("fill");
            state
                .record_admission(&alpha, at(n * 60), price(3), qty(2), usd())
                .expect("admit");
            let _ = state
                .outstanding(RiskScope::Node, &instrument("AAA"))
                .expect("outstanding");
        }
        for id in &ids {
            state.release(*id).expect("release");
        }
    });
    assert_eq!(allocated.count_total, 0);
}

#[test]
fn a_configuration_that_cannot_work_is_refused() {
    let zero = |windows| Config { windows, ..config() };
    let node = |ns| WindowConfig {
        retention: Duration::from_nanos(ns),
        ..window(RiskScope::Node, 1, 1)
    };
    assert_eq!(
        RiskState::try_new(&zero(vec![node(0)])).err(),
        Some(InvalidConfig::ZeroRetention { window: 0 })
    );
    assert_eq!(
        RiskState::try_new(&zero(vec![node(1), node(2)])).err(),
        Some(InvalidConfig::DuplicateWindow { window: 1 })
    );
    let huge = Config {
        reservations: nz(usize::MAX),
        ..config()
    };
    assert_eq!(
        RiskState::try_new(&huge).err(),
        Some(InvalidConfig::CapacityTooLarge)
    );
}

#[test]
fn refusal_codes_are_stable() {
    let codes: Vec<_> = [
        Refusal::DuplicateReservation,
        Refusal::UnknownReservation,
        Refusal::ReservationsFull,
        Refusal::PositionsFull,
        Refusal::UsageFull,
        Refusal::ModifyPending,
        Refusal::NoModifyPending,
        Refusal::TimeRegression,
        Refusal::UnknownWindow,
        Refusal::WindowTooLong,
        Refusal::Arithmetic,
        Refusal::GenerationExhausted,
    ]
    .map(Refusal::code)
    .into();
    assert_eq!(
        codes,
        [
            "duplicate_reservation",
            "unknown_reservation",
            "reservations_full",
            "positions_full",
            "usage_full",
            "modify_pending",
            "no_modify_pending",
            "time_regression",
            "unknown_window",
            "window_too_long",
            "arithmetic",
            "generation_exhausted",
        ]
    );
}

#[test]
fn record_sizes_are_pinned() {
    use std::mem::size_of;
    assert_eq!(size_of::<risk_engine::Reservation>(), RESERVATION_SIZE);
    assert_eq!(size_of::<risk_engine::UsageEntry>(), USAGE_ENTRY_SIZE);
    assert_eq!(size_of::<risk_engine::AttributedPosition>(), POSITION_SIZE);
}
const RESERVATION_SIZE: usize = 216;
const USAGE_ENTRY_SIZE: usize = 96;
const POSITION_SIZE: usize = 56;
