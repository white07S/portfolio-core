//! What the simulator is told before it starts. There are no defaults: every setting is
//! chosen by the caller.

use ids::InstrumentId;

use crate::FeeSchedule;
use instruments::InstrumentSpec;
use orders::Scope;
use rust_decimal::Decimal;

/// A setting the simulator cannot work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidConfig {
    #[error("participation must be above 0 and at most 1")]
    Participation,
}

/// One venue account trading one instrument. The fields are private so every value that
/// reaches the simulator went through [`Config::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub(crate) scope: Scope,
    pub(crate) instrument: InstrumentId,
    /// The grids orders are checked against, the same type the risk checks use.
    pub(crate) spec: InstrumentSpec,
    /// The largest share of a bar's volume that bar-filled orders may take in total, in `(0, 1]`.
    pub(crate) participation: Decimal,
    /// What executions are charged; none when unset.
    pub(crate) fees: Option<FeeSchedule>,
}

impl Config {
    pub fn new(
        scope: Scope,
        instrument: InstrumentId,
        spec: InstrumentSpec,
        participation: Decimal,
    ) -> Result<Self, InvalidConfig> {
        if participation <= Decimal::ZERO || participation > Decimal::ONE {
            return Err(InvalidConfig::Participation);
        }
        Ok(Self {
            scope,
            instrument,
            spec,
            participation,
            fees: None,
        })
    }

    /// Charges `fees` on every execution. Without a schedule no fee is reported.
    #[must_use]
    pub fn with_fees(mut self, fees: FeeSchedule) -> Self {
        self.fees = Some(fees);
        self
    }
}
