#![doc = include_str!("../README.md")]

mod bars;
mod calendar;
mod heap;
mod phases;

pub use bars::{BarIntervals, BarSchedule, BarScheduleId};
pub use calendar::{
    Boundary, Calendar, CalendarError, Interval, Listing, Schedule, SessionIntervals, Status,
};
pub use heap::{CapacityTooLarge, Entry, Generation, RestoreError, TimerError, TimerFired, TimerId, Timers};
pub use ids::{ExecutionPhase, PhaseId, SessionId};
pub use phases::{PhaseIntervals, PhaseRecord};
