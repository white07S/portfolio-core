//! What the driver's dispatch holds back. A run sends a command at the time it was committed,
//! so these let time, or an input, come between a command's turn and its send.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../tests/common/mod.rs"]
mod common;

mod faults;

use std::path::Path;

use common::*;
use contracts::{ClientOrderId, OrderSide, RejectCode};
use ids::{ExecutionPhase, PhaseId, SessionId};
use journal::MemoryStore;
use money::Quantity;
use node::{Code, LifecycleInput};
use orders::{OrderEvent, Status};
use rust_decimal::Decimal;
use strategy_engine::{Context as Called, Emitter, Event, Proposal, StrategyFault};

use super::*;
use crate::{Recording, Verify, read_recording};

/// Leaves one order to buy far below the market on the bid of 10.00.
struct Resting;

impl Strategy for Resting {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Called<'_>,
        _: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let Value::Quote(quote) = admitted.observation.value else {
            return Ok(());
        };
        if quote.bid.is_none_or(|(bid, _)| bid != price("10")) {
            return Ok(());
        }
        out.place(Proposal {
            client_order_id: order(),
            account: orders::Scope::new("V1", "A1").unwrap(),
            instrument: InstrumentId::new("ACME").unwrap(),
            side: OrderSide::Buy,
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            limit: price("9"),
            phase: PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            deadline: at(30 * SECOND),
        })?;
        Ok(())
    }
}

type Resting1<'a> = Driver<'a, Resting, MemoryStore>;

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

fn order() -> ClientOrderId {
    ClientOrderId::new("a").unwrap()
}

fn recording() -> Recording {
    read_recording(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/run")).unwrap()
}

/// A driver that has delivered everything before the quote of 10.00 at 3 s, and the place it
/// then committed and has not sent; with the events still to deliver.
fn placed<'a>(
    recording: &'a Recording,
    setup: &'a NodeSetup,
    settings: &'a RunSettings,
) -> (Resting1<'a>, Events) {
    block_on(async {
        let (mut driver, mut events) = compose(Backtest {
            recording,
            node: setup,
            settings,
            script: Script::new(),
            strategies: vec![(StrategyTag(1), Resting)],
            detectors: &[],
            journal: store(setup),
            runtime: runtime(),
            strategy_id: id(),
            build_id: id(),
        })
        .await
        .unwrap();
        driver.connect().await.unwrap();
        let quoted = at(3 * SECOND);
        while events.peek().unwrap().value.header().event_time < quoted
            || driver.venue_next().is_some_and(|due| due < quoted)
        {
            driver.step(&mut events).await.unwrap();
        }
        driver.move_to(quoted);
        driver.drain().await.unwrap();
        let observation = received(events.next().unwrap(), quoted);
        let source = observation.value.header().source;
        commit(
            &mut driver,
            source,
            Input::Market(MarketData::Observation(observation)),
        )
        .await;
        (driver, events)
    })
}

/// One turn over `input`, with nothing sent after it.
async fn commit(driver: &mut Resting1<'_>, source: SourceTag, input: Input) {
    driver.next.0 = External::new(source, None, input);
    driver.runner.turn(&mut driver.next).await.unwrap();
    assert!(driver.next.0.is_none());
}

/// Offers the next owed command to the guard.
fn dispatch(driver: &mut Resting1<'_>) -> Dispatched {
    block_on(driver.runner.dispatch()).unwrap()
}

fn status(driver: &Resting1<'_>) -> Status {
    driver.runner.node().read(|state| {
        let views = state.get().views();
        views.execution.get().order(&order()).unwrap().order().status()
    })
}

/// The run's own dispatch holds the command for `expected` and closes the order as never sent;
/// the run then goes to its end, and its journal verifies.
fn held_and_closed(mut driver: Resting1<'_>, events: Events, setup: &NodeSetup, expected: Code) {
    block_on(driver.drain()).unwrap();
    assert_eq!(status(&driver), Status::NeverSent);
    let config = runtime();
    let ending = finish(driver, events, config.stream, config.manifest, config.limits);
    let mut finished = block_on(ending).unwrap();
    assert_eq!(finished.not_applied, 0);

    let turns = turns_of(&mut finished.journal);
    let checks: Vec<_> = turns
        .iter()
        .enumerate()
        .filter_map(|(turn, record)| match &record.input().payload().0 {
            Input::Lifecycle(LifecycleInput::DeliveryCheck { code, .. }) => Some((turn, *code)),
            _ => None,
        })
        .collect();
    let [(held_at, code)] = checks.as_slice() else {
        panic!("{checks:?}");
    };
    assert_eq!(*code, expected);
    // The recording's later quotes were still delivered.
    assert!(
        turns
            .iter()
            .skip(held_at + 1)
            .any(|turn| { matches!(turn.input().payload().0, Input::Market(_)) })
    );
    block_on(finished.verify(Verify {
        node: setup,
        strategies: || vec![(StrategyTag(1), Resting)],
        detectors: &[],
        runtime: &config,
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
}

/// Sends the place and commits an operator's cancel of it, not sent yet.
fn cancelling(driver: &mut Resting1<'_>) {
    block_on(async {
        driver.drain().await.unwrap();
        let cancel = OperatorCommand::Cancel {
            client_order_id: order(),
        };
        operator(driver, "cancel-a", cancel).await;
    });
}

#[test]
fn a_place_sent_when_it_was_committed_is_not_held() {
    let (setup, settings) = (setup(), run_settings());
    let recording = recording();
    let (mut driver, _) = placed(&recording, &setup, &settings);
    assert!(matches!(dispatch(&mut driver), Dispatched::Sent { .. }));
}

#[test]
fn a_place_whose_reference_aged_out_is_held() {
    let (mut setup, settings) = (setup(), run_settings());
    let recording = recording();
    setup.settings.data["streams"][0]["max_age"] = serde_json::json!(SECOND + SECOND / 4);
    let (mut driver, events) = placed(&recording, &setup, &settings);
    // Well before the command's own deadline.
    driver.move_to(at(4 * SECOND + SECOND / 2));
    held_and_closed(driver, events, &setup, Code::StaleData);
}

#[test]
fn a_place_past_its_deadline_is_held() {
    let (setup, settings) = (setup(), run_settings());
    let recording = recording();
    let (mut driver, events) = placed(&recording, &setup, &settings);
    // The command's time to live is 5 s.
    driver.move_to(at(8 * SECOND));
    held_and_closed(driver, events, &setup, Code::CommandExpired);
}

/// An operator's command, over one turn with nothing sent after it.
async fn operator(driver: &mut Resting1<'_>, id: &str, command: OperatorCommand) {
    let input = Input::Operator(OperatorInput {
        command_id: CommandId::new(id).unwrap(),
        principal: PrincipalTag(driver.settings.operator),
        expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
        command,
    });
    let source = SourceTag::new(driver.settings.operator_source);
    commit(driver, source, input).await;
}

#[test]
fn a_place_whose_clearance_went_stale_is_held() {
    let (setup, settings) = (setup(), run_settings());
    let recording = recording();
    let (mut driver, events) = placed(&recording, &setup, &settings);
    // A halt and its release: the order was cleared before the restriction.
    let release = OperatorCommand::ReleaseHold {
        source: Engine::Controls,
        scope: Scope::Node,
        reason: Reason::Operator,
    };
    block_on(async {
        operator(&mut driver, "halt", OperatorCommand::Halt { scope: Scope::Node }).await;
        operator(&mut driver, "release", release).await;
    });
    held_and_closed(driver, events, &setup, Code::StaleClearance);
}

#[test]
fn a_cancel_goes_under_a_halt_and_with_a_stale_reference() {
    let (mut setup, settings) = (setup(), run_settings());
    let recording = recording();
    setup.settings.data["streams"][0]["max_age"] = serde_json::json!(SECOND + SECOND / 4);
    let (mut driver, _) = placed(&recording, &setup, &settings);
    cancelling(&mut driver);
    let halt = OperatorCommand::Halt { scope: Scope::Node };
    block_on(operator(&mut driver, "halt", halt));
    driver.move_to(at(7 * SECOND));
    assert!(matches!(dispatch(&mut driver), Dispatched::Sent { .. }));
}

#[test]
fn a_cancel_past_its_deadline_is_held() {
    let (setup, settings) = (setup(), run_settings());
    let recording = recording();
    let (mut driver, _) = placed(&recording, &setup, &settings);
    cancelling(&mut driver);
    driver.move_to(at(8 * SECOND));
    let dispatched = dispatch(&mut driver);
    assert!(
        matches!(
            dispatched,
            Dispatched::Held {
                code: Code::CommandExpired,
                ..
            }
        ),
        "{dispatched:?}"
    );
}

#[test]
fn a_cancel_the_order_no_longer_holds_is_held() {
    let (setup, settings) = (setup(), run_settings());
    let recording = recording();
    let (mut driver, _) = placed(&recording, &setup, &settings);
    cancelling(&mut driver);
    // The venue answers for the cancel before it is sent.
    let command_id = driver.runner.node().read(|state| {
        let views = state.get().views();
        views
            .execution
            .get()
            .order(&order())
            .unwrap()
            .cancel()
            .unwrap()
            .command_id
    });
    let refused = VenueFact::Order {
        scope: driver.book,
        client_order_id: order(),
        event: OrderEvent::CommandRefused {
            command_id,
            code: RejectCode::TooLate,
        },
    };
    let source = SourceTag::new(settings.venue_source);
    block_on(commit(&mut driver, source, Input::Venue(refused)));
    let dispatched = dispatch(&mut driver);
    assert!(
        matches!(
            dispatched,
            Dispatched::Held {
                code: Code::StaleClearance,
                ..
            }
        ),
        "{dispatched:?}"
    );
}

#[test]
fn a_movement_before_the_start_is_refused_before_the_first_turn() {
    let recording =
        read_recording(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/accounting_early"))
            .unwrap();
    let mut setup = setup();
    setup.settings.portfolio["books"][0]["accounting_sources"] =
        serde_json::json!([{"source": 9, "kinds": ["deposit"]}]);
    let mut settings = run_settings();
    settings.accounting = Some(crate::AccountingSettings {
        source: 9,
        max_rows: 16,
    });
    // `compose` runs no turn: the first is the start of the node, in `connect`.
    let refused = block_on(compose(Backtest {
        recording: &recording,
        node: &setup,
        settings: &settings,
        script: Script::new(),
        strategies: vec![(StrategyTag(1), Resting)],
        detectors: &[],
        journal: store(&setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }));
    assert!(matches!(
        refused,
        Err(DriverError::Accounting(AccountingFilesError::BeforeStart { id })) if id == "dep-0"
    ));
}
