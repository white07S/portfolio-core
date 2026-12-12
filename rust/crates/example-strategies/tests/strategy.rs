//! The example strategies' rules, and the contract every strategy is held to: the same state and
//! event give the same future, a full window is bounded, and nothing allocates.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "tests fail by panicking and use small invented numbers"
)]

use std::sync::Arc;
use std::time::Duration;

use cache::State;
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use data_engine::{
    Admitted, BarInterval, Continuity, DataConfig, DataState, Defects, Freshness, Observation, Revision,
    Value,
};
use example_strategies::{MidpointMeanReversion, MovingAverageCrossover, ParameterError};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, VenueId};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use market_data::{Bar, Header, Quote, SourceTag};
use money::{Currency, Price, Quantity, Size};
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use portfolio::{Book, Limits};
use rust_decimal::Decimal;
use serde_json::json;
use strategy_engine::testing::{Recorded, Recorder};
use strategy_engine::{
    Event, Inputs, Intent, PlacedOrder, Proposal, RegistrationSettings, Saved, Settings, Strategy,
    StrategyState, StrategyTag, Trading, Views, deliver,
};

const TAG: StrategyTag = StrategyTag(7);

fn registration() -> RegistrationSettings {
    serde_json::from_value(json!({
        "tag": 7, "implementation": "moving_average_crossover", "version": 1,
        "state_schema_version": 1,
        "accounts": [{"venue": "V1", "account": "A1"}], "instruments": ["ACME"],
        "parameters": {
            "venue": "V1", "account": "A1", "instrument": "ACME", "fast": "2", "slow": "3",
            "quantity": "10", "session": "1", "occurrence": "1", "order_ttl": "100"
        },
        "capacity": {"state_bytes": 72, "pending": 2, "timers": 1, "emissions": 1}
    }))
    .unwrap()
}

fn state() -> StrategyState {
    StrategyState::try_new(&Settings {
        registrations: vec![registration()],
    })
    .unwrap()
}

fn decimal(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}

fn price(text: &str) -> Price {
    Price::from_decimal(decimal(text)).unwrap()
}

fn quantity(text: &str) -> Quantity {
    Quantity::from_decimal(decimal(text)).unwrap()
}

fn acme() -> InstrumentId {
    InstrumentId::new("ACME").unwrap()
}

fn account() -> Scope {
    Scope::new("V1", "A1").unwrap()
}

/// A data state no callback of this strategy reads.
fn data() -> DataState {
    let tick = decimal("0.01");
    let usd = Currency::new("USD", 2).unwrap();
    let spec = InstrumentSpec::new(tick, Decimal::ONE, Decimal::ZERO, usd, PriceSign::Positive).unwrap();
    let instrument = Instrument {
        id: acme(),
        spec,
        tick_table: TickTable::flat(tick).unwrap(),
    };
    let settings = serde_json::from_value(json!({
        "capacity": {"instruments": 1, "revisions": 1, "streams": 1},
        "streams": [{
            "source": 1, "instrument": "ACME", "revision": 1, "kind": "quote",
            "continuity": "native", "generation": 1, "baseline_sequence": 0,
            "venue": "V1", "max_age": 1000,
            "bounds": {"min_price": "1", "max_price": "100", "max_quantity": "10"}
        }],
        "references": []
    }))
    .unwrap();
    let span = timers::Interval {
        start: Timestamp::from_unix_nanos(0),
        end: Timestamp::from_unix_nanos(1_000),
    };
    let session = SessionId::new(1);
    let calendar = timers::Calendar::new(
        1,
        span,
        vec![timers::SessionIntervals {
            id: session,
            intervals: vec![span],
        }],
        vec![timers::Listing {
            venue: VenueId::new("V1").unwrap(),
            instrument: acme(),
            session,
        }],
    )
    .unwrap();
    DataState::try_new(&DataConfig {
        settings,
        revisions: Arc::from([Revision {
            revision: 1,
            instruments: InstrumentSet::new(vec![instrument]).unwrap(),
        }]),
        calendar: Arc::new(calendar),
    })
    .unwrap()
}

fn bar(close_time: i64, close: &str) -> Admitted {
    let at = Timestamp::from_unix_nanos(close_time);
    let header = Header::new(acme(), SourceTag::new(1), at, at);
    let close = price(close);
    let volume = Size::from_decimal(decimal("100")).unwrap();
    let open_time = Timestamp::from_unix_nanos(close_time - 10);
    Admitted {
        observation: Observation {
            value: Value::Bar(
                Bar::new(header, open_time, close, close, close, close, volume),
                BarInterval(1),
            ),
            revision: 1,
            generation: 1,
            sequence: 1,
        },
        continuity: Continuity::Native,
        defects: Defects::NONE,
        missing: None,
        freshness: Freshness::Current,
    }
}

/// Delivers one observation and gives the orders it asked for.
fn on<S: Strategy>(
    strategy: &S,
    state: &mut StrategyState,
    data: &DataState,
    views: Views<'_>,
    admitted: &Admitted,
) -> Vec<Proposal> {
    let mut out = Recorder::default();
    let inputs = Inputs {
        now: admitted.observation.value.header().event_time,
        trading: Trading::Open,
        data,
        views,
    };
    deliver(
        state,
        TAG,
        strategy,
        &inputs,
        Event::Observation(admitted),
        &mut out,
    )
    .unwrap();
    out.records
        .iter()
        .map(|record| match record {
            Recorded::Intent(Intent::Place { proposal, .. }) => *proposal,
            other @ (Recorded::Intent(_)
            | Recorded::Schedule { .. }
            | Recorded::Cancel { .. }
            | Recorded::Hold(..)
            | Recorded::Notice(..)
            | Recorded::Refused(..)) => panic!("{other:?}"),
        })
        .collect()
}

fn on_bar(
    state: &mut StrategyState,
    data: &DataState,
    views: Views<'_>,
    time: i64,
    close: &str,
) -> Vec<Proposal> {
    on(&MovingAverageCrossover, state, data, views, &bar(time, close))
}

fn phase() -> PhaseId {
    PhaseId {
        session: SessionId::new(1),
        occurrence: 1,
        phase: ExecutionPhase::Continuous,
    }
}

fn place(id: &str) -> PlaceOrder {
    PlaceOrder::new(
        CommandId::new("c-1").unwrap(),
        ClientOrderId::new(id).unwrap(),
        account(),
        acme(),
        OrderSide::Buy,
        quantity("10"),
        None,
        phase(),
        1_000,
    )
}

/// The book after a purchase of ten.
fn long_book() -> Book {
    let limits = Limits {
        positions: 1,
        lots_per_position: 4,
        currencies: 1,
        accounting_identities: 1,
        waiting_fees: 1,
    };
    let mut book = Book::new(account(), limits, Vec::new()).unwrap();
    let mut ledger = ExecutionLedger::new(4, Duration::from_secs(60)).unwrap();
    ledger.restore(Timestamp::from_unix_nanos(0), []).unwrap();
    let mut order = Order::new(&place("bought"));
    let execution = Execution {
        scope: account(),
        instrument: acme(),
        client_order_id: ClientOrderId::new("bought").unwrap(),
        side: OrderSide::Buy,
        fill: Fill {
            execution_id: ExecutionId::new("e-1").unwrap(),
            quantity: quantity("10"),
            price: price("10"),
            executed_at: Timestamp::from_unix_nanos(0),
        },
        currency: Currency::new("USD", 2).unwrap(),
    };
    let Admission::New(new) = ledger.admit(execution, Timestamp::from_unix_nanos(0)).unwrap() else {
        panic!("a new execution")
    };
    new.apply(&mut order, &mut book).unwrap();
    book
}

#[test]
fn it_buys_on_the_cross_up_and_sells_what_it_holds_while_below() {
    let (mut state, data) = (state(), data());
    let flat = Views::default();
    // The first full window, already rising, only records how the means compare.
    for (time, close) in [(10, "10"), (20, "11"), (30, "12")] {
        assert_eq!(on_bar(&mut state, &data, flat, time, close), []);
    }
    // Above at the bar before, so no cross.
    assert_eq!(on_bar(&mut state, &data, flat, 40, "13"), []);
    // Down, then up again: the cross.
    assert_eq!(on_bar(&mut state, &data, flat, 50, "9"), []);
    assert_eq!(on_bar(&mut state, &data, flat, 60, "8"), []);
    let bought = on_bar(&mut state, &data, flat, 70, "20");
    assert_eq!(
        bought,
        [Proposal {
            client_order_id: ClientOrderId::new("ma-7-1").unwrap(),
            account: account(),
            instrument: acme(),
            side: OrderSide::Buy,
            quantity: quantity("10"),
            limit: price("20"),
            phase: phase(),
            deadline: Timestamp::from_unix_nanos(170),
        }]
    );

    let book = long_book();
    let books = [&book];
    let long = Views {
        books: &books,
        ..Views::default()
    };
    // Still above: held.
    assert_eq!(on_bar(&mut state, &data, long, 80, "21"), []);
    // Below, and below again with nothing filled: asked for at each bar.
    for (time, close, id) in [(90, "5", "ma-7-2"), (100, "4", "ma-7-3")] {
        let sold = on_bar(&mut state, &data, long, time, close);
        assert_eq!(sold.len(), 1);
        assert_eq!(sold[0].client_order_id.as_str(), id);
        assert_eq!(
            (sold[0].side, sold[0].quantity, sold[0].limit),
            (OrderSide::Sell, quantity("10"), price(close))
        );
    }
}

#[test]
fn bars_that_are_not_current_fill_the_window_and_the_first_current_one_decides() {
    let (mut state, data) = (state(), data());
    let old = |time, close| Admitted {
        freshness: Freshness::Stale,
        ..bar(time, close)
    };
    // A fall to a low, then a rise: with every bar current, the last would be a cross up.
    for (time, close) in [(10, "12"), (20, "9"), (30, "8"), (40, "20")] {
        assert_eq!(
            on(
                &MovingAverageCrossover,
                &mut state,
                &data,
                Views::default(),
                &old(time, close)
            ),
            []
        );
    }
    // The window is full and the relation known: the next current bar is one more above, not a
    // cross, and a current bar after a fall and a rise is.
    assert_eq!(on_bar(&mut state, &data, Views::default(), 50, "21"), []);
    assert_eq!(on_bar(&mut state, &data, Views::default(), 60, "5"), []);
    assert_eq!(on_bar(&mut state, &data, Views::default(), 70, "5"), []);
    assert_eq!(on_bar(&mut state, &data, Views::default(), 80, "30").len(), 1);
}

#[test]
fn an_open_order_or_an_old_bar_asks_for_nothing() {
    let (mut state, data) = (state(), data());
    for (time, close) in [(10, "10"), (20, "9"), (30, "8")] {
        on_bar(&mut state, &data, Views::default(), time, close);
    }
    let placed = [PlacedOrder {
        strategy: TAG,
        order: Order::new(&place("waiting")),
    }];
    let busy = Views {
        orders: &placed,
        ..Views::default()
    };
    assert_eq!(on_bar(&mut state, &data, busy, 40, "20"), []);

    let saved = state.strategy(TAG).unwrap().state.to_vec();
    assert_eq!(on_bar(&mut state, &data, Views::default(), 40, "1"), []);
    assert_eq!(state.strategy(TAG).unwrap().state, saved, "not a new close");
}

#[test]
fn copying_and_restoring_a_full_window_give_the_same_future_without_allocating() {
    let (mut original, data) = (state(), data());
    for time in 1..=10 {
        on_bar(&mut original, &data, Views::default(), time * 10, "10");
    }
    let mut copied = state();
    copied.copy_from(&original);
    let view = original.strategy(TAG).unwrap();
    let mut restored = state();
    restored
        .restore(
            [Saved::<strategy_engine::OrderFact> {
                tag: TAG,
                state_schema_version: 1,
                state: view.state,
                timers: view.timers,
                notification: view.notification,
                pending: &[],
            }]
            .into_iter(),
        )
        .unwrap();

    let after = |state: &mut StrategyState| on_bar(state, &data, Views::default(), 110, "30");
    let expected = after(&mut original);
    assert_eq!(expected.len(), 1);
    assert_eq!(after(&mut copied), expected);
    assert_eq!(after(&mut restored), expected);

    let admitted = [bar(120, "1"), bar(130, "1"), bar(140, "50")];
    let mut out = Recorder {
        records: Vec::with_capacity(8),
        limit: None,
    };
    let measured = allocation_counter::measure(|| {
        for admitted in &admitted {
            let inputs = Inputs {
                now: admitted.observation.value.header().event_time,
                trading: Trading::Open,
                data: &data,
                views: Views::default(),
            };
            deliver(
                &mut original,
                TAG,
                &MovingAverageCrossover,
                &inputs,
                Event::Observation(admitted),
                &mut out,
            )
            .unwrap();
        }
    });
    assert_eq!(measured.count_total, 0);
    assert_eq!(out.records.len(), 1, "the last bar crosses up");
}

#[test]
fn a_registration_that_does_not_fit_is_refused() {
    assert_eq!(MovingAverageCrossover::check(&registration()), Ok(()));
    let refused = |change: &dyn Fn(&mut RegistrationSettings)| {
        let mut given = registration();
        change(&mut given);
        MovingAverageCrossover::check(&given).unwrap_err()
    };
    for (name, value) in [
        ("fast", "0"),
        ("slow", "2"),
        ("quantity", "0"),
        ("order_ttl", "0"),
        ("session", "one"),
    ] {
        assert_eq!(
            refused(&|given| {
                given.parameters.insert(name.to_owned(), value.to_owned());
            }),
            ParameterError::Parameter(name)
        );
    }
    assert_eq!(
        refused(&|given| {
            given.parameters.insert("fast_typo".to_owned(), "99".to_owned());
        }),
        ParameterError::Unknown("fast_typo".to_owned())
    );
    assert_eq!(
        refused(&|given| given.capacity.state_bytes = 71),
        ParameterError::State { needed: 72 }
    );
    assert_eq!(
        refused(&|given| given.instruments = vec!["OTHER".to_owned()]),
        ParameterError::Scope
    );
}

fn reversion_registration() -> RegistrationSettings {
    let mut given = registration();
    given.implementation = "midpoint_mean_reversion".to_owned();
    given
        .parameters
        .retain(|name, _| name != "fast" && name != "slow");
    for (name, value) in [("window", "3"), ("tick", "0.5"), ("ticks", "2")] {
        given.parameters.insert(name.to_owned(), value.to_owned());
    }
    given.capacity.state_bytes = 64;
    given
}

fn reversion_state() -> StrategyState {
    StrategyState::try_new(&Settings {
        registrations: vec![reversion_registration()],
    })
    .unwrap()
}

/// A quote with a size of ten on each side that has a price.
fn quote(time: i64, bid: Option<&str>, ask: Option<&str>) -> Admitted {
    let at = Timestamp::from_unix_nanos(time);
    let header = Header::new(acme(), SourceTag::new(1), at, at);
    let side = |at: Option<&str>| at.map(|at| (price(at), quantity("10")));
    let mut admitted = bar(time, "1");
    admitted.observation.value = Value::Quote(Quote::new(header, side(bid), side(ask)));
    if bid.is_none() || ask.is_none() {
        admitted.defects = Defects::ONE_SIDED;
    }
    admitted
}

fn on_quote(
    state: &mut StrategyState,
    data: &DataState,
    views: Views<'_>,
    time: i64,
    (bid, ask): (&str, &str),
) -> Vec<Proposal> {
    let admitted = quote(time, Some(bid), Some(ask));
    on(&MidpointMeanReversion, state, data, views, &admitted)
}

#[test]
fn it_buys_far_below_the_mean_at_the_ask_and_sells_at_a_bid_back_at_it() {
    let (mut state, data) = (reversion_state(), data());
    let flat = Views::default();
    // Nothing is decided before the window is full.
    for time in [10, 20] {
        assert_eq!(on_quote(&mut state, &data, flat, time, ("19", "21")), []);
    }
    // Midpoints 20, 20 and 18.5: the mean is 19.5, and an ask of 19 is not more than two ticks
    // of 0.5 below it.
    assert_eq!(on_quote(&mut state, &data, flat, 30, ("18", "19")), []);
    // Midpoints 20, 18.5 and 17: the mean is 18.5, and an ask of 17.25 is below 17.5.
    assert_eq!(
        on_quote(&mut state, &data, flat, 40, ("16.75", "17.25")),
        [Proposal {
            client_order_id: ClientOrderId::new("mr-7-1").unwrap(),
            account: account(),
            instrument: acme(),
            side: OrderSide::Buy,
            quantity: quantity("10"),
            limit: price("17.25"),
            phase: phase(),
            deadline: Timestamp::from_unix_nanos(140),
        }]
    );

    let book = long_book();
    let books = [&book];
    let long = Views {
        books: &books,
        ..Views::default()
    };
    // Midpoints 18.5, 17 and 17: the bid of 16.5 is below the mean, so what is held stays.
    assert_eq!(on_quote(&mut state, &data, long, 50, ("16.5", "17.5")), []);
    // Midpoints 17, 17 and 17.5: a bid of 17.5 is above the mean.
    let sold = on_quote(&mut state, &data, long, 60, ("17.5", "17.5"));
    assert_eq!(sold.len(), 1);
    assert_eq!(
        (sold[0].side, sold[0].quantity, sold[0].limit),
        (OrderSide::Sell, quantity("10"), price("17.5"))
    );
}

#[test]
fn an_open_order_or_a_quote_that_cannot_be_relied_on_asks_for_nothing() {
    let (mut state, data) = (reversion_state(), data());
    for time in [10, 20, 30] {
        on_quote(&mut state, &data, Views::default(), time, ("19", "21"));
    }
    let saved = state.strategy(TAG).unwrap().state.to_vec();
    let mut stale = quote(40, Some("9"), Some("11"));
    stale.freshness = Freshness::Stale;
    for admitted in [stale, quote(50, None, Some("11")), quote(60, Some("9"), None)] {
        let asked = on(
            &MidpointMeanReversion,
            &mut state,
            &data,
            Views::default(),
            &admitted,
        );
        assert_eq!(asked, []);
        assert_eq!(state.strategy(TAG).unwrap().state, saved);
    }

    let placed = [PlacedOrder {
        strategy: TAG,
        order: Order::new(&place("waiting")),
    }];
    let busy = Views {
        orders: &placed,
        ..Views::default()
    };
    assert_eq!(on_quote(&mut state, &data, busy, 70, ("9", "11")), []);
}

#[test]
fn restoring_a_full_window_of_midpoints_gives_the_same_future_without_allocating() {
    let (mut original, data) = (reversion_state(), data());
    for time in 1..=10 {
        on_quote(&mut original, &data, Views::default(), time * 10, ("19", "21"));
    }
    let mut copied = reversion_state();
    copied.copy_from(&original);
    let view = original.strategy(TAG).unwrap();
    let mut restored = reversion_state();
    restored
        .restore(
            [Saved::<strategy_engine::OrderFact> {
                tag: TAG,
                state_schema_version: 1,
                state: view.state,
                timers: view.timers,
                notification: view.notification,
                pending: &[],
            }]
            .into_iter(),
        )
        .unwrap();

    let after = |state: &mut StrategyState| on_quote(state, &data, Views::default(), 110, ("15", "16"));
    let expected = after(&mut original);
    assert_eq!(expected.len(), 1);
    assert_eq!(after(&mut copied), expected);
    assert_eq!(after(&mut restored), expected);

    let admitted = [
        quote(120, Some("19"), Some("21")),
        quote(130, Some("19"), Some("21")),
        quote(140, Some("9"), Some("11")),
    ];
    let mut out = Recorder {
        records: Vec::with_capacity(8),
        limit: None,
    };
    let measured = allocation_counter::measure(|| {
        for admitted in &admitted {
            let inputs = Inputs {
                now: admitted.observation.value.header().event_time,
                trading: Trading::Open,
                data: &data,
                views: Views::default(),
            };
            deliver(
                &mut original,
                TAG,
                &MidpointMeanReversion,
                &inputs,
                Event::Observation(admitted),
                &mut out,
            )
            .unwrap();
        }
    });
    assert_eq!(measured.count_total, 0);
    assert_eq!(out.records.len(), 1, "the last quote is far below the mean");
}

#[test]
fn a_reversion_registration_that_does_not_fit_is_refused() {
    assert_eq!(MidpointMeanReversion::check(&reversion_registration()), Ok(()));
    let refused = |change: &dyn Fn(&mut RegistrationSettings)| {
        let mut given = reversion_registration();
        change(&mut given);
        MidpointMeanReversion::check(&given).unwrap_err()
    };
    for (name, value) in [("window", "1"), ("tick", "0"), ("ticks", "-1")] {
        assert_eq!(
            refused(&|given| {
                given.parameters.insert(name.to_owned(), value.to_owned());
            }),
            ParameterError::Parameter(name)
        );
    }
    assert_eq!(
        refused(&|given| given.capacity.state_bytes = 63),
        ParameterError::State { needed: 64 }
    );
}
