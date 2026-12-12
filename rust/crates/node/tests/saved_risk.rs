//! The risk partition's saved form holds every value the partition can.

#![allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "tests fail by panicking and use small invented numbers"
)]

use std::num::NonZeroUsize;
use std::time::Duration;

use cache::State as _;
use clock::Timestamp;
use contracts::{ClientOrderId, OrderSide};
use ids::{InstrumentId, StrategyTag};
use money::{Currency, Price, Quantity};
use node::Persist;
use proptest::prelude::*;
use risk_engine::{Config, NewReservation, Owner, RiskScope, RiskState, WindowConfig};
use rust_decimal::Decimal;

/// The largest count of 10⁻⁹ a price or a quantity holds.
const LARGEST: i64 = i64::MAX;

fn fresh() -> RiskState {
    let window = |scope| WindowConfig {
        scope,
        retention: Duration::from_nanos(8),
        entries: NonZeroUsize::new(4).unwrap(),
    };
    RiskState::try_new(&Config {
        reservations: NonZeroUsize::new(3).unwrap(),
        positions: NonZeroUsize::new(2).unwrap(),
        windows: vec![
            window(RiskScope::Node),
            window(RiskScope::Instrument(InstrumentId::new("ACME").unwrap())),
        ],
    })
    .unwrap()
}

fn owner(instrument: &str) -> Owner {
    Owner {
        account: orders::Scope::new("V1", "A1").unwrap(),
        strategy: StrategyTag(1),
        instrument: InstrumentId::new(instrument).unwrap(),
    }
}

fn instrument(name: &str) -> InstrumentId {
    InstrumentId::new(name).unwrap()
}

fn price(units: i64) -> Price {
    Price::from_decimal(Decimal::new(units, 9)).unwrap()
}

fn quantity(units: i64) -> Quantity {
    Quantity::from_decimal(Decimal::new(units, 9)).unwrap()
}

/// Save, encode, decode and restore into an empty partition, which must equal the saved one.
fn round_trip(state: &RiskState) {
    let mut data = state.empty_data();
    state.save(&mut data);
    let text = serde_json::to_string(&data).unwrap();
    let mut restored = fresh();
    Persist::restore(&mut restored, &serde_json::from_str(&text).unwrap()).unwrap();
    assert_eq!(format!("{restored:?}"), format!("{state:?}"));
}

#[test]
fn an_adopted_position_is_saved_and_restored_equal() {
    let mut state = fresh();
    state
        .adopt(StrategyTag(1), instrument("ACME"), Decimal::new(LARGEST, 9))
        .unwrap();
    state
        .adopt(StrategyTag(1), instrument("ACME"), Decimal::new(-3, 9))
        .unwrap();
    state
        .adopt(StrategyTag(2), instrument("OTHER"), Decimal::new(-LARGEST, 9))
        .unwrap();
    round_trip(&state);
}

#[test]
fn the_largest_admissions_are_saved_and_restored_equal() {
    let currency = Currency::new("USD", 2).unwrap();
    for (units, side) in [(LARGEST, OrderSide::Buy), (-LARGEST, OrderSide::Sell)] {
        let mut state = fresh();
        let order = NewReservation {
            order: ClientOrderId::new("a").unwrap(),
            owner: owner("ACME"),
            side,
            currency,
            quantity: quantity(LARGEST),
            limit_price: price(units),
        };
        state.reserve(&order).unwrap();
        state
            .record_admission(
                &order.owner,
                Timestamp::from_unix_nanos(1),
                order.limit_price,
                order.quantity,
                currency,
            )
            .unwrap();
        round_trip(&state);
    }
}

#[derive(Debug, Clone, Copy)]
enum Step {
    Reserve(u8, bool, i64, i64),
    Admit(bool, i64, i64),
    Fill(u8, i64),
    LateFill(bool, i64),
    Modify(u8, i64, i64),
    Confirm(u8),
    Refuse(u8),
    Release(u8),
    Adopt(bool, i64),
}

fn amount() -> impl Strategy<Value = i64> {
    prop_oneof![Just(LARGEST), Just(1), 1..=LARGEST]
}

fn step() -> impl Strategy<Value = Step> {
    let price = || prop_oneof![amount(), amount().prop_map(|units| -units), Just(0)];
    let order = || 0..4_u8;
    prop_oneof![
        (order(), any::<bool>(), price(), amount()).prop_map(|(o, b, p, q)| Step::Reserve(o, b, p, q)),
        (any::<bool>(), price(), amount()).prop_map(|(i, p, q)| Step::Admit(i, p, q)),
        (order(), amount()).prop_map(|(o, q)| Step::Fill(o, q)),
        (any::<bool>(), amount()).prop_map(|(i, q)| Step::LateFill(i, q)),
        (order(), price(), amount()).prop_map(|(o, p, q)| Step::Modify(o, p, q)),
        order().prop_map(Step::Confirm),
        order().prop_map(Step::Refuse),
        order().prop_map(Step::Release),
        (
            any::<bool>(),
            prop_oneof![amount(), amount().prop_map(|units| -units)]
        )
            .prop_map(|(i, q)| Step::Adopt(i, q)),
    ]
}

/// Apply one input. A refused one is no part of what the test is about.
fn apply(state: &mut RiskState, at: i64, step: Step) {
    let id = |order: u8| ClientOrderId::new(["a", "b", "c", "d"][usize::from(order % 4)]).unwrap();
    let name = |acme: bool| if acme { "ACME" } else { "OTHER" };
    let side = |buy: bool| if buy { OrderSide::Buy } else { OrderSide::Sell };
    let currency = Currency::new("USD", 2).unwrap();
    let _ = match step {
        Step::Reserve(order, buy, limit, size) => state
            .reserve(&NewReservation {
                order: id(order),
                owner: owner(name(buy)),
                side: side(buy),
                currency,
                quantity: quantity(size),
                limit_price: price(limit),
            })
            .map(drop),
        Step::Admit(acme, limit, size) => state.record_admission(
            &owner(name(acme)),
            Timestamp::from_unix_nanos(at),
            price(limit),
            quantity(size),
            currency,
        ),
        Step::Fill(order, size) => state.apply_fill(id(order), quantity(size)).map(drop),
        Step::LateFill(buy, size) => state.book_unreserved_fill(&owner(name(buy)), side(buy), quantity(size)),
        Step::Modify(order, limit, size) => state.begin_modify(id(order), quantity(size), price(limit)),
        Step::Confirm(order) => state.confirm_modify(id(order)),
        Step::Refuse(order) => state.refuse_modify(id(order)),
        Step::Release(order) => state.release(id(order)).map(drop),
        Step::Adopt(acme, size) => state.adopt(StrategyTag(1), instrument(name(acme)), Decimal::new(size, 9)),
    };
}

proptest! {
    #[test]
    fn every_state_that_accepted_inputs_produce_is_saved_and_restored_equal(
        steps in prop::collection::vec((0..4_i64, step()), 0..32),
    ) {
        let mut state = fresh();
        let mut at = 0;
        for (later, step) in steps {
            at += later;
            apply(&mut state, at, step);
            round_trip(&state);
        }
    }
}
