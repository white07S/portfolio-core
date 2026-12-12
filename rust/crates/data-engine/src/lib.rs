#![doc = include_str!("../README.md")]

mod admit;
mod fresh;
mod record;
mod recover;
mod settings;
mod state;

pub use admit::{Output, admit, check, select_revision, timer_rearmed};
pub use record::{
    Admitted, BarInterval, Cause, Continuity, Defects, Freshness, MissingRange, Observation, QualityChange,
    Recovered, Refusal, Rejection, StreamKey, StreamKind, Value,
};
pub use recover::recover;
pub use settings::{
    BarPriceStep, BoundsSettings, CapacitySettings, ContinuitySetting, DataConfig, FieldSetting,
    InvalidBarPriceStep, KindSetting, ReferenceSettings, Revision, Settings, SettingsError, StreamSettings,
};
pub use state::{DataState, Entry, StateRefused, Stream, Unusable, reference_price};
