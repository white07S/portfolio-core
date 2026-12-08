use cache::{Banks, Read, State, Write};

#[derive(Debug, PartialEq, Eq)]
struct DecisionState {
    entries: [Option<u64>; 4],
    capacity: usize,
    strategy: u64,
    sequence: u64,
}

impl State for DecisionState {
    type Config = usize;
    type Error = &'static str;

    fn try_new(capacity: &usize) -> Result<Self, Self::Error> {
        if *capacity > 4 {
            return Err("capacity exceeds inline storage");
        }
        Ok(Self {
            entries: [None; 4],
            capacity: *capacity,
            strategy: 0,
            sequence: 0,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        self.entries = source.entries;
        self.strategy = source.strategy;
        self.sequence = source.sequence;
    }
}

impl DecisionState {
    fn insert(&mut self, value: u64) -> Result<(), &'static str> {
        let slot = self.entries.iter_mut().take(self.capacity).find(|v| v.is_none());
        *slot.ok_or("full")? = Some(value);
        Ok(())
    }
}

#[test]
fn working_changes_are_isolated_until_commit_and_visible_to_later_calls() {
    let mut banks = Banks::<DecisionState>::try_new(&4).unwrap();
    banks.reset();
    banks.with_working(|state| state.insert(10).unwrap());
    banks.with_working(|state| {
        let entries = Read::new(&state.entries);
        let mut strategy = Write::new(&mut state.strategy);
        *strategy.get_mut() = entries.get().iter().flatten().sum();
        assert_eq!(*strategy.read().get(), 10);
        state.sequence = 1;
    });
    banks.read(|view| assert_eq!(view.get(), &DecisionState::try_new(&4).unwrap()));
    banks.commit();
    banks.read(|view| {
        assert_eq!(view.get().entries, [Some(10), None, None, None]);
        assert_eq!(view.get().strategy, 10);
        assert_eq!(view.get().sequence, 1);
    });
    banks.reset();
    banks.with_working(|state| {
        assert_eq!(state.strategy, 10);
        state.insert(20).unwrap();
    });
    banks.commit();
    banks.read(|view| assert_eq!(view.get().entries, [Some(10), Some(20), None, None]));
}

#[test]
fn full_capacity_refusal_and_reset_preserve_all_committed_state() {
    let mut banks = Banks::<DecisionState>::try_new(&4).unwrap();
    banks.with_working(|state| {
        for value in 1..=4 {
            state.insert(value).unwrap();
        }
        state.strategy = 12;
        state.sequence = 7;
    });
    banks.commit();
    for _ in 0..3 {
        banks.reset();
        banks.with_working(|state| {
            assert_eq!(state.entries, [Some(1), Some(2), Some(3), Some(4)]);
            assert_eq!(state.strategy, 12);
            assert_eq!(state.sequence, 7);
            assert_eq!(state.insert(5), Err("full"));
            assert_eq!(state.entries, [Some(1), Some(2), Some(3), Some(4)]);
            state.entries.fill(None);
            state.strategy = 99;
            state.sequence = 99;
        });
    }
    banks.reset();
    banks.commit();
    banks.read(|view| {
        assert_eq!(view.get().entries, [Some(1), Some(2), Some(3), Some(4)]);
        assert_eq!(view.get().strategy, 12);
        assert_eq!(view.get().sequence, 7);
    });
}

#[test]
fn reset_removes_stale_entries_and_supports_empty_partitions() {
    let mut banks = Banks::<DecisionState>::try_new(&4).unwrap();
    banks.with_working(|state| {
        for value in 1..=4 {
            state.insert(value).unwrap();
        }
    });
    banks.reset();
    banks.with_working(|state| assert_eq!(state.entries, [None; 4]));
    banks.commit();
    let mut empty = Banks::<DecisionState>::try_new(&0).unwrap();
    empty.reset();
    empty.with_working(|state| assert_eq!(state.insert(1), Err("full")));
    empty.commit();
    empty.read(|view| assert_eq!(view.get().entries, [None; 4]));
    assert!(Banks::<DecisionState>::try_new(&5).is_err());
}

#[test]
fn handles_have_reference_layout() {
    assert_eq!(size_of::<Read<'_, DecisionState>>(), size_of::<&DecisionState>());
    assert_eq!(
        size_of::<Write<'_, DecisionState>>(),
        size_of::<&mut DecisionState>()
    );
    assert_eq!(
        align_of::<Read<'_, DecisionState>>(),
        align_of::<&DecisionState>()
    );
    assert_eq!(
        align_of::<Write<'_, DecisionState>>(),
        align_of::<&mut DecisionState>()
    );
}

#[test]
fn failure_of_either_construction_releases_partial_state() {
    use std::{cell::Cell, rc::Rc};

    struct Config {
        calls: Cell<usize>,
        live: Rc<Cell<usize>>,
        fail_on: usize,
    }
    struct Probe(Rc<Cell<usize>>);
    impl State for Probe {
        type Config = Config;
        type Error = usize;

        fn try_new(config: &Config) -> Result<Self, usize> {
            let call = config.calls.get().checked_add(1).unwrap();
            config.calls.set(call);
            if call == config.fail_on {
                return Err(call);
            }
            config.live.set(config.live.get().checked_add(1).unwrap());
            Ok(Self(Rc::clone(&config.live)))
        }

        fn copy_from(&mut self, _: &Self) {}
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.set(self.0.get().checked_sub(1).unwrap());
        }
    }
    for fail_on in [1, 2] {
        let config = Config {
            calls: Cell::new(0),
            live: Rc::new(Cell::new(0)),
            fail_on,
        };
        assert!(matches!(Banks::<Probe>::try_new(&config), Err(call) if call == fail_on));
        assert_eq!(config.calls.get(), fail_on);
        assert_eq!(config.live.get(), 0);
    }
}
