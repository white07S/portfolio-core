//! Mean reversion on the midpoint of a quote, long or flat in one instrument.

use contracts::OrderSide;
use data_engine::{Value, reference_price};
use money::arithmetic::{exact_add, exact_mul};
use money::{Price, Quantity};
use rust_decimal::Decimal;
use strategy_engine::{Context, Emitter, Event, Output, RegistrationSettings, Strategy, StrategyFault};

use crate::common::{ParameterError, Target, Window, check_registration, has_open_order, read};

/// Where the window of midpoints starts, after the number of orders placed.
const MIDPOINTS: usize = 8;

#[derive(Debug, Clone, Copy)]
struct Parameters {
    window: u16,
    /// `ticks` times `tick`.
    distance: Decimal,
    target: Target,
}

impl Parameters {
    fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Result<Self, ParameterError> {
        let target = Target::parse(&get)?;
        let window = read(get("window"), "window", |text| {
            text.parse::<u16>().ok().filter(|window| *window > 1)
        })?;
        let tick = read(get("tick"), "tick", |text| {
            let tick = Decimal::from_str_exact(text).ok()?;
            (tick > Decimal::ZERO && Price::from_decimal(tick).is_ok()).then_some(tick)
        })?;
        let distance = read(get("ticks"), "ticks", |text| {
            exact_mul(tick, Decimal::from(text.parse::<u32>().ok()?)).ok()
        })?;
        Ok(Self {
            window,
            distance,
            target,
        })
    }

    fn midpoints(&self) -> Window {
        Window {
            at: MIDPOINTS,
            len: self.window,
        }
    }
}

/// Buys at the ask when it is more than `ticks` ticks below the mean of the last `window` quote
/// midpoints, and sells what it holds at the bid once the bid is at or above that mean. See the
/// crate's documentation for the rules and the parameters.
#[derive(Debug, Clone, Copy, Default)]
pub struct MidpointMeanReversion;

impl MidpointMeanReversion {
    /// The name a registration of this strategy uses.
    pub const IMPLEMENTATION: &'static str = "midpoint_mean_reversion";
    pub const VERSION: u32 = 1;
    pub const STATE_SCHEMA_VERSION: u32 = 1;
    /// The names of the parameters a registration gives, all of them required.
    pub const PARAMETERS: [&'static str; 10] = [
        "venue",
        "account",
        "instrument",
        "window",
        "tick",
        "ticks",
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
            Ok((parameters.target, parameters.midpoints().end()))
        })
    }
}

impl Strategy for MidpointMeanReversion {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let value = admitted.observation.value;
        let Value::Quote(quote) = value else {
            return Ok(());
        };
        let parameters = Parameters::parse(|name| context.parameters.get(name)).map_err(|_| StrategyFault)?;
        let target = parameters.target;
        if quote.header.instrument != target.instrument {
            return Ok(());
        }
        // The data engine's own rule for a price that may be relied on: both sides, current and
        // with no other defect. Any other quote is not taken.
        let Ok(midpoint) = reference_price(&value, admitted.defects, Some(admitted.freshness)) else {
            return Ok(());
        };
        let (Some((bid, _)), Some((ask, _))) = (quote.bid, quote.ask) else {
            return Ok(());
        };
        let midpoints = parameters.midpoints();
        if !midpoints.push(state, midpoint.to_decimal())? {
            return Ok(());
        }
        // One order at a time: nothing is decided while one is open.
        if has_open_order(context) {
            return Ok(());
        }
        // A price against the mean, as price * window against the sum, without dividing.
        let sum = midpoints.sum(state, parameters.window)?;
        let times =
            |price: Decimal| exact_mul(price, Decimal::from(parameters.window)).map_err(|_| StrategyFault);
        let position = target.position(context);
        let order = if position.is_zero() {
            let raised = exact_add(ask.to_decimal(), parameters.distance).map_err(|_| StrategyFault)?;
            if times(raised)? >= sum {
                return Ok(());
            }
            (OrderSide::Buy, target.quantity, ask)
        } else if position > Decimal::ZERO && times(bid.to_decimal())? >= sum {
            let held = Quantity::from_decimal(position).map_err(|_| StrategyFault)?;
            (OrderSide::Sell, held, bid)
        } else {
            return Ok(());
        };
        target.place(context, state, out, "mr", order)
    }
}
