//! The strategy engine's output over the node's emitter, and its partition's saved form.

#![allow(clippy::unwrap_used, reason = "test helpers fail the test by panicking")]
#![allow(
    clippy::wildcard_enum_match_arm,
    reason = "tests pick the variants they look at"
)]

use cache::State;
use clock::Timestamp;
use ids::{ClientOrderId, CommandId};
use journal::{RecordSeq, TurnId};
use node::{
    Chain, Code, Correlation, Engine, HoldRequest, Input, LifecycleInput, Mailbox, Message, Persist, Reason,
    Restriction, Scope, Severity, TimerRequest, refusal_code, strategy_timer,
};
use orders::Status;
use strategy_engine::{
    Hold, Intent, NoticeLevel, OrderFact, Output, Refusal, Settings, StrategyState, StrategyTag, timer_number,
};

#[derive(Debug)]
struct Strategies;

impl Chain for Strategies {
    type Intent = Intent;
    type Passed = ();
    type Cleared = ();
    type Command = ();
    fn is_cancel((): &()) -> bool {
        false
    }
    fn command_id((): &()) -> CommandId {
        CommandId::new("command-1").unwrap()
    }
}

fn settings() -> Settings {
    serde_json::from_str(
        r#"{"registrations":[
        {"tag": 3, "implementation": "probe", "version": 1, "state_schema_version": 1,
         "accounts": [{"venue": "XNAS", "account": "main"}], "instruments": ["ACME"],
         "capacity": {"state_bytes": 3, "pending": 2, "timers": 2, "emissions": 4}}]}"#,
    )
    .unwrap()
}

fn at(nanos: i64) -> Timestamp {
    Timestamp::from_unix_nanos(nanos)
}

#[test]
fn the_emitter_maps_every_output_to_one_bus_message_of_the_strategy() {
    let mut mailbox = Mailbox::<Strategies>::new(16).unwrap();
    let turn = TurnId::new(RecordSeq::new(1).unwrap()).unwrap();
    mailbox
        .begin(turn, Input::Lifecycle(LifecycleInput::Start))
        .unwrap();
    let tag = StrategyTag(3);
    let order = ClientOrderId::new("o-1").unwrap();
    let decision = strategy_engine::DecisionRecord {
        code: 4,
        order: Some(order),
        values: [Some(10), None, None, None],
        instrument: None,
    };
    {
        let mut out = mailbox.strategy();
        Output::intent(
            &mut out,
            Intent::Cancel {
                strategy: tag,
                client_order_id: order,
            },
        )
        .unwrap();
        Output::schedule_timer(&mut out, tag, 1, at(50)).unwrap();
        Output::cancel_timer(&mut out, tag, 1).unwrap();
        Output::hold(&mut out, tag, Hold::ReduceOnly).unwrap();
        Output::refused(&mut out, tag, Refusal::IntentExpired, Some(order)).unwrap();
        Output::notice(&mut out, tag, NoticeLevel::Info, None).unwrap();
        Output::record(&mut out, tag, decision).unwrap();
    }
    let mut messages = Vec::new();
    while let Some(delivery) = mailbox.deliver() {
        messages.push(delivery.message);
    }
    let [
        Message::Input(_),
        Message::Intent(Intent::Cancel {
            strategy,
            client_order_id,
        }),
        Message::Timer(TimerRequest::Schedule { id, deadline }),
        Message::Timer(TimerRequest::Cancel { id: cancelled }),
        Message::HoldRequest(hold),
        Message::Notice(notice),
        Message::Notice(raised),
        Message::StrategyRecord(record),
    ] = messages.as_slice()
    else {
        panic!("{messages:?}");
    };
    assert_eq!((*strategy, *client_order_id), (tag, order));
    assert_eq!((record.strategy, record.decision), (tag, decision));
    assert_eq!((*id, *deadline), (strategy_timer(timer_number(tag, 1)), at(50)));
    assert_eq!(cancelled, id);
    assert_eq!(
        *hold,
        HoldRequest {
            source: Engine::Strategy,
            scope: Scope::Strategy(tag),
            reason: Reason::Strategy,
            restriction: Restriction::ReduceOnly,
        }
    );
    assert_eq!(notice.source, Engine::Strategy);
    assert_eq!(
        (notice.severity, notice.code, notice.scope),
        (Severity::Warning, Code::IntentExpired, Scope::Strategy(tag))
    );
    assert_eq!(
        (raised.severity, raised.code, raised.scope),
        (Severity::Info, Code::StrategyNotice, Scope::Strategy(tag))
    );
    assert_eq!(
        notice.correlation,
        Correlation {
            client_order_id: Some(order),
            ..Correlation::default()
        }
    );
}

#[test]
fn every_refusal_has_its_own_code_with_the_same_name() {
    for refusal in Refusal::ALL {
        assert_eq!(refusal_code(refusal).wire_name(), refusal.wire_name());
    }
}

#[test]
fn the_partition_saves_and_restores_through_serde_without_allocating() {
    let source = {
        let mut state = StrategyState::try_new(&settings()).unwrap();
        let mut out = strategy_engine::testing::Recorder::default();
        let fact = OrderFact {
            client_order_id: ClientOrderId::new("o-2").unwrap(),
            status: Status::PartiallyFilled,
        };
        strategy_engine::record_disposition(&mut state, StrategyTag(3), fact, at(10), &mut out).unwrap();
        state
    };
    let mut data = source.empty_data();
    let mut target = StrategyState::try_new(&settings()).unwrap();
    let info = allocation_counter::measure(|| {
        source.save(&mut data);
        Persist::restore(&mut target, &data).unwrap();
    });
    assert_eq!(info.count_total, 0);

    let text = serde_json::to_string(&data).unwrap();
    let again: <StrategyState as Persist>::Data = serde_json::from_str(&text).unwrap();
    let mut other = StrategyState::try_new(&settings()).unwrap();
    Persist::restore(&mut other, &again).unwrap();
    for state in [&target, &other] {
        let (a, b) = (
            state.strategy(StrategyTag(3)).unwrap(),
            source.strategy(StrategyTag(3)).unwrap(),
        );
        assert_eq!((a.notification, a.timers), (b.notification, b.timers));
        assert!(a.pending().eq(b.pending()));
        assert_eq!(a.pending().count(), 1);
    }
    // Unknown fields and another registration set are refused.
    assert!(
        serde_json::from_str::<<StrategyState as Persist>::Data>(&text.replacen(
            "{\"tag\"",
            "{\"extra\":1,\"tag\"",
            1
        ))
        .is_err()
    );
    let mut empty =
        StrategyState::try_new(&serde_json::from_str(r#"{"registrations":[]}"#).unwrap()).unwrap();
    assert!(Persist::restore(&mut empty, &again).is_err());
}

#[test]
fn the_strategy_reason_of_a_hold_round_trips_through_the_wire_form() {
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Wire(#[serde(with = "node::wire::HoldRequestDef")] HoldRequest);

    let hold = HoldRequest {
        source: Engine::Strategy,
        scope: Scope::Strategy(StrategyTag(3)),
        reason: Reason::Strategy,
        restriction: Restriction::Halt,
    };
    let json = serde_json::to_string(&Wire(hold)).unwrap();
    assert!(json.contains(r#""reason":"strategy""#), "{json}");
    assert_eq!(serde_json::from_str::<Wire>(&json).unwrap(), Wire(hold));
}
