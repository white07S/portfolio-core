//! The node's state, composed from partitions, and the only place write handles come from.

use std::error::Error;
use std::sync::Arc;

use cache::{Read, State, Write};
use clock::Timestamp;
use journal::RecordSeq;
use timers::{Calendar, CapacityTooLarge, TimerError, Timers};

use crate::schedule::arm_coverage;
use crate::{Code, Engine, HoldChange};

/// What the node requires of controls' partition: a place for the fault hold.
///
/// The node keeps no hold of its own. It reaches this one only through these two methods. The
/// partition reserves the hold's slot when it is built, apart from the room for its other holds.
/// Nothing in the node releases it.
pub trait ControlsState: State {
    /// A turn failed with `code` at `now`: place the node-wide halt of
    /// [`crate::HoldRequest::fault`], or update it if it is in force, and return that change.
    ///
    /// It cannot fail or be refused and must not allocate. It is called on a copy of the
    /// committed state, without any change of the failed turn.
    fn apply_fault_hold(&mut self, code: Code, now: Timestamp) -> HoldChange;

    /// The code of the fault hold, while it is in force. The node then releases no command
    /// except a cancel.
    fn fault_hold(&self) -> Option<Code>;
}

/// The partition type each engine owns. Every partition is bounded and copies without
/// allocating, as [`cache::State`] requires.
pub trait Partitions: 'static {
    /// Instruments and current market data.
    type Data: State<Config: Sized, Error: Error + Send + Sync + 'static>;
    type Strategy: State<Config: Sized, Error: Error + Send + Sync + 'static>;
    /// Reservations.
    type Risk: State<Config: Sized, Error: Error + Send + Sync + 'static>;
    /// Holds and approvals.
    type Controls: ControlsState<Config: Sized, Error: Error + Send + Sync + 'static>;
    /// Orders and execution deduplication.
    type Execution: State<Config: Sized, Error: Error + Send + Sync + 'static>;
    /// Positions and cash.
    type Portfolio: State<Config: Sized, Error: Error + Send + Sync + 'static>;
}

/// The required capacities of every partition. There are no defaults.
pub struct StateConfig<P: Partitions> {
    /// The most timers held at once, the one per calendar included.
    pub timers: usize,
    /// The trading calendars, in an order that stays the same for a journal. May be empty.
    pub calendars: Arc<[Calendar]>,
    pub data: <P::Data as State>::Config,
    pub strategy: <P::Strategy as State>::Config,
    pub risk: <P::Risk as State>::Config,
    pub controls: <P::Controls as State>::Config,
    pub execution: <P::Execution as State>::Config,
    pub portfolio: <P::Portfolio as State>::Config,
}

/// A partition that could not be built at start-up.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error(transparent)]
    Timers(#[from] CapacityTooLarge),
    #[error("cannot arm the coverage timer of calendar {calendar}")]
    Coverage { calendar: usize, source: TimerError },
    #[error("cannot build the {engine:?} partition")]
    Partition {
        engine: Engine,
        source: Box<dyn Error + Send + Sync>,
    },
}

/// The kernel's own partition.
#[derive(Debug)]
pub struct Kernel {
    pub timers: Timers,
    /// The calendars the node started with. They do not change.
    pub calendars: Arc<[Calendar]>,
    /// The timer turns since the last external input.
    pub timer_burst: u32,
    /// The last journal position this state includes.
    pub position: RecordSeq,
    /// The time of the last turn this state includes; the earliest representable before any.
    pub last_now: Timestamp,
}

/// Read views of every partition.
pub struct Views<'a, P: Partitions> {
    pub kernel: Read<'a, Kernel>,
    pub data: Read<'a, P::Data>,
    pub strategy: Read<'a, P::Strategy>,
    pub risk: Read<'a, P::Risk>,
    pub controls: Read<'a, P::Controls>,
    pub execution: Read<'a, P::Execution>,
    pub portfolio: Read<'a, P::Portfolio>,
}

/// One bank of the node's state, for [`cache::Banks`].
///
/// The partitions are private. Each method borrows the whole state and returns the one write
/// handle of an engine's partition with read views of the others, so no two write handles are
/// held at once and no engine reaches the state itself.
pub struct NodeState<P: Partitions> {
    kernel: Kernel,
    data: P::Data,
    strategy: P::Strategy,
    risk: P::Risk,
    controls: P::Controls,
    execution: P::Execution,
    portfolio: P::Portfolio,
}

fn partition<S>(engine: Engine, config: &S::Config) -> Result<S, StateError>
where
    S: State<Error: Error + Send + Sync + 'static>,
{
    S::try_new(config).map_err(|source| StateError::Partition {
        engine,
        source: Box::new(source),
    })
}

impl<P: Partitions> State for NodeState<P> {
    type Config = StateConfig<P>;
    type Error = StateError;

    fn try_new(config: &StateConfig<P>) -> Result<Self, StateError> {
        let mut timers = Timers::try_new(config.timers)?;
        arm_coverage(&mut timers, &config.calendars)
            .map_err(|(calendar, source)| StateError::Coverage { calendar, source })?;
        Ok(Self {
            kernel: Kernel {
                timers,
                calendars: Arc::clone(&config.calendars),
                timer_burst: 0,
                position: RecordSeq::BEFORE_FIRST,
                last_now: Timestamp::from_unix_nanos(i64::MIN),
            },
            data: partition(Engine::Data, &config.data)?,
            strategy: partition(Engine::Strategy, &config.strategy)?,
            risk: partition(Engine::Risk, &config.risk)?,
            controls: partition(Engine::Controls, &config.controls)?,
            execution: partition(Engine::Execution, &config.execution)?,
            portfolio: partition(Engine::Portfolio, &config.portfolio)?,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        self.kernel.timers.copy_from(&source.kernel.timers);
        self.kernel.timer_burst = source.kernel.timer_burst;
        self.kernel.position = source.kernel.position;
        self.kernel.last_now = source.kernel.last_now;
        self.data.copy_from(&source.data);
        self.strategy.copy_from(&source.strategy);
        self.risk.copy_from(&source.risk);
        self.controls.copy_from(&source.controls);
        self.execution.copy_from(&source.execution);
        self.portfolio.copy_from(&source.portfolio);
    }
}

impl<P: Partitions> NodeState<P> {
    #[must_use]
    pub fn views(&self) -> Views<'_, P> {
        Views {
            kernel: Read::new(&self.kernel),
            data: Read::new(&self.data),
            strategy: Read::new(&self.strategy),
            risk: Read::new(&self.risk),
            controls: Read::new(&self.controls),
            execution: Read::new(&self.execution),
            portfolio: Read::new(&self.portfolio),
        }
    }

    /// The kernel's partition, which no engine writes.
    pub fn kernel(&mut self) -> Write<'_, Kernel> {
        Write::new(&mut self.kernel)
    }
}

/// Declares one engine's split: its write handle and the views of every other partition.
macro_rules! split {
    ($method:ident, $own:ident, $views:ident, [$($other:ident: $type:ty),+]) => {
        /// What this engine reads besides its own partition.
        pub struct $views<'a, P: Partitions> {
            pub kernel: Read<'a, Kernel>,
            $(pub $other: Read<'a, $type>,)+
        }

        impl<P: Partitions> NodeState<P> {
            pub fn $method(&mut self) -> (Write<'_, P::$own>, $views<'_, P>) {
                (
                    Write::new(&mut self.$method),
                    $views {
                        kernel: Read::new(&self.kernel),
                        $($other: Read::new(&self.$other),)+
                    },
                )
            }
        }
    };
}

/// What [`crate::Engines::fill`] reads besides execution's partition. The portfolio partition is
/// not among it: it is read through [`crate::Books`], which also books into it.
pub struct FillViews<'a, P: Partitions> {
    pub kernel: Read<'a, Kernel>,
    pub data: Read<'a, P::Data>,
    pub strategy: Read<'a, P::Strategy>,
    pub risk: Read<'a, P::Risk>,
    pub controls: Read<'a, P::Controls>,
}

impl<P: Partitions> NodeState<P> {
    /// The two partitions a fill changes. Only the turn takes both write handles, and it gives
    /// the portfolio's to no engine: a [`crate::Books`] holds it.
    pub(crate) fn fill(&mut self) -> (Write<'_, P::Execution>, Write<'_, P::Portfolio>, FillViews<'_, P>) {
        (
            Write::new(&mut self.execution),
            Write::new(&mut self.portfolio),
            FillViews {
                kernel: Read::new(&self.kernel),
                data: Read::new(&self.data),
                strategy: Read::new(&self.strategy),
                risk: Read::new(&self.risk),
                controls: Read::new(&self.controls),
            },
        )
    }
}

split!(data, Data, DataViews, [strategy: P::Strategy, risk: P::Risk, controls: P::Controls,
    execution: P::Execution, portfolio: P::Portfolio]);
split!(strategy, Strategy, StrategyViews, [data: P::Data, risk: P::Risk, controls: P::Controls,
    execution: P::Execution, portfolio: P::Portfolio]);
split!(risk, Risk, RiskViews, [data: P::Data, strategy: P::Strategy, controls: P::Controls,
    execution: P::Execution, portfolio: P::Portfolio]);
split!(controls, Controls, ControlsViews, [data: P::Data, strategy: P::Strategy, risk: P::Risk,
    execution: P::Execution, portfolio: P::Portfolio]);
split!(execution, Execution, ExecutionViews, [data: P::Data, strategy: P::Strategy, risk: P::Risk,
    controls: P::Controls, portfolio: P::Portfolio]);
split!(portfolio, Portfolio, PortfolioViews, [data: P::Data, strategy: P::Strategy, risk: P::Risk,
    controls: P::Controls, execution: P::Execution]);
