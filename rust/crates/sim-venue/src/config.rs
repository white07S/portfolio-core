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
    #[error("a venue needs at least one instrument")]
    NoInstruments,
    #[error("an instrument is listed twice")]
    DuplicateInstrument,
}

/// One instrument the venue trades: the grids its orders are checked against and the share of a
/// bar's volume its orders may take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Market {
    pub(crate) instrument: InstrumentId,
    /// The grids orders are checked against, the same type the risk checks use.
    pub(crate) spec: InstrumentSpec,
    /// The largest share of a bar's volume that bar-filled orders may take in total, in `(0, 1]`.
    pub(crate) participation: Decimal,
}

impl Market {
    pub fn new(
        instrument: InstrumentId,
        spec: InstrumentSpec,
        participation: Decimal,
    ) -> Result<Self, InvalidConfig> {
        if participation <= Decimal::ZERO || participation > Decimal::ONE {
            return Err(InvalidConfig::Participation);
        }
        Ok(Self {
            instrument,
            spec,
            participation,
        })
    }
}

/// One venue account trading one or more instruments. The fields are private so every value
/// that reaches the simulator went through [`Config::new`] or [`Config::with_markets`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub(crate) scope: Scope,
    /// The instruments traded, in the order given; none twice.
    pub(crate) markets: Vec<Market>,
    /// What executions are charged, whatever the instrument.
    pub(crate) fees: FeeSchedule,
}

impl Config {
    /// A venue that trades one instrument.
    pub fn new(
        scope: Scope,
        instrument: InstrumentId,
        spec: InstrumentSpec,
        participation: Decimal,
        fees: FeeSchedule,
    ) -> Result<Self, InvalidConfig> {
        Self::with_markets(scope, vec![Market::new(instrument, spec, participation)?], fees)
    }

    /// A venue that trades several instruments, each with its own book, last prices and
    /// participation.
    pub fn with_markets(
        scope: Scope,
        markets: Vec<Market>,
        fees: FeeSchedule,
    ) -> Result<Self, InvalidConfig> {
        if markets.is_empty() {
            return Err(InvalidConfig::NoInstruments);
        }
        for (at, market) in markets.iter().enumerate() {
            if markets
                .iter()
                .take(at)
                .any(|seen| seen.instrument == market.instrument)
            {
                return Err(InvalidConfig::DuplicateInstrument);
            }
        }
        Ok(Self { scope, markets, fees })
    }

    pub(crate) fn market(&self, instrument: &InstrumentId) -> Option<&Market> {
        self.markets
            .iter()
            .find(|market| market.instrument == *instrument)
    }
}
