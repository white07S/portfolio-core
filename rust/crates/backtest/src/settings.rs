//! The settings of a run that the node does not have: the `[backtest]` table.

use std::time::Duration;

use rust_decimal::Decimal;
use serde::Deserialize;
use sim_venue::{FeeSchedule, FeeTiming};

use crate::setup::{Setting, SetupError};

/// When a fee becomes visible, relative to its execution. Times are nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum FeeTimingSettings {
    WithFill,
    After(u64),
    Before(u64),
}

/// The simulated venue's fee schedule; see `sim_venue::FeeSchedule`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeeSettings {
    #[serde(with = "journal::wire::decimal")]
    pub per_unit: Decimal,
    #[serde(with = "journal::wire::decimal")]
    pub rate: Decimal,
    #[serde(with = "journal::wire::decimal")]
    pub minimum: Decimal,
    pub timing: FeeTimingSettings,
}

/// How a run takes the recording's cash movements and adoptions. Needed only when the recording
/// has either file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountingSettings {
    /// The source the run delivers them under; the book must bind it for the kinds the files
    /// hold (`adoption` and the cash kinds).
    pub source: u16,
    /// The most rows either file may hold, the header not counted.
    pub max_rows: u32,
}

/// What a run needs besides the node's setup. Only `accounting` may be left out; nothing has a
/// default value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSettings {
    /// When the node starts, in nanoseconds since the Unix epoch; before the first event.
    pub start: i64,
    /// The instruments the simulated venue trades, at the account of the node's one book; each
    /// needs a stream and a definition, and none is named twice.
    pub instruments: Vec<String>,
    /// The largest share of a bar's volume that bar fills may take, in `(0, 1]`, for each
    /// instrument.
    #[serde(with = "journal::wire::decimal")]
    pub participation: Decimal,
    pub fees: FeeSettings,
    /// Nanoseconds from when the venue reports something to when the node receives it.
    pub latency: u64,
    /// The principal under which the run reconciles and releases the start-up hold.
    pub operator: u16,
    pub operator_source: u16,
    pub venue_source: u16,
    /// The source of fees; the book must bind it for `fee`.
    pub fee_source: u16,
    /// Absent when the recording has no accounting files.
    #[serde(default)]
    pub accounting: Option<AccountingSettings>,
}

impl RunSettings {
    pub(crate) fn fee_schedule(&self) -> Result<FeeSchedule, SetupError> {
        let timing = match self.fees.timing {
            FeeTimingSettings::WithFill => FeeTiming::WithFill,
            FeeTimingSettings::After(by) => FeeTiming::After(Duration::from_nanos(by)),
            FeeTimingSettings::Before(by) => FeeTiming::Before(Duration::from_nanos(by)),
        };
        FeeSchedule::new(self.fees.per_unit, self.fees.rate, self.fees.minimum, timing)
            .setting("backtest.fees")
    }
}
