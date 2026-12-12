#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests fail by panicking"
)]

mod common;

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
    let config = common::config(4).with_command_capacity(commands);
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
fn the_commands_taken_are_copied_saved_and_restored() {
    let config = common::config(4).with_command_capacity(2);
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
