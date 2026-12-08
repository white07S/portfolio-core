#![doc = include_str!("../README.md")]

mod admit;
mod record;
mod settings;
mod state;

pub use admit::{Output, admit, select_revision};
pub use record::{
    Admitted, BarInterval, Cause, Continuity, Defects, MissingRange, Observation, Refusal, Rejection,
    StreamKey, StreamKind, Value,
};
pub use settings::{
    BoundsSettings, CapacitySettings, ContinuitySetting, DataConfig, FieldSetting, KindSetting,
    ReferenceSettings, Revision, Settings, SettingsError, StreamSettings,
};
pub use state::{DataState, Entry, Freshness, StateRefused, Stream, Unusable};
