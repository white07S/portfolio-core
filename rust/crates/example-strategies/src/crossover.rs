//! A moving-average crossover on closed bars, long or flat in one instrument.

use contracts::OrderSide;
use data_engine::{Freshness, Value};
use money::Quantity;
use money::arithmetic::exact_mul;
use rust_decimal::Decimal;
use strategy_engine::{Context, Emitter, Event, Output, RegistrationSettings, Strategy, StrategyFault};

use crate::common::{ParameterError, Target, Window, check_registration, field, has_open_order, put, read};

/// The offsets of the state after the number of orders placed: the close time of the last bar
/// taken, the window of `slow` closes and how the means last compared, in the window's spare
/// bytes.
const LAST: usize = 8;
const CLOSES: usize = 16;
const RELATION: usize = 20;

/// [`RELATION`] before the window has been full once is zero.
const NOT_ABOVE: u8 = 1;
const ABOVE: u8 = 2;

#[derive(Debug, Clone, Copy)]
struct Parameters {
    fast: u16,
    slow: u16,
    target: Target,
}

impl Parameters {
    fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Result<Self, ParameterError> {
        let window = |name: &'static str| read(get(name), name, |text| text.parse::<u16>().ok());
        let target = Target::parse(&get)?;
        let (fast, slow) = (window("fast")?, window("slow")?);
        if fast == 0 {
            return Err(ParameterError::Parameter("fast"));
        }
        if slow <= fast {
            return Err(ParameterError::Parameter("slow"));
        }
        Ok(Self { fast, slow, target })
    }

    fn closes(&self) -> Window {
        Window {
            at: CLOSES,
            len: self.slow,
        }
    }
}

/// Buys when the mean of the last `fast` closes rises above the mean of the last `slow`, and
/// sells what it holds while that mean is below. See the crate's documentation for the rules and
/// the parameters.
#[derive(Debug, Clone, Copy, Default)]
pub struct MovingAverageCrossover;

impl MovingAverageCrossover {
    /// The name a registration of this strategy uses.
    pub const IMPLEMENTATION: &'static str = "moving_average_crossover";
    pub const VERSION: u32 = 1;
    pub const STATE_SCHEMA_VERSION: u32 = 1;
    /// The names of the parameters a registration gives, all of them required.
    pub const PARAMETERS: [&'static str; 9] = [
        "venue",
        "account",
        "instrument",
        "fast",
        "slow",
        "quantity",
        "session",
        "occurrence",
        "order_ttl",
    ];

    /// Checks a registration at start-up, so that a mistake in it does not first show as a
    /// fault of a running node.
    ///
    /// # Errors
    /// The first parameter, capacity or scope that does not fit.
    pub fn check(registration: &RegistrationSettings) -> Result<(), ParameterError> {
        check_registration(registration, &Self::PARAMETERS, || {
            let parameters = Parameters::parse(|name| registration.parameters.get(name).map(String::as_str))?;
            Ok((parameters.target, parameters.closes().end()))
        })
    }
}

impl Strategy for MovingAverageCrossover {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let Value::Bar(bar, _) = admitted.observation.value else {
            return Ok(());
        };
        let parameters = Parameters::parse(|name| context.parameters.get(name)).map_err(|_| StrategyFault)?;
        let target = parameters.target;
        if bar.header.instrument != target.instrument {
            return Ok(());
        }
        // A bar that closes no later than the last one taken, such as a correction, is not a
        // new close.
        let closed = bar.header.event_time.unix_nanos();
        let closes = parameters.closes();
        if closes.held(state)? > 0 && closed <= i64::from_le_bytes(field(state, LAST)?) {
            return Ok(());
        }
        put(state, LAST, &closed.to_le_bytes())?;
        if !closes.push(state, bar.close.to_decimal())? {
            return Ok(());
        }
        let short = closes.sum(state, parameters.fast)?;
        let long = closes.sum(state, parameters.slow)?;
        // short / fast against long / slow, without dividing.
        let short = exact_mul(short, Decimal::from(parameters.slow)).map_err(|_| StrategyFault)?;
        let long = exact_mul(long, Decimal::from(parameters.fast)).map_err(|_| StrategyFault)?;
        let [before] = field(state, RELATION)?;
        put(state, RELATION, &[if short > long { ABOVE } else { NOT_ABOVE }])?;

        // Every admitted bar enters the window and moves the relation, so that the bars a stream
        // starts with, or is repaired with, are history; only a current bar is decided on.
        if admitted.freshness != Freshness::Current {
            return Ok(());
        }
        // One order at a time: nothing is decided while one is open.
        if has_open_order(context) {
            return Ok(());
        }
        let position = target.position(context);
        let (side, quantity) = if position.is_zero() && before == NOT_ABOVE && short > long {
            (OrderSide::Buy, target.quantity)
        } else if position > Decimal::ZERO && short < long {
            let held = Quantity::from_decimal(position).map_err(|_| StrategyFault)?;
            (OrderSide::Sell, held)
        } else {
            return Ok(());
        };
        target.place(context, state, out, "ma", (side, quantity, bar.close))
    }
}
