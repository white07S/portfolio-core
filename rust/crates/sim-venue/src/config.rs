//! What the simulator is told before it starts. There are no defaults: every setting is
//! chosen by the caller.

use ids::InstrumentId;
use instruments::InstrumentSpec;
use orders::Scope;
use rust_decimal::Decimal;

/// A setting the simulator cannot work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidConfig {
    #[error("participation must be above 0 and at most 1")]
    Participation,
}

/// One venue account trading one instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
    pub scope: Scope,
    pub instrument: InstrumentId,
    /// The grids orders are checked against, the same type the risk checks use.
    pub spec: InstrumentSpec,
    /// The largest share of a bar's volume that orders may fill in total, in `(0, 1]`.
    pub participation: Decimal,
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
        })
    }
}
