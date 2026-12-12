#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests fail by panicking"
)]

mod common;

use std::num::NonZeroUsize;
use std::time::Duration;

use cache::State;
use common::{account, at};
use controls_engine::{CommandAdmission, CommandContent, ControlsState, InvalidSnapshot, ReasonNumber};
use ids::CommandId;
use risk_engine::RiskScope;

fn id(text: &str) -> CommandId {
    CommandId::new(text).unwrap()
}

fn reconcile() -> CommandContent {
    CommandContent::Reconcile { scope: account() }
}

fn release(kind: u8) -> CommandContent {
    CommandContent::ReleaseHold {
        source: 1,
        scope: RiskScope::Node,
        reason: ReasonNumber { kind, detail: 0 },
    }
}

fn state(commands: usize) -> ControlsState {
    let config = common::config(4).with_command_capacity(NonZeroUsize::new(commands).unwrap());
    let (config, _) = config.issue_emitters();
    ControlsState::try_new(&config).unwrap()
}

#[test]
fn a_command_is_taken_once_with_one_content_and_until_its_expiry() {
    let mut state = state(2);
    let (now, until) = (at(1), at(10));
    assert_eq!(
        state.admit_command(id("a"), release(1), until, now),
        CommandAdmission::Taken
    );
    assert_eq!(
        state.admit_command(id("a"), release(1), until, now),
        CommandAdmission::Duplicate
    );
    assert_eq!(
        state.admit_command(id("a"), release(2), until, now),
        CommandAdmission::Conflict
    );
    assert_eq!(
        state.admit_command(id("a"), reconcile(), until, now),
        CommandAdmission::Conflict
    );
    assert_eq!(
        state.admit_command(id("b"), reconcile(), at(5), now),
        CommandAdmission::Taken
    );
    assert_eq!(
        state.admit_command(id("c"), reconcile(), until, now),
        CommandAdmission::Full
    );
    // `b` is forgotten from its expiry, and its room is free again.
    assert_eq!(
        state.admit_command(id("c"), reconcile(), until, at(5)),
        CommandAdmission::Taken
    );
    assert_eq!(
        state.admit_command(id("b"), reconcile(), until, at(5)),
        CommandAdmission::Full
    );
}

#[test]
fn the_expiry_is_part_of_what_is_compared() {
    let mut state = state(2);
    let now = at(1);
    assert_eq!(
        state.admit_command(id("a"), reconcile(), at(10), now),
        CommandAdmission::Taken
    );
    // Signed again with a later expiry: a conflict until the first has expired.
    assert_eq!(
        state.admit_command(id("a"), reconcile(), at(11), now),
        CommandAdmission::Conflict
    );
    assert_eq!(
        state.admit_command(id("a"), reconcile(), at(11), at(9)),
        CommandAdmission::Conflict
    );
    // After that it is a new command, and is taken.
    assert_eq!(
        state.admit_command(id("a"), reconcile(), at(11), at(10)),
        CommandAdmission::Taken
    );
}

#[test]
fn an_expiry_beyond_the_longest_lifetime_is_refused_and_not_remembered() {
    let config = common::config(4)
        .with_command_capacity(NonZeroUsize::new(1).unwrap())
        .with_command_lifetime(Duration::from_secs(10));
    let (config, _) = config.issue_emitters();
    let mut state = ControlsState::try_new(&config).unwrap();
    let now = at(1);
    assert_eq!(
        state.admit_command(id("a"), reconcile(), at(12), now),
        CommandAdmission::TooLong
    );
    assert_eq!(
        state.admit_command(
            id("a"),
            reconcile(),
            clock::Timestamp::from_unix_nanos(i64::MAX),
            now
        ),
        CommandAdmission::TooLong
    );
    // Nothing was kept, so the one slot is free, and the longest lifetime itself is allowed.
    assert_eq!(
        state.admit_command(id("a"), reconcile(), at(11), now),
        CommandAdmission::Taken
    );
}

#[test]
fn a_verdict_answers_only_for_its_own_turn_and_command() {
    let mut state = state(1);
    assert!(!state.command_carried(1, id("a")));
    state.set_command_verdict(1, id("a"), true);
    assert!(state.command_carried(1, id("a")));
    assert!(!state.command_carried(2, id("a")));
    assert!(!state.command_carried(1, id("b")));
    state.set_command_verdict(2, id("b"), false);
    assert!(!state.command_carried(1, id("a")));
    assert!(!state.command_carried(2, id("b")));
}

#[test]
fn the_commands_taken_are_copied_saved_and_restored() {
    let config = common::config(4).with_command_capacity(NonZeroUsize::new(2).unwrap());
    let (config, _) = config.issue_emitters();
    let mut taken = ControlsState::try_new(&config).unwrap();
    taken.admit_command(id("a"), release(1), at(10), at(1));

    let mut copy = ControlsState::try_new(&config).unwrap();
    copy.copy_from(&taken);
    assert_eq!(
        copy.admit_command(id("a"), release(1), at(10), at(2)),
        CommandAdmission::Duplicate
    );

    let snapshot = taken.snapshot().clone();
    let (mut restored, _) = ControlsState::restore(&config, &snapshot).unwrap();
    assert_eq!(restored.snapshot(), &snapshot);
    assert_eq!(
        restored.admit_command(id("a"), release(2), at(10), at(2)),
        CommandAdmission::Conflict
    );

    let mut repeated = snapshot.clone();
    repeated.commands[1] = repeated.commands[0];
    assert_eq!(
        ControlsState::restore(&config, &repeated).map(drop),
        Err(InvalidSnapshot::Duplicate)
    );
    let mut longer = snapshot;
    longer.commands.push(None);
    assert_eq!(
        ControlsState::restore(&config, &longer).map(drop),
        Err(InvalidSnapshot::Shape)
    );
}
