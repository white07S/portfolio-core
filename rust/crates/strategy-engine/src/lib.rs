#![doc = include_str!("../README.md")]

mod emit;
mod run;
mod settings;
mod state;
pub mod testing;
mod views;

pub use emit::{
    DecisionRecord, Disposition, Emitter, Failed, Hold, Intent, NoticeLevel, Output, Proposal, Refusal,
};
pub use run::{Context, Error, Event, Inputs, Strategy, StrategyFault, Trading, deliver, record_disposition};
pub use settings::{
    AccountSettings, CapacitySettings, Parameters, RegistrationSettings, Settings, SettingsError,
};
pub use state::{OrderFact, Saved, StateRefused, StrategyState, StrategyView};
pub use views::{Accounts, AttributedPosition, Attribution, OwnOrders, PlacedOrder, Views};

pub use ids::StrategyTag;

/// The local id of a strategy's reserved notification timer. Its other timers are `0` up to its
/// configured count.
pub const NOTIFICATION_TIMER: u16 = u16::MAX;

/// The id of a strategy's timer in the one namespace the node gives all strategies.
#[must_use]
pub const fn timer_number(tag: StrategyTag, local: u16) -> u32 {
    ((tag.0 as u32) << 16) | local as u32
}

/// The strategy and local id of a number made by [`timer_number`].
#[must_use]
pub const fn split_timer_number(number: u32) -> (StrategyTag, u16) {
    (StrategyTag((number >> 16) as u16), number as u16)
}
