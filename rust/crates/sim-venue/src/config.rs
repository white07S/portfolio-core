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
    #[error("lot must be a positive quantity on the instrument's lot grid")]
    Lot,
}

/// One venue account trading one instrument. The fields are private so every value that
/// reaches the simulator went through [`Config::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub(crate) scope: Scope,
    pub(crate) instrument: InstrumentId,
    /// The grids orders are checked against, the same type the risk checks use.
    pub(crate) spec: InstrumentSpec,
    /// The quantity step of `spec`, used to round a bar's volume budget down.
    pub(crate) lot: Decimal,
    /// The largest share of a bar's volume that bar-filled orders may take in total, in `(0, 1]`.
    pub(crate) participation: Decimal,
}

impl Config {
    pub fn new(
        scope: Scope,
        instrument: InstrumentId,
        spec: InstrumentSpec,
        lot: Decimal,
        participation: Decimal,
    ) -> Result<Self, InvalidConfig> {
        if participation <= Decimal::ZERO || participation > Decimal::ONE {
            return Err(InvalidConfig::Participation);
        }
        if lot <= Decimal::ZERO || spec.quantity(lot).is_err() {
            return Err(InvalidConfig::Lot);
        }
        Ok(Self {
            scope,
            instrument,
            spec,
            lot,
            participation,
        })
    }
}
