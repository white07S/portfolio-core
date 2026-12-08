#![doc = include_str!("../README.md")]

mod heap;

pub use heap::{CapacityTooLarge, Entry, Generation, TimerError, TimerFired, TimerId, Timers};
