#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test by panicking"
)]
#![allow(clippy::indexing_slicing, reason = "an index out of range fails the test")]

use std::sync::Arc;

use cache::State;
use clock::Timestamp;
use contracts::OrderSide;
use data_engine::{Admitted, Continuity, DataConfig, DataState, Defects, Observation, Revision, Value};
use ids::{
    ClientOrderId, EvidenceId, ExecutionId, ExecutionPhase, FeeId, InstrumentId, MovementId, PhaseId,
    SessionId,
};
use instruments::{Instrument, InstrumentSet, InstrumentSpec, PriceSign, TickTable};
use market_data::{Header, Quote, SourceTag};
use money::{Currency, Price, Quantity};
use orders::{Scope, Status};
use portfolio::{
    Balance, ConversionChange, ConversionLeg, FeeChange, FeeStatus, MovementChange, MovementKind,
    MovementTotals,
};
use rust_decimal::Decimal;
use strategy_engine::testing::{Probe, Recorded, Recorder};
use strategy_engine::{
    AttributedPosition, Context, DecisionRecord, Disposition, Emitter, Error, Event, Inputs, Intent,
    NoticeLevel, OrderFact, Output, PlacedOrder, Proposal, Refusal, Saved, Settings, SettingsError, Strategy,
    StrategyFault, StrategyState, StrategyTag, Trading, Views, deliver, record_disposition,
    split_timer_number, timer_number,
};

const SETTINGS: &str = r#"{"registrations":[
  {"tag": 2, "implementation": "probe", "version": 1, "state_schema_version": 3,
   "accounts": [{"venue": "XNAS", "account": "main"}], "instruments": ["ACME"],
   "parameters": {"depth": "5"},
   "capacity": {"state_bytes": 4, "pending": 2, "timers": 2, "emissions": 4}},
  {"tag": 1, "implementation": "probe", "version": 1, "state_schema_version": 1,
   "accounts": [{"venue": "XNAS", "account": "main"}], "instruments": ["ACME"],
   "closing_auction": true,
   "capacity": {"state_bytes": 4, "pending": 2, "timers": 1, "emissions": 4}}
]}"#;

fn settings() -> Settings {
    serde_json::from_str(SETTINGS).unwrap()
}

fn state() -> StrategyState {
    StrategyState::try_new(&settings()).unwrap()
}

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn acme() -> InstrumentId {
    InstrumentId::new("ACME").unwrap()
}

fn decimal(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}

fn data() -> DataState {
    let tick = decimal("0.01");
    let spec = InstrumentSpec::new(
        tick,
        Decimal::ONE,
        Decimal::ZERO,
        Currency::new("USD", 2).unwrap(),
        PriceSign::Positive,
    )
    .unwrap();
    let instrument = Instrument {
        id: acme(),
        spec,
        tick_table: TickTable::flat(tick).unwrap(),
    };
    let settings = serde_json::from_str(
        r#"{"capacity":{"instruments":1,"revisions":1,"streams":1},
        "streams":[{"source":1,"instrument":"ACME","revision":1,"kind":"quote",
        "continuity":"native","generation":1,"baseline_sequence":0,
        "venue":"XTST","max_age":1000,
        "bounds":{"min_price":"1","max_price":"100","max_quantity":"10"}}],
        "references":[]}"#,
    )
    .unwrap();
    DataState::try_new(&DataConfig {
        settings,
        revisions: Arc::from([Revision {
            revision: 1,
            instruments: InstrumentSet::new(vec![instrument]).unwrap(),
        }]),
        calendar: Arc::new(calendar()),
    })
    .unwrap()
}

fn calendar() -> timers::Calendar {
    let span = |start, end| timers::Interval {
        start: at(start),
        end: at(end),
    };
    let session = timers::SessionId::new(1);
    timers::Calendar::new(
        1,
        span(0, 1_000_000),
        vec![timers::SessionIntervals {
            id: session,
            intervals: vec![span(0, 500_000)],
        }],
        vec![timers::Listing {
            venue: ids::VenueId::new("XTST").unwrap(),
            instrument: acme(),
            session,
        }],
    )
    .unwrap()
}

fn admitted(instrument: &str) -> Admitted {
    let header = Header::new(
        InstrumentId::new(instrument).unwrap(),
        SourceTag::new(1),
        at(1),
        at(1),
    );
    Admitted {
        observation: Observation {
            value: Value::Quote(Quote::new(header, None, None)),
            revision: 1,
            generation: 1,
            sequence: 1,
        },
        continuity: Continuity::Native,
        defects: Defects::NONE,
        missing: None,
        freshness: data_engine::Freshness::Current,
    }
}

fn order(text: &str) -> ClientOrderId {
    ClientOrderId::new(text).unwrap()
}

fn proposal(phase: ExecutionPhase, deadline: i64) -> Proposal {
    Proposal {
        client_order_id: order("o-1"),
        account: Scope::new("XNAS", "main").unwrap(),
        instrument: acme(),
        side: OrderSide::Buy,
        quantity: Quantity::from_decimal(decimal("1")).unwrap(),
        limit: Price::from_decimal(decimal("10")).unwrap(),
        phase: PhaseId {
            session: SessionId::new(1),
            occurrence: 20,
            phase,
        },
        deadline: at(deadline),
    }
}

fn probe() -> Probe {
    Probe {
        proposal: proposal(ExecutionPhase::Continuous, 1_000),
        timer: 0,
        timer_after: 50,
    }
}

fn observe<S: Strategy>(
    state: &mut StrategyState,
    tag: u16,
    strategy: &S,
    trading: Trading,
    now: i64,
    out: &mut Recorder,
) -> Result<(), Error<<Recorder as Output>::Error>> {
    let data = data();
    let inputs = Inputs {
        now: at(now),
        trading,
        data: &data,
        views: Views::default(),
    };
    deliver(
        state,
        StrategyTag(tag),
        strategy,
        &inputs,
        Event::Observation(&admitted("ACME")),
        out,
    )
}

fn fire(
    state: &mut StrategyState,
    tag: u16,
    local: u16,
    scheduled_at: i64,
    now: i64,
    trading: Trading,
    out: &mut Recorder,
) -> Result<(), Error<<Recorder as Output>::Error>> {
    let data = data();
    let inputs = Inputs {
        now: at(now),
        trading,
        data: &data,
        views: Views::default(),
    };
    deliver(
        state,
        StrategyTag(tag),
        &probe(),
        &inputs,
        Event::Timer {
            local,
            scheduled_at: at(scheduled_at),
        },
        out,
    )
}

fn counts(state: &StrategyState, tag: u16) -> [u8; 3] {
    let view = state.strategy(StrategyTag(tag)).unwrap();
    [view.state[0], view.state[1], view.state[2]]
}

#[test]
fn a_valid_callback_emits_with_the_registered_tag_and_owns_its_timer() {
    let mut state = state();
    let mut out = Recorder::default();
    observe(&mut state, 2, &probe(), Trading::Open, 100, &mut out).unwrap();
    assert_eq!(
        out.records,
        [
            Recorded::Intent(Intent::Place {
                strategy: StrategyTag(2),
                proposal: probe().proposal
            }),
            Recorded::Schedule {
                strategy: StrategyTag(2),
                local: 0,
                deadline: at(150)
            },
        ]
    );
    assert_eq!(counts(&state, 2), [1, 0, 0]);
    assert_eq!(counts(&state, 1), [0, 0, 0], "no other strategy's state changes");
    assert_eq!(
        state.strategy(StrategyTag(2)).unwrap().timers,
        [Some(at(150)), None]
    );
    // Strategies' timers do not share ids.
    assert_ne!(timer_number(StrategyTag(1), 0), timer_number(StrategyTag(2), 0));
    assert_eq!(
        split_timer_number(timer_number(StrategyTag(2), 7)),
        (StrategyTag(2), 7)
    );

    // Armed again after a failed turn: the new firing is the strategy's, the old one is not.
    state.timer_rearmed(StrategyTag(2), 0, at(160));
    state.timer_rearmed(StrategyTag(2), 9, at(160));
    let timers = state.strategy(StrategyTag(2)).unwrap().timers;
    assert_eq!(timers, [Some(at(160)), None]);
    assert_eq!(
        fire(
            &mut state,
            2,
            0,
            150,
            160,
            Trading::Open,
            &mut Recorder::default()
        ),
        Err(Error::UnknownTimer)
    );
    state.timer_rearmed(StrategyTag(2), 0, at(150));

    let mut out = Recorder::default();
    fire(&mut state, 2, 0, 150, 150, Trading::Open, &mut out).unwrap();
    assert_eq!(counts(&state, 2), [1, 1, 0]);
    assert_eq!(state.strategy(StrategyTag(2)).unwrap().timers, [None, None]);
    // The same firing again is not one the strategy armed.
    assert_eq!(
        fire(&mut state, 2, 0, 150, 151, Trading::Open, &mut out),
        Err(Error::UnknownTimer)
    );
}

#[test]
fn an_observation_of_another_instrument_is_not_delivered() {
    let mut state = state();
    let data = data();
    let inputs = Inputs {
        now: at(1),
        trading: Trading::Open,
        data: &data,
        views: Views::default(),
    };
    let mut out = Recorder::default();
    deliver(
        &mut state,
        StrategyTag(2),
        &probe(),
        &inputs,
        Event::Observation(&admitted("OTHER")),
        &mut out,
    )
    .unwrap();
    assert!(out.records.is_empty());
    assert_eq!(counts(&state, 2), [0, 0, 0]);
}

/// Proposes whatever its fields say, then asks for one timer action.
struct Scripted {
    proposal: Proposal,
    timer: Option<(u16, i64)>,
    cancel: Option<u16>,
}

impl Strategy for Scripted {
    fn on_event<O: Output>(
        &self,
        _: &Context<'_>,
        _: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let placed = out.place(self.proposal)?;
        let timer = match self.timer {
            Some((local, deadline)) => out.schedule_timer(local, at(deadline))?,
            None => Disposition::Accepted,
        };
        let cancelled = match self.cancel {
            Some(local) => out.cancel_timer(local)?,
            None => Disposition::Accepted,
        };
        // Report what happened through the first state byte of nothing: refusals are values.
        assert!(matches!(placed, Disposition::Accepted | Disposition::Refused(_)));
        let _ = (timer, cancelled);
        Ok(())
    }
}

fn refusals(out: &Recorder) -> Vec<Refusal> {
    out.records
        .iter()
        .filter_map(|record| match record {
            Recorded::Refused(_, refusal, _) => Some(*refusal),
            Recorded::Intent(_)
            | Recorded::Schedule { .. }
            | Recorded::Cancel { .. }
            | Recorded::Hold(..)
            | Recorded::Decision(..)
            | Recorded::Notice(..) => None,
        })
        .collect()
}

fn scripted(proposal: Proposal, timer: Option<(u16, i64)>, cancel: Option<u16>) -> Scripted {
    Scripted {
        proposal,
        timer,
        cancel,
    }
}

#[test]
fn every_refusal_leaves_a_coded_disposition_and_no_intent() {
    let good = proposal(ExecutionPhase::Continuous, 1_000);
    let run = |tag, strategy: Scripted, trading| {
        let mut state = state();
        let mut out = Recorder::default();
        observe(&mut state, tag, &strategy, trading, 100, &mut out).unwrap();
        out
    };

    let mut other_account = good;
    other_account.account = Scope::new("XNAS", "other").unwrap();
    let out = run(2, scripted(other_account, None, None), Trading::Open);
    assert_eq!(refusals(&out), [Refusal::StrategyScope]);
    assert!(out.records.iter().all(|r| !matches!(r, Recorded::Intent(_))));

    let mut other_instrument = good;
    other_instrument.instrument = InstrumentId::new("OTHER").unwrap();
    let out = run(2, scripted(other_instrument, None, None), Trading::Open);
    assert_eq!(refusals(&out), [Refusal::StrategyScope]);

    let auction = proposal(ExecutionPhase::ClosingAuction, 1_000);
    let out = run(2, scripted(auction, None, None), Trading::Open);
    assert_eq!(refusals(&out), [Refusal::UnsupportedIntent]);
    // Tag 1 is registered for the closing auction.
    let out = run(1, scripted(auction, None, None), Trading::Open);
    assert!(refusals(&out).is_empty());

    let out = run(2, scripted(good, None, None), Trading::Halted);
    assert_eq!(refusals(&out), [Refusal::TradingHalted]);
    let out = run(2, scripted(good, None, None), Trading::ReduceOnly);
    assert!(refusals(&out).is_empty(), "risk classifies a reduce-only order");

    let expired = proposal(ExecutionPhase::Continuous, 100);
    let out = run(2, scripted(expired, None, None), Trading::Open);
    assert_eq!(refusals(&out), [Refusal::IntentExpired]);

    // A timer in the past, beyond the strategy's timers, and the reserved notification timer.
    for (timer, cancel) in [
        (Some((0, 100)), None),
        (Some((2, 500)), None),
        (Some((u16::MAX, 500)), None),
    ] {
        let out = run(2, scripted(good, timer, cancel), Trading::Open);
        assert_eq!(refusals(&out), [Refusal::InvalidTimer], "{timer:?}");
    }
    // Another strategy's timer cannot be named: tag 1 owns only timer 0.
    let out = run(1, scripted(good, None, Some(1)), Trading::Open);
    assert_eq!(refusals(&out), [Refusal::InvalidTimer]);
    // Cancelling one's own timer that is not armed does nothing.
    let out = run(2, scripted(good, None, Some(1)), Trading::Open);
    assert!(refusals(&out).is_empty());
}

#[test]
fn a_cancel_and_facts_reach_a_halted_strategy() {
    let mut state = state();
    let mut out = Recorder::default();
    record_disposition(
        &mut state,
        StrategyTag(2),
        OrderFact {
            client_order_id: order("o-9"),
            status: Status::Rejected,
        },
        at(100),
        &mut out,
    )
    .unwrap();
    // Not delivered yet; the notification timer is armed for the earliest time after now.
    assert_eq!(counts(&state, 2), [0, 0, 0]);
    assert_eq!(
        out.records,
        [Recorded::Schedule {
            strategy: StrategyTag(2),
            local: u16::MAX,
            deadline: at(101)
        }]
    );
    assert_eq!(
        state.strategy(StrategyTag(2)).unwrap().notification,
        Some(at(101))
    );

    let mut out = Recorder::default();
    fire(&mut state, 2, u16::MAX, 101, 101, Trading::Halted, &mut out).unwrap();
    assert_eq!(counts(&state, 2), [0, 0, 1]);
    assert_eq!(
        out.records,
        [Recorded::Intent(Intent::Cancel {
            strategy: StrategyTag(2),
            client_order_id: order("o-9")
        })]
    );
    assert_eq!(state.strategy(StrategyTag(2)).unwrap().notification, None);
}

#[test]
fn pending_facts_are_delivered_one_per_firing_in_order_and_the_queue_is_bounded() {
    let mut state = state();
    let mut out = Recorder::default();
    for (text, now) in [("o-1", 100), ("o-2", 100)] {
        let fact = OrderFact {
            client_order_id: order(text),
            status: Status::Filled,
        };
        record_disposition(&mut state, StrategyTag(2), fact, at(now), &mut out).unwrap();
    }
    // One notification timer only.
    assert_eq!(out.records.len(), 1);
    let fact = OrderFact {
        client_order_id: order("o-3"),
        status: Status::Filled,
    };
    assert_eq!(
        record_disposition(&mut state, StrategyTag(2), fact, at(100), &mut out),
        Err(Error::PendingFull)
    );

    let mut out = Recorder::default();
    fire(&mut state, 2, u16::MAX, 101, 101, Trading::Open, &mut out).unwrap();
    assert_eq!(
        out.records,
        [
            Recorded::Intent(Intent::Cancel {
                strategy: StrategyTag(2),
                client_order_id: order("o-1")
            }),
            Recorded::Schedule {
                strategy: StrategyTag(2),
                local: u16::MAX,
                deadline: at(102)
            },
        ]
    );
    let mut out = Recorder::default();
    fire(&mut state, 2, u16::MAX, 102, 102, Trading::Open, &mut out).unwrap();
    assert_eq!(out.records.len(), 1, "the last firing does not rearm");
    assert_eq!(state.strategy(StrategyTag(2)).unwrap().pending().count(), 0);
}

#[test]
fn a_failing_output_or_a_spent_budget_abandons_the_turn() {
    let mut state = state();
    let mut out = Recorder {
        limit: Some(1),
        ..Recorder::default()
    };
    // The place fits; the timer does not.
    assert!(matches!(
        observe(&mut state, 2, &probe(), Trading::Open, 100, &mut out),
        Err(Error::Output(_))
    ));

    // Five requests with a budget of four.
    struct Busy;
    impl Strategy for Busy {
        fn on_event<O: Output>(
            &self,
            _: &Context<'_>,
            _: &mut [u8],
            out: &mut Emitter<'_, O>,
        ) -> Result<(), StrategyFault> {
            for _ in 0..5 {
                out.cancel(ClientOrderId::new("o").unwrap())?;
            }
            Ok(())
        }
    }
    let mut out = Recorder::default();
    assert_eq!(
        observe(&mut state, 2, &Busy, Trading::Open, 100, &mut out),
        Err(Error::OutputBudget)
    );
    assert_eq!(out.records.len(), 4);

    struct Faulty;
    impl Strategy for Faulty {
        fn on_event<O: Output>(
            &self,
            _: &Context<'_>,
            _: &mut [u8],
            _: &mut Emitter<'_, O>,
        ) -> Result<(), StrategyFault> {
            Err(StrategyFault)
        }
    }
    assert_eq!(
        observe(
            &mut state,
            2,
            &Faulty,
            Trading::Open,
            100,
            &mut Recorder::default()
        ),
        Err(Error::Fault(StrategyFault))
    );
    assert_eq!(
        observe(
            &mut state,
            9,
            &Faulty,
            Trading::Open,
            100,
            &mut Recorder::default()
        ),
        Err(Error::Unregistered)
    );
}

fn run_sequence(state: &mut StrategyState, out: &mut Recorder) {
    observe(state, 2, &probe(), Trading::Open, 100, out).unwrap();
    observe(state, 1, &probe(), Trading::Open, 101, out).unwrap();
    let fact = OrderFact {
        client_order_id: order("o-7"),
        status: Status::Cancelled,
    };
    record_disposition(state, StrategyTag(2), fact, at(102), out).unwrap();
}

fn same(a: &StrategyState, b: &StrategyState) {
    for (a, b) in a.strategies().zip(b.strategies()) {
        assert_eq!(a.tag, b.tag);
        assert_eq!(a.state, b.state);
        assert_eq!(a.timers, b.timers);
        assert_eq!(a.notification, b.notification);
        assert!(a.pending().eq(b.pending()));
    }
}

#[test]
fn copying_and_restoring_give_the_same_state_and_the_same_future() {
    let mut original = state();
    run_sequence(&mut original, &mut Recorder::default());

    let mut copy = state();
    copy.copy_from(&original);
    same(&original, &copy);

    // A copy made of stale state is replaced entirely, counters and queues included.
    let mut stale = state();
    run_sequence(&mut stale, &mut Recorder::default());
    observe(
        &mut stale,
        2,
        &probe(),
        Trading::Open,
        200,
        &mut Recorder::default(),
    )
    .unwrap();
    stale.copy_from(&original);
    same(&original, &stale);

    // The saved form restores into a fresh partition.
    let pending: Vec<Vec<OrderFact>> = original
        .strategies()
        .map(|view| view.pending().collect())
        .collect();
    let saved: Vec<Saved<'_>> = original
        .strategies()
        .zip(&pending)
        .map(|(view, pending)| Saved {
            tag: view.tag,
            state_schema_version: view.state_schema_version,
            state: view.state,
            timers: view.timers,
            notification: view.notification,
            pending,
        })
        .collect();
    let mut restored = state();
    restored.restore(saved.iter().copied()).unwrap();
    same(&original, &restored);

    // A wrong schema version or a missing strategy is refused and changes nothing.
    let mut wrong = saved.clone();
    wrong[0].state_schema_version += 1;
    let before = counts(&restored, 2);
    assert!(restored.restore(wrong.iter().copied()).is_err());
    assert_eq!(counts(&restored, 2), before);
    let mut short = saved;
    short.pop();
    assert!(restored.restore(short.iter().copied()).is_err());
    same(&original, &restored);

    // The same next events do the same in both.
    let advance = |state: &mut StrategyState| {
        let mut out = Recorder::default();
        fire(state, 2, u16::MAX, 103, 103, Trading::Open, &mut out).unwrap();
        fire(state, 2, 0, 150, 150, Trading::Open, &mut out).unwrap();
        out
    };
    assert_eq!(advance(&mut original).records, advance(&mut restored).records);
    same(&original, &restored);
}

#[test]
fn nothing_allocates_after_construction_with_every_slot_full() {
    let mut source = state();
    let data = data();
    let mut out = Recorder {
        records: Vec::with_capacity(64),
        limit: None,
    };
    run_sequence(&mut source, &mut Recorder::default());
    let fact = OrderFact {
        client_order_id: order("o-8"),
        status: Status::Filled,
    };
    record_disposition(&mut source, StrategyTag(2), fact, at(103), &mut out).unwrap();
    out.records.clear();
    let mut target = state();
    let inputs = Inputs {
        now: at(104),
        trading: Trading::Open,
        data: &data,
        views: Views::default(),
    };
    let observation = admitted("ACME");
    let info = allocation_counter::measure(|| {
        target.copy_from(&source);
        deliver(
            &mut target,
            StrategyTag(2),
            &probe(),
            &inputs,
            Event::Observation(&observation),
            &mut out,
        )
        .unwrap();
        deliver(
            &mut target,
            StrategyTag(2),
            &probe(),
            &inputs,
            Event::Timer {
                local: u16::MAX,
                scheduled_at: at(103),
            },
            &mut out,
        )
        .unwrap();
        target.copy_from(&source);
    });
    assert_eq!(info.count_total, 0);
    same(&target, &source);
}

#[test]
fn settings_are_checked_at_startup() {
    let mutated = |from: &str, to: &str| -> Result<StrategyState, SettingsError> {
        StrategyState::try_new(&serde_json::from_str(&SETTINGS.replacen(from, to, 1)).unwrap())
    };
    assert_eq!(
        mutated("\"tag\": 1", "\"tag\": 2").err(),
        Some(SettingsError::DuplicateTag { registration: 1 })
    );
    assert_eq!(
        mutated("\"state_bytes\": 4", "\"state_bytes\": 0").err(),
        Some(SettingsError::Capacity { registration: 0 })
    );
    assert_eq!(
        mutated("\"timers\": 2", "\"timers\": 65535").err(),
        Some(SettingsError::Capacity { registration: 0 })
    );
    assert_eq!(
        mutated("\"implementation\": \"probe\"", "\"implementation\": \"\"").err(),
        Some(SettingsError::Implementation { registration: 0 })
    );
    assert_eq!(
        mutated("\"ACME\"]", "\"ACME\", \"ACME\"]").err(),
        Some(SettingsError::Scope { registration: 0 })
    );
    assert_eq!(
        mutated("\"instruments\": [\"ACME\"]", "\"instruments\": []").err(),
        Some(SettingsError::NoScope { registration: 0 })
    );
    assert!(serde_json::from_str::<Settings>(&SETTINGS.replacen("\"tag\"", "\"tagg\"", 1)).is_err());
    assert!(
        serde_json::from_str::<Settings>(&SETTINGS.replacen("\"tag\": 2,", "\"tag\": 2, \"extra\": 1,", 1))
            .is_err()
    );
    let mut invalid: serde_json::Value = serde_json::from_str(SETTINGS).unwrap();
    invalid["registrations"][0]["record"] = serde_json::json!("true");
    assert!(serde_json::from_value::<Settings>(invalid).is_err());
    // Observation-only operation is an empty list.
    let empty: Settings = serde_json::from_str(r#"{"registrations": []}"#).unwrap();
    assert_eq!(StrategyState::try_new(&empty).unwrap().strategies().count(), 0);
    // Registration order is ascending tag, whatever the manifest says.
    let tags: Vec<_> = state().strategies().map(|view| view.tag).collect();
    assert_eq!(tags, [StrategyTag(1), StrategyTag(2)]);
    assert_eq!(
        state().strategy(StrategyTag(2)).unwrap().parameters.get("depth"),
        Some("5")
    );
}

#[test]
fn refusal_codes_are_stable_and_distinct() {
    let names: Vec<_> = Refusal::ALL.iter().map(|refusal| refusal.wire_name()).collect();
    assert_eq!(
        names,
        [
            "strategy_scope",
            "unsupported_intent",
            "trading_halted",
            "invalid_timer",
            "intent_expired",
            "record_disabled"
        ]
    );
}

#[test]
fn sizes_are_pinned() {
    assert_eq!(size_of::<Proposal>(), 192);
    assert_eq!(size_of::<Intent>(), 200);
    assert_eq!(size_of::<OrderFact>(), 38);
    assert_eq!(size_of::<StrategyTag>(), 2);
    assert_eq!(size_of::<DecisionRecord>(), 144);
}

/// Reads each view once and writes what it saw into its state: byte 0 own orders, byte 1
/// the permitted book, byte 2 the other account's book, byte 3 attributed positions.
struct Reader;

impl Strategy for Reader {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let main = Scope::new("XNAS", "main").unwrap();
        let other = Scope::new("XNAS", "other").unwrap();
        let first = context.orders.get(&order("o-1"));
        state[0] = u8::try_from(context.orders.iter().count()).unwrap();
        state[1] = u8::from(context.accounts.book(&main).is_some());
        state[2] = u8::from(context.accounts.book(&other).is_some());
        state[3] = u8::try_from(context.attribution.positions().count()).unwrap();
        out.notice(NoticeLevel::Info, first.map(|order| *order.client_order_id()))?;
        Ok(())
    }
}

/// Own and foreign orders, a permitted and a foreign book, and attributed positions.
struct Fixture {
    placed: [PlacedOrder; 2],
    main: portfolio::Book,
    other: portfolio::Book,
    attribution: [AttributedPosition; 3],
}

fn fixture() -> Fixture {
    let place = |id: &str| {
        let place = orders::PlaceOrder::new(
            ids::CommandId::new("c-1").unwrap(),
            order(id),
            Scope::new("XNAS", "main").unwrap(),
            acme(),
            OrderSide::Buy,
            Quantity::from_decimal(decimal("1")).unwrap(),
            None,
            proposal(ExecutionPhase::Continuous, 1_000).phase,
            1_000,
        );
        orders::Order::new(&place)
    };
    let placed = [
        PlacedOrder {
            strategy: StrategyTag(2),
            order: place("o-1"),
        },
        PlacedOrder {
            strategy: StrategyTag(1),
            order: place("o-9"),
        },
    ];
    let limits = portfolio::Limits {
        positions: 1,
        lots_per_position: 1,
        currencies: 1,
        accounting_identities: 1,
        waiting_fees: 1,
    };
    let main = portfolio::Book::new(Scope::new("XNAS", "main").unwrap(), limits, Vec::new()).unwrap();
    let other = portfolio::Book::new(Scope::new("XNAS", "other").unwrap(), limits, Vec::new()).unwrap();
    let position = |strategy| AttributedPosition {
        strategy: StrategyTag(strategy),
        instrument: acme(),
        quantity: decimal("3"),
    };
    Fixture {
        placed,
        main,
        other,
        attribution: [position(2), position(1), position(1)],
    }
}

#[test]
fn a_callback_reads_its_own_orders_its_permitted_books_and_its_attribution() {
    let fixture = fixture();
    let books = [&fixture.main, &fixture.other];
    let data = data();
    let inputs = Inputs {
        now: at(100),
        trading: Trading::Open,
        data: &data,
        views: Views {
            orders: &fixture.placed,
            books: &books,
            attribution: &fixture.attribution,
        },
    };
    let mut state = state();
    let mut out = Recorder::default();
    deliver(
        &mut state,
        StrategyTag(2),
        &Reader,
        &inputs,
        Event::Observation(&admitted("ACME")),
        &mut out,
    )
    .unwrap();
    let view = state.strategy(StrategyTag(2)).unwrap();
    assert_eq!(
        view.state,
        [1, 1, 0, 1],
        "its own order only, its own account, its own positions"
    );
    assert_eq!(
        out.records,
        [Recorded::Notice(
            StrategyTag(2),
            NoticeLevel::Info,
            Some(order("o-1"))
        )]
    );
}

#[test]
fn a_decision_spends_one_emission_even_when_disabled_and_leaves_other_dispositions_alone() {
    struct Explain(DecisionRecord);
    impl Strategy for Explain {
        fn on_event<O: Output>(
            &self,
            context: &Context<'_>,
            _: &mut [u8],
            out: &mut Emitter<'_, O>,
        ) -> Result<(), StrategyFault> {
            assert_eq!(
                out.schedule_timer(0, context.now)?,
                Disposition::Refused(Refusal::InvalidTimer)
            );
            let expected = if context.tag == StrategyTag(2) {
                Disposition::Accepted
            } else {
                Disposition::Refused(Refusal::RecordDisabled)
            };
            assert_eq!(out.record(self.0)?, expected);
            assert_eq!(out.cancel(order("o-1"))?, Disposition::Accepted);
            Ok(())
        }
    }

    let decision = DecisionRecord {
        code: u16::MAX,
        order: Some(order("o-1")),
        values: [Some(i64::MIN), Some(0), Some(i64::MAX), None],
        instrument: Some(acme()),
    };
    let mut settings = settings();
    settings.registrations[0].record = true; // tag 2, before sorting
    for budget in [3, 2] {
        for registration in &mut settings.registrations {
            registration.capacity.emissions = budget;
        }
        let mut state = StrategyState::try_new(&settings).unwrap();
        for tag in [StrategyTag(1), StrategyTag(2)] {
            let inputs = Inputs {
                now: at(100),
                trading: Trading::Halted,
                data: &data(),
                views: Views::default(),
            };
            let observation = admitted("ACME");
            let mut out = Recorder {
                records: Vec::with_capacity(3),
                limit: None,
            };
            let info = allocation_counter::measure(|| {
                let result = deliver(
                    &mut state,
                    tag,
                    &Explain(decision),
                    &inputs,
                    Event::Observation(&observation),
                    &mut out,
                );
                assert_eq!(
                    result,
                    if budget == 3 {
                        Ok(())
                    } else {
                        Err(Error::OutputBudget)
                    }
                );
            });
            assert_eq!(info.count_total, 0);
            let mut expected = vec![Recorded::Refused(tag, Refusal::InvalidTimer, None)];
            if tag == StrategyTag(2) {
                expected.push(Recorded::Decision(tag, decision));
            }
            if budget == 3 {
                expected.push(Recorded::Intent(Intent::Cancel {
                    strategy: tag,
                    client_order_id: order("o-1"),
                }));
            }
            assert_eq!(out.records, expected);
        }
    }
}

#[test]
fn a_notice_counts_against_the_callbacks_emissions() {
    struct Chatty;
    impl Strategy for Chatty {
        fn on_event<O: Output>(
            &self,
            _: &Context<'_>,
            _: &mut [u8],
            out: &mut Emitter<'_, O>,
        ) -> Result<(), StrategyFault> {
            for _ in 0..5 {
                out.notice(NoticeLevel::Warning, None)?;
            }
            Ok(())
        }
    }
    let mut state = state();
    let mut out = Recorder::default();
    assert_eq!(
        observe(&mut state, 2, &Chatty, Trading::Open, 100, &mut out),
        Err(Error::OutputBudget)
    );
}

#[test]
fn reading_the_views_and_raising_notices_allocates_nothing() {
    let fixture = fixture();
    let books = [&fixture.main, &fixture.other];
    let data = data();
    let inputs = Inputs {
        now: at(100),
        trading: Trading::Open,
        data: &data,
        views: Views {
            orders: &fixture.placed,
            books: &books,
            attribution: &fixture.attribution,
        },
    };
    let mut state = state();
    let mut out = Recorder {
        records: Vec::with_capacity(64),
        limit: None,
    };
    let observation = admitted("ACME");
    let info = allocation_counter::measure(|| {
        deliver(
            &mut state,
            StrategyTag(2),
            &Reader,
            &inputs,
            Event::Observation(&observation),
            &mut out,
        )
        .unwrap();
    });
    assert_eq!(info.count_total, 0);
    assert_eq!(state.strategy(StrategyTag(2)).unwrap().state, [1, 1, 0, 1]);
    assert_eq!(out.records.len(), 1);
}

/// Counts the fees, the movements and the conversions it is told of.
struct Tally;

impl Strategy for Tally {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        _: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        match context.event {
            Event::Fee { .. } => state[0] = state[0].saturating_add(1),
            Event::Movement(_) => state[1] = state[1].saturating_add(1),
            Event::Conversion(_) => state[2] = state[2].saturating_add(1),
            Event::Observation(_) | Event::Timer { .. } | Event::Order(_) => {}
        }
        Ok(())
    }
}

#[test]
fn accounting_facts_reach_the_account_and_an_applied_fee_only_its_owner() {
    let usd = Currency::new("USD", 2).unwrap();
    let balance = Balance::new(decimal("1"), usd);
    let fee = |account: &str, status| FeeChange {
        scope: Scope::new("XNAS", account).unwrap(),
        id: FeeId::new("fee-1").unwrap(),
        execution: ExecutionId::new("exec-1").unwrap(),
        order: None,
        evidence: EvidenceId::new("statement-1").unwrap(),
        amount: balance,
        status,
        deadline: None,
        cash_delta: Decimal::ZERO,
        cash: Decimal::ZERO,
        applied_fees: Decimal::ZERO,
        waiting: Decimal::ZERO,
        net_income: Decimal::ZERO,
        revision: 1,
    };
    let movement = |account: &str| MovementChange {
        scope: Scope::new("XNAS", account).unwrap(),
        id: MovementId::new("move-1").unwrap(),
        kind: MovementKind::Deposit,
        evidence: EvidenceId::new("statement-1").unwrap(),
        amount: balance,
        cash: Decimal::ONE,
        totals: MovementTotals::restored(
            usd,
            Decimal::ONE,
            Decimal::ZERO,
            Decimal::ZERO,
            Decimal::ZERO,
            Decimal::ZERO,
            Decimal::ZERO,
        ),
        net_income: Decimal::ZERO,
        revision: 1,
    };
    let leg = |amount| ConversionLeg {
        amount,
        cash: Decimal::ONE,
        converted: Decimal::ONE,
    };
    let conversion = |account: &str| ConversionChange {
        scope: Scope::new("XNAS", account).unwrap(),
        id: MovementId::new("fx-1").unwrap(),
        evidence: EvidenceId::new("statement-1").unwrap(),
        sold: leg(Balance::new(decimal("-1"), usd)),
        bought: leg(Balance::new(decimal("1"), Currency::new("EUR", 2).unwrap())),
        revision: 1,
    };
    let (converted, converted_elsewhere) = (conversion("main"), conversion("other"));
    let (mut state, data, mut out) = (state(), data(), Recorder::default());
    let inputs = Inputs {
        now: at(1),
        trading: Trading::Halted,
        data: &data,
        views: Views::default(),
    };
    let owner = Some(StrategyTag(2));
    let (waiting, applied, elsewhere) = (
        fee("main", FeeStatus::Waiting),
        fee("main", FeeStatus::Applied),
        fee("other", FeeStatus::Overdue),
    );
    let (here, there) = (movement("main"), movement("other"));
    let counted = allocation_counter::measure(|| {
        for tag in [1, 2] {
            for event in [
                Event::Fee {
                    change: &waiting,
                    owner,
                },
                Event::Fee {
                    change: &applied,
                    owner,
                },
                Event::Fee {
                    change: &elsewhere,
                    owner: None,
                },
                Event::Movement(&here),
                Event::Movement(&there),
                Event::Conversion(&converted),
                Event::Conversion(&converted_elsewhere),
            ] {
                deliver(&mut state, StrategyTag(tag), &Tally, &inputs, event, &mut out).unwrap();
            }
        }
    });
    assert_eq!(counted.count_total, 0);
    // A waiting fee has no verified owner yet; the applied one is its owner's alone.
    assert_eq!(counts(&state, 1), [1, 1, 1]);
    assert_eq!(counts(&state, 2), [2, 1, 1]);
}
