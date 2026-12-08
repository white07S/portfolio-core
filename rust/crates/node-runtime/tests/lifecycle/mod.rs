//! Restore, start, gap latch, clock recovery, snapshots and shutdown.

use super::*;

use std::future::{pending, ready};

fn inputs(runner: &mut Subject) -> Vec<Input> {
    history(runner)
        .iter()
        .map(|record| record.payload().0.clone())
        .collect()
}

const START: Input = Input::Lifecycle(LifecycleInput::Start);
const STOP: Input = Input::Lifecycle(LifecycleInput::Stop);
const GAP: Input = Input::Lifecycle(LifecycleInput::IngressGap { source: FEED });

fn shutdown(runner: &mut Subject) -> Result<ShutdownReport, ShutdownError> {
    run(runner.shutdown(pending(), async |_| {}))
}

pub(super) fn restored(store: &mut Store, from: RestoreFrom) -> Result<Node<Test>, RestoreFailure> {
    run(restore(
        node(),
        Counting,
        store,
        &manifest(),
        &config(OUTPUTS),
        from,
    ))
    .map(|(node, _)| node)
}

/// Move the runner's store out, as a process that ends leaves it behind.
pub(super) fn store_of(mut runner: Subject) -> Store {
    std::mem::replace(
        runner.journal_mut(),
        Store {
            inner: memory(),
            delay: 0,
            unreadable: false,
            pause_after_commit: false,
            inbox: Default::default(),
        },
    )
}

fn state_of(node: &Node<Test>) -> (u32, u64, i64) {
    node.read(|state| {
        let views = state.get().views();
        let kernel = views.kernel.get();
        (
            views.data.get().0,
            kernel.position.get(),
            kernel.last_now.unix_nanos(),
        )
    })
}

#[test]
fn nothing_is_admitted_or_sent_before_the_start_is_committed() {
    let (mut runner, _) = unstarted();
    let mut feed = feed(&["a"]);
    feed.gaps.push_back(FEED);
    assert!(runner.sending_blocked());
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(turn(&mut runner, &mut feed).is_err());
    assert!(runner.sending_blocked());
    assert_eq!(feed.inputs.len(), 1);
    for _ in 0..3 {
        committed(turn(&mut runner, &mut feed));
    }
    assert!(!runner.sending_blocked());
    assert_eq!(inputs(&mut runner), [START, GAP, operator("a")]);
    let start = &history_turns(runner.journal_mut())[0];
    assert!(start.outputs().iter().any(|record| matches!(
        record.payload(),
        OutputData::HoldRequest(request)
            if request.reason == Reason::Startup && request.restriction == Restriction::Halt
    )));
}

#[test]
fn a_gap_blocks_sending_until_its_turn_is_committed() {
    let mut runner = runner();
    runner.journal_mut().delay = 3;
    let mut feed = feed(&["a"]);
    feed.gaps.push_back(FEED);
    feed.gap_delay = 1;
    // The gap is reported while "a" is being appended.
    committed(turn(&mut runner, &mut feed));
    assert!(runner.sending_blocked());
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(turn(&mut runner, &mut feed).is_err());
    assert!(runner.sending_blocked());
    committed(turn(&mut runner, &mut feed));
    assert!(!runner.sending_blocked());
    assert_eq!(inputs(&mut runner), [START, operator("a"), GAP]);
}

#[test]
fn a_clock_that_reads_backwards_stops_admission_until_it_recovers() {
    let (mut runner, clock) = wound();
    let mut feed = feed(&["a"]);
    clock.0.set(99);
    let allocated = allocation_counter::measure(|| {
        for _ in 0..2 {
            assert!(matches!(
                turn(&mut runner, &mut feed),
                Err(RunError::ClockBehind { now, last })
                    if now.unix_nanos() == 99 && last.unix_nanos() == 100
            ));
        }
    });
    assert_eq!(allocated.count_total, 0);
    assert_eq!((runner.stopped(), installed(&runner)), (None, (1, 3)));
    clock.0.set(100);
    committed(turn(&mut runner, &mut feed));
}

#[test]
fn a_node_is_restored_from_genesis_or_a_snapshot_and_starts_halted_again() {
    let (mut runner, clock) = wound();
    clock.0.set(150);
    committed(turn(&mut runner, &mut feed(&["a"])));
    run(runner.store_snapshot()).unwrap();
    clock.0.set(160);
    committed(turn(&mut runner, &mut feed(&["b"])));
    let expected = state_of(runner.node());
    let mut store = store_of(runner);
    for from in [RestoreFrom::LatestSnapshot, RestoreFrom::Genesis] {
        let node = restored(&mut store, from).unwrap();
        assert_eq!(state_of(&node), expected);
    }

    let node = restored(&mut store, RestoreFrom::LatestSnapshot).unwrap();
    let clock = Wound(Rc::new(Cell::new(159)));
    let mut runner = Runner::try_new(
        node,
        Counting,
        store,
        clock.clone(),
        Released(Vec::with_capacity(16)),
        config(OUTPUTS),
    )
    .unwrap();
    // The history ends later than this clock reads.
    assert!(matches!(
        turn(&mut runner, &mut Feed::default()),
        Err(RunError::ClockBehind { .. })
    ));
    assert!(runner.release_mut().0.is_empty());
    clock.0.set(200);
    committed(turn(&mut runner, &mut Feed::default()));
    assert_eq!(inputs(&mut runner).pop(), Some(START));
}

#[test]
fn a_snapshot_at_the_end_keeps_the_last_turn_time() {
    let (mut runner, clock) = wound();
    clock.0.set(150);
    committed(turn(&mut runner, &mut feed(&["a"])));
    run(runner.store_snapshot()).unwrap();
    let node = restored(&mut store_of(runner), RestoreFrom::LatestSnapshot).unwrap();
    assert_eq!(state_of(&node), (2, 5, 150));
}

#[test]
fn another_manifest_or_an_unreadable_journal_is_not_restored() {
    let mut store = store_of(runner());
    let mut data = manifest().data().clone();
    data.configuration = 2;
    let other = Manifest::new(STREAM, MANIFEST, data);
    let result = run(restore(
        node(),
        Counting,
        &mut store,
        &other,
        &config(OUTPUTS),
        RestoreFrom::Genesis,
    ));
    assert!(matches!(
        result.map(|_| ()),
        Err(RestoreFailure::Setup(ReplaySetupError::Manifest))
    ));
    store.unreadable = true;
    assert!(matches!(
        restored(&mut store, RestoreFrom::Genesis),
        Err(RestoreFailure::Store(StoreError::Unavailable))
    ));
}

#[test]
fn shutdown_resolves_the_pending_turn_commits_stop_and_admits_nothing_more() {
    let mut runner = runner();
    let mut feed = feed(&["a", "b"]);
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(turn(&mut runner, &mut feed).is_err());
    let report = shutdown(&mut runner).unwrap();
    assert!(report.drained && matches!(report.snapshot, Some(Ok(()))));
    assert!(runner.sending_blocked());
    assert_eq!(turn(&mut runner, &mut feed).unwrap(), Turned::ShutDown);
    run(runner.wait(&mut Feed::default()));
    // "b" was queued and never acknowledged.
    assert_eq!(inputs(&mut runner), [START, operator("a"), STOP]);
    let end = installed(&runner).1;
    let mut bytes = vec![0; 4096];
    let stored = run(runner.journal_mut().latest_snapshot(&mut bytes))
        .unwrap()
        .unwrap();
    assert_eq!(stored.at.get(), end);
}

#[test]
fn a_waiting_gap_is_recorded_before_stop() {
    let mut runner = runner();
    runner.journal_mut().delay = 3;
    let mut feed = feed(&["a"]);
    feed.gaps.push_back(FEED);
    feed.gap_delay = 1;
    committed(turn(&mut runner, &mut feed));
    runner.journal_mut().delay = 0;
    shutdown(&mut runner).unwrap();
    assert_eq!(inputs(&mut runner), [START, operator("a"), GAP, STOP]);
}

#[test]
fn a_deadline_bounds_the_commit_and_the_drain() {
    let mut runner = runner();
    runner.journal_mut().delay = u32::MAX;
    assert!(matches!(
        run(runner.shutdown(ready(()), async |_| {})),
        Err(ShutdownError::Deadline)
    ));
    assert_eq!(installed(&runner), (1, 3));
    // A later call finishes the same shutdown.
    runner.journal_mut().delay = 0;
    let mut polls = 0;
    let deadline = poll_fn(|_| {
        polls += 1;
        if polls > 2 { Poll::Ready(()) } else { Poll::Pending }
    });
    let report = run(runner.shutdown(deadline, async |_| pending::<()>().await)).unwrap();
    assert!(!report.drained && report.snapshot.is_none());
    assert_eq!(inputs(&mut runner), [START, STOP]);
    // What was not delivered is still owed.
    let mut owed = [RecordSeq::BEFORE_FIRST; 8];
    let count = run(runner
        .journal_mut()
        .inner
        .pending(PUBLISH, RecordSeq::BEFORE_FIRST, &mut owed))
    .unwrap();
    assert!(count > 0);
}

#[test]
fn a_failed_stop_or_snapshot_can_be_tried_again() {
    let mut runner = runner();
    runner.journal_mut().inner.inject(Fault::Unavailable);
    assert!(matches!(
        shutdown(&mut runner),
        Err(ShutdownError::Run(RunError::NotCommitted(_)))
    ));
    let report = run(runner.shutdown(pending(), async |store| {
        store.inner.inject(Fault::Unavailable);
    }))
    .unwrap();
    assert!(matches!(report.snapshot, Some(Err(StoreError::Unavailable))));
    run(runner.store_snapshot()).unwrap();
}

#[test]
fn start_shutdown_and_snapshot_allocate_nothing() {
    let (mut runner, _) = unstarted();
    let mut feed = Feed::default();
    let allocated = allocation_counter::measure(|| {
        committed(turn(&mut runner, &mut feed));
        run(runner.store_snapshot()).unwrap();
        shutdown(&mut runner).unwrap();
    });
    assert_eq!(allocated.count_total, 0);
}

fn not_applied(result: Result<Turned, RunError>) -> bool {
    matches!(
        result,
        Ok(Turned::Committed {
            disposition: Disposition::NotApplied,
            ..
        })
    )
}

#[test]
fn inputs_are_not_taken_while_the_start_is_in_flight() {
    let (mut runner, _) = unstarted();
    runner.journal_mut().delay = 3;
    let mut feed = feed(&["a"]);
    run(runner.wait(&mut feed));
    committed(turn(&mut runner, &mut feed));
    assert_eq!(feed.inputs.len(), 1);
}

#[test]
fn nothing_is_taken_once_shutdown_has_begun() {
    let mut runner = runner();
    runner.journal_mut().delay = u32::MAX;
    assert!(matches!(
        run(runner.shutdown(ready(()), async |_| {})),
        Err(ShutdownError::Deadline)
    ));
    runner.journal_mut().delay = 3;
    let mut feed = feed(&["a"]);
    feed.gaps.push_back(FEED);
    // The caller goes back to `turn`, which commits `Stop`, and then once more.
    run(runner.wait(&mut feed));
    committed(turn(&mut runner, &mut feed));
    assert_eq!(turn(&mut runner, &mut feed).unwrap(), Turned::ShutDown);
    run(runner.wait(&mut feed));
    assert_eq!((feed.inputs.len(), feed.gaps.len()), (1, 1));
    assert_eq!(inputs(&mut runner), [START, STOP]);
}

#[test]
fn a_start_that_is_not_applied_stops_the_runner() {
    let (mut runner, clock) = unstarted();
    clock.0.set(REFUSES_HOLDS);
    let mut feed = feed(&["a"]);
    assert!(not_applied(turn(&mut runner, &mut feed)));
    assert_eq!(runner.stopped(), Some(Stop::LifecycleNotApplied));
    assert!(runner.sending_blocked());
    // The fault's outputs are released.
    assert_eq!(runner.release_mut().0.len(), 1);
    run(runner.wait(&mut feed));
    assert_eq!(stopped(turn(&mut runner, &mut feed)), Stop::LifecycleNotApplied);
    assert_eq!(feed.inputs.len(), 1);
    assert_eq!(inputs(&mut runner), [START]);
}

#[test]
fn a_stop_that_is_not_applied_is_not_a_shutdown() {
    let (mut runner, clock) = wound();
    clock.0.set(REFUSES_HOLDS);
    let mut drained = false;
    let result = run(runner.shutdown(pending(), async |_| drained = true));
    assert!(matches!(
        result,
        Err(ShutdownError::Run(RunError::Stopped {
            reason: Stop::LifecycleNotApplied,
            ..
        }))
    ));
    assert!(!drained && runner.sending_blocked());
    assert_eq!(
        stopped(turn(&mut runner, &mut Feed::default())),
        Stop::LifecycleNotApplied
    );
    assert_eq!(inputs(&mut runner), [START, STOP]);
}
