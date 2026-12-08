#![doc = include_str!("../README.md")]

mod banks;
mod handles;

pub use banks::{Banks, State};
pub use handles::{Read, Write};
